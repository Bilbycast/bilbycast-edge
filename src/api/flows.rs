// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::Json;
use axum::extract::{Path, State};

use serde::Deserialize;

use crate::config::models::{AppConfig, FlowConfig};
use crate::config::persistence::save_config_split_async;
use crate::config::secrets::SecretsConfig;
use crate::config::validation::{validate_config, validate_flow};
use crate::manager::client::{
    OutputActivation, OutputDetachRefusal, apply_output_activation, resolve_failed_output_removal,
};

use super::auth::RequireAdmin;
use super::errors::ApiError;
use super::models::{ApiResponse, FlowListResponse, FlowSummary};
use super::server::AppState;

/// Request body for `POST /api/v1/flows/{flow_id}/outputs` — assigns an existing
/// output (by ID) to a flow.
#[derive(Deserialize)]
pub struct AddOutputRequest {
    /// The ID of the output to assign (must already exist in `AppConfig.outputs`).
    pub output_id: String,
}

/// Request body for `POST /api/v1/flows/{flow_id}/activate-input` — selects
/// which input of a multi-input flow is currently active.
#[derive(Deserialize)]
pub struct ActivateInputRequest {
    /// ID of the input to activate. Must be one of the flow's `input_ids`.
    pub input_id: String,
    /// PES Switch Phase 4 — optional per-switch splice mode override.
    /// `None` falls back to each switch slot's config-time `splice_mode`
    /// in the flow's assembly (the normal path). `Some(_)` overrides
    /// that mode for this one switch only; the persisted config is
    /// untouched. Useful for ad-hoc operator overrides
    /// (`pes_aligned` for a deliberately glitchless take, `pmt_bump`
    /// to force the legacy fast-cut behaviour without reconfiguring).
    #[serde(default)]
    pub splice_mode_override: Option<crate::config::models::SpliceMode>,
}

/// Request body for `POST /api/v1/outputs/{output_id}/active` — toggles an
/// output between active (running task) and passive (persisted but not running).
#[derive(Deserialize)]
pub struct SetOutputActiveRequest {
    /// New active state. `true` starts the output task, `false` stops it.
    pub active: bool,
}

/// Register a WHIP input channel with the WebRTC session registry (if applicable).
#[cfg(feature = "webrtc")]
fn register_whip_if_needed(state: &AppState, runtime: &crate::engine::flow::FlowRuntime) {
    if let Some((tx, bearer_token)) = &runtime.whip_session_tx
        && let Some(ref registry) = state.webrtc_sessions {
            registry.register_whip_input(&runtime.config.config.id, tx.clone(), bearer_token.clone());
            tracing::info!("Registered WHIP input for flow '{}'", runtime.config.config.id);
        }
}

/// Register a WHEP output channel with the WebRTC session registry (if applicable).
#[cfg(feature = "webrtc")]
fn register_whep_if_needed(state: &AppState, runtime: &crate::engine::flow::FlowRuntime) {
    if let Some((tx, bearer_token)) = &runtime.whep_session_tx
        && let Some(ref registry) = state.webrtc_sessions {
            registry.register_whep_output(&runtime.config.config.id, tx.clone(), bearer_token.clone());
            tracing::info!("Registered WHEP output for flow '{}'", runtime.config.config.id);
        }
}

/// Resolve a flow's references against the config and return a `ResolvedFlow`.
/// Maps resolution errors to `ApiError::BadRequest`.
fn resolve_flow(config: &AppConfig, flow: &FlowConfig) -> Result<crate::config::models::ResolvedFlow, ApiError> {
    config.resolve_flow(flow).map_err(|e| ApiError::BadRequest(e.to_string()))
}

/// `GET /api/v1/flows` -- List all configured flows.
///
/// Returns a [`FlowListResponse`] containing a summary of every flow in the current
/// configuration. Each summary includes the flow ID, name, enabled flag, input type,
/// and the number of outputs. This endpoint only reads the in-memory config and does
/// not query the engine for runtime state.
///
/// # Errors
///
/// This handler is infallible under normal operation since it only reads the config.
pub async fn list_flows(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<FlowListResponse>>, ApiError> {
    let config = state.config.read().await;
    let flows: Vec<FlowSummary> = config.flows.iter().map(|f| FlowSummary::from_flow(f, &config)).collect();
    Ok(Json(ApiResponse::ok(FlowListResponse { flows })))
}

/// `GET /api/v1/flows/{flow_id}` -- Retrieve a single flow by its ID.
///
/// Returns the full [`FlowConfig`] for the requested flow, including its `input_id`
/// and `output_ids` references.
///
/// # Errors
///
/// - [`ApiError::NotFound`] (404) if no flow with the given `flow_id` exists in the config.
pub async fn get_flow(
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
) -> Result<Json<ApiResponse<FlowConfig>>, ApiError> {
    let config = state.config.read().await;
    let flow = config
        .flows
        .iter()
        .find(|f| f.id == flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?;
    Ok(Json(ApiResponse::ok(flow.clone())))
}

/// `POST /api/v1/flows` -- Create a new flow.
///
/// Accepts a JSON [`FlowConfig`] body, validates it, persists it to the config file,
/// and (if the flow is enabled) starts it in the engine immediately. The newly created
/// flow configuration is returned in the response.
///
/// # Errors
///
/// - [`ApiError::BadRequest`] (400) if the flow config fails validation (e.g., invalid
///   addresses, empty ID/name, invalid FEC parameters), or its assembly has a
///   shape the engine would refuse at the flow's start
///   ([`crate::config::validation::AssemblyRefusal`], whose code the message
///   names).
/// - [`ApiError::Conflict`] (409) if a flow with the same ID already exists.
/// - [`ApiError::Internal`] (500) if persisting the config to disk fails.
///
/// Note: if the flow is enabled but the engine fails to start it, the flow is still
/// persisted to config and a warning is logged. The flow can be started later via the
/// start endpoint.
pub async fn create_flow(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Json(flow): Json<FlowConfig>,
) -> Result<Json<ApiResponse<FlowConfig>>, ApiError> {
    validate_flow(&flow).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    crate::config::validation::validate_written_assembly(flow.assembly.as_ref(), None, &format!("Flow '{}'", flow.id))
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    let mut config = state.config.write().await;
    crate::config::validation::validate_flow_hitless_legs(&flow, &config)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let running = |id: &str| state.flow_manager.is_running(id);
    crate::config::validation::validate_flow_input_assignment(&flow, flow.enabled, &config, running)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    if config.flows.iter().any(|f| f.id == flow.id) {
        return Err(ApiError::Conflict(format!(
            "Flow '{}' already exists",
            flow.id
        )));
    }

    // Resolve references before persisting to catch dangling input_id/output_ids early
    let resolved = resolve_flow(&config, &flow)?;

    config.flows.push(flow.clone());
    save_config_split_async(state.config_path.clone(), state.secrets_path.clone(), config.clone()).await.map_err(|e| ApiError::Internal(e.to_string()))?;

    // Start the flow in the engine if enabled
    if flow.enabled {
        match state.flow_manager.create_flow(resolved).await {
            Ok(_runtime) => {
                #[cfg(feature = "webrtc")]
                register_whip_if_needed(&state, &_runtime);
                #[cfg(feature = "webrtc")]
                register_whep_if_needed(&state, &_runtime);
            }
            Err(e) => tracing::warn!("Flow '{}' persisted but failed to start: {e}", flow.id),
        }
    }

    tracing::info!("Created flow '{}' ({})", flow.id, flow.name);
    Ok(Json(ApiResponse::ok(flow)))
}

/// `PUT /api/v1/flows/{flow_id}` -- Update (replace) an existing flow.
///
/// Replaces the flow configuration at the given `flow_id` with the provided JSON body.
/// The `id` field in the body is overwritten with `flow_id` from the path to ensure
/// consistency. If the flow is currently running, it is stopped and destroyed before
/// the update. After persisting, the flow is restarted if its `enabled` flag is true.
///
/// # Errors
///
/// - [`ApiError::BadRequest`] (400) if the new flow config fails validation, or
///   brings an assembly the engine would refuse at the flow's start
///   ([`crate::config::validation::AssemblyRefusal`]: a PAT or a PMT that
///   would not fit one TS packet, `pid_bus_psi_too_large`; a Hitless slot with
///   an essence leg, `pid_bus_hitless_leg_not_pid`; a Switch slot with two legs
///   on one input, `pid_bus_switch_legs_share_input`; a PCR source only a
///   Hitless slot's leg reads, `pid_bus_pcr_source_unresolved`). An assembly
///   the flow already holds is not judged for those, so a flow held in
///   `config.json` with one can still be renamed or disabled: it is refused at
///   its start. Nor is a Switch slot of two legs on one input that the held
///   assembly has already, which the engine starts.
/// - [`ApiError::NotFound`] (404) if no flow with the given `flow_id` exists.
/// - [`ApiError::Internal`] (500) if persisting the config to disk fails.
///
/// Note: if the engine fails to restart the flow after update, the config is still
/// persisted and a warning is logged.
pub async fn update_flow(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
    Json(mut flow): Json<FlowConfig>,
) -> Result<Json<ApiResponse<FlowConfig>>, ApiError> {
    flow.id = flow_id.clone();
    validate_flow(&flow).map_err(|e| ApiError::BadRequest(e.to_string()))?;

    let mut config = state.config.write().await;
    let held = config.flows.iter().find(|f| f.id == flow_id);
    crate::config::validation::validate_changed_assembly(held, &flow)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    crate::config::validation::validate_flow_hitless_legs(&flow, &config)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let running = |id: &str| state.flow_manager.is_running(id);
    crate::config::validation::validate_flow_input_assignment(&flow, flow.enabled, &config, running)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    let idx = config
        .flows
        .iter()
        .position(|f| f.id == flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?;

    // Stop the running flow if it exists, then restart with new config
    if state.flow_manager.is_running(&flow_id) {
        let _ = state.flow_manager.destroy_flow(&flow_id).await;
    }

    config.flows[idx] = flow.clone();

    // Resolve references before persisting to catch dangling input_id/output_ids early
    let resolved = resolve_flow(&config, &flow)?;

    save_config_split_async(state.config_path.clone(), state.secrets_path.clone(), config.clone()).await.map_err(|e| ApiError::Internal(e.to_string()))?;

    if flow.enabled {
        match state.flow_manager.create_flow(resolved).await {
            Ok(_runtime) => {
                #[cfg(feature = "webrtc")]
                register_whip_if_needed(&state, &_runtime);
                #[cfg(feature = "webrtc")]
                register_whep_if_needed(&state, &_runtime);
            }
            Err(e) => tracing::warn!("Flow '{}' updated but failed to restart: {e}", flow_id),
        }
    }

    tracing::info!("Updated flow '{}'", flow_id);
    Ok(Json(ApiResponse::ok(flow)))
}

/// `DELETE /api/v1/flows/{flow_id}` -- Delete a flow.
///
/// Stops the flow in the engine (if running), removes it from the in-memory config,
/// and persists the change to disk. Returns an empty success response on completion.
///
/// # Errors
///
/// - [`ApiError::NotFound`] (404) if no flow with the given `flow_id` exists in the config.
/// - [`ApiError::Internal`] (500) if persisting the updated config to disk fails.
pub async fn delete_flow(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    // Stop the flow in engine first
    if state.flow_manager.is_running(&flow_id) {
        let _ = state.flow_manager.destroy_flow(&flow_id).await;
    }

    let mut config = state.config.write().await;

    let idx = config
        .flows
        .iter()
        .position(|f| f.id == flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?;

    config.flows.remove(idx);
    save_config_split_async(state.config_path.clone(), state.secrets_path.clone(), config.clone()).await.map_err(|e| ApiError::Internal(e.to_string()))?;

    tracing::info!("Deleted flow '{}'", flow_id);
    Ok(Json(ApiResponse::ok(())))
}

/// `POST /api/v1/flows/{flow_id}/start` -- Start a stopped flow.
///
/// Looks up the flow configuration by `flow_id` and instructs the engine to create
/// and start it. The read lock on config is released before the async engine call
/// to avoid holding it across an await point.
///
/// # Errors
///
/// - [`ApiError::Conflict`] (409) if the flow is already running.
/// - [`ApiError::NotFound`] (404) if no flow with the given `flow_id` exists in the config.
/// - [`ApiError::BadRequest`] (400) if another enabled or running flow holds one of
///   its inputs: a disabled flow is started all the same, so it is judged as running.
/// - [`ApiError::Internal`] (500) if the engine fails to start the flow.
pub async fn start_flow(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    if state.flow_manager.is_running(&flow_id) {
        return Err(ApiError::Conflict(format!("Flow '{flow_id}' is already running")));
    }

    let config = state.config.read().await;
    let flow = config
        .flows
        .iter()
        .find(|f| f.id == flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?
        .clone();
    let running = |id: &str| state.flow_manager.is_running(id);
    crate::config::validation::validate_flow_input_assignment(&flow, true, &config, running)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let resolved = resolve_flow(&config, &flow)?;

    drop(config); // release read lock before async engine call

    let runtime = state
        .flow_manager
        .create_flow(resolved)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to start flow '{flow_id}': {e}")))?;

    #[cfg(feature = "webrtc")]
    register_whip_if_needed(&state, &runtime);
    #[cfg(feature = "webrtc")]
    register_whep_if_needed(&state, &runtime);
    let _ = runtime; // suppress unused warning when webrtc feature is off

    tracing::info!("Started flow '{}'", flow_id);
    Ok(Json(ApiResponse::ok(())))
}

/// `POST /api/v1/flows/{flow_id}/stop` -- Stop a running flow.
///
/// Verifies the flow exists in the config, then instructs the engine to stop it.
/// The flow configuration is preserved; only the runtime instance is torn down.
/// The flow can be restarted later via the start endpoint.
///
/// # Errors
///
/// - [`ApiError::NotFound`] (404) if no flow with the given `flow_id` exists in the config.
/// - [`ApiError::Conflict`] (409) if the flow is not currently running.
/// - [`ApiError::Internal`] (500) if the engine fails to stop the flow.
pub async fn stop_flow(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    // Verify the flow exists in config
    let config = state.config.read().await;
    let _flow = config
        .flows
        .iter()
        .find(|f| f.id == flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?;
    drop(config);

    if !state.flow_manager.is_running(&flow_id) {
        return Err(ApiError::Conflict(format!("Flow '{flow_id}' is not running")));
    }

    state
        .flow_manager
        .stop_flow(&flow_id)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to stop flow '{flow_id}': {e}")))?;

    tracing::info!("Stopped flow '{}'", flow_id);
    Ok(Json(ApiResponse::ok(())))
}

/// `PUT /api/v1/flows/{flow_id}/assembly` -- Hot-swap a flow's
/// PID-bus assembly plan without restarting the flow (Phase 7).
///
/// Body: a `FlowAssembly` JSON object — same schema as the `assembly`
/// field on `FlowConfig`. The handler:
///
/// 1. Looks up the running flow.
/// 2. No-op if the new assembly is structurally identical to the
///    current one.
/// 3. Calls [`crate::engine::flow::FlowRuntime::replace_assembly`]
///    which validates, resolves any `Essence` slots, spawns Hitless
///    mergers, and dispatches `PlanCommand::ReplacePlan` to the
///    running assembler. PMT version bumps automatically per program.
/// 4. Persists the new `assembly` block to `config.json`, if the flow
///    still runs on the runtime it swapped
///    ([`crate::engine::flow::AssemblySwap::record`]).
///
/// Mirrors the WS `update_flow_assembly` command — same helper, same
/// validation, same error codes. Used by the testbed probe so it can
/// drive the runtime switch without standing up a manager.
///
/// The swap runs to its end on a task of its own, as that command does: a
/// handler is dropped when its client closes the connection, and a swap
/// dropped part-way went on air unsaved, and left the Hitless channels it
/// retired on the node's bus with nothing to take them off.
///
/// # Errors
///
/// - [`ApiError::NotFound`] (404) when the flow isn't running.
/// - [`ApiError::BadRequest`] (400) when the assembly body fails
///   validation or has a shape the engine would refuse
///   ([`crate::config::validation::AssemblyRefusal`], judged over the plan
///   the flow holds, so a Switch slot of two legs on one input it has
///   already is not refused), when essence resolution can't find a
///   matching ES, or when the input shape forbids the requested switch.
/// - [`ApiError::Internal`] (500) when the flow's assembler does not take
///   the plan, or put it on air, within a few seconds. One it did not take
///   is not saved (`pid_bus_assembler_unresponsive`); one it took and did
///   not put on air is (`pid_bus_assembly_unconfirmed`), since it runs it
///   when it resumes, so re-sending the previous plan is a swap back.
/// - [`ApiError::Conflict`] (409) when the flow was restarted or stopped
///   while the swap ran (`pid_bus_assembly_swap_superseded`); the swap is
///   not saved, so `config.json` keeps the plan the flow runs.
pub async fn update_flow_assembly(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
    Json(new_assembly): Json<crate::config::models::FlowAssembly>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    tokio::spawn(swap_flow_assembly(state, flow_id, new_assembly))
        .await
        .unwrap_or_else(|e| Err(ApiError::Internal(format!("the assembly swap failed: {e}"))))
}

/// [`update_flow_assembly`]'s swap, from the running flow to `config.json`.
async fn swap_flow_assembly(
    state: AppState,
    flow_id: String,
    new_assembly: crate::config::models::FlowAssembly,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let runtime = state
        .flow_manager
        .get_runtime(&flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' is not running")))?;

    // Schema validation — same guard as the WS update_flow_assembly arm; the
    // hot-swap path otherwise bypasses every rule in validate_flow_assembly.
    crate::config::validation::validate_assembly_for_hotswap(
        &new_assembly,
        &format!("Flow '{flow_id}'"),
    )
    .map_err(|e| ApiError::BadRequest(format!("Invalid assembly: {e}")))?;
    // A seq-aware Hitless leg must carry an upstream sequence number, which
    // depends on the leg inputs' own config: checked against the node's,
    // which also says how long each leg holds a packet, whichever flow owns
    // its input.
    let leg_holds = {
        let cfg = state.config.read().await;
        // Over the plan the flow holds: a slot it has already is not brought
        // by the swap.
        let held = cfg.flows.iter().find(|f| f.id == flow_id).and_then(|f| f.assembly.as_ref());
        crate::config::validation::validate_written_assembly(Some(&new_assembly), held, &format!("Flow '{flow_id}'"))
            .map_err(|e| ApiError::BadRequest(format!("Invalid assembly: {e}")))?;
        crate::config::validation::validate_hitless_seq_aware_legs(&new_assembly, &flow_id, &cfg)
            .map_err(|e| ApiError::BadRequest(format!("Invalid assembly: {e}")))?;
        crate::engine::ts_es_hitless::LegHolds::of(&new_assembly, &cfg)
    };

    // The no-op check, the swap and the persist, under one swap: a concurrent
    // swap over the manager WebSocket waits for this one to be persisted.
    let mut swap = runtime.begin_assembly_swap().await;
    if swap.runs(&new_assembly).await {
        tracing::info!("update_flow_assembly '{flow_id}': no-op (unchanged)");
        return Ok(Json(ApiResponse::ok(())));
    }

    // An unresponsive assembler is the node's failure, not the request's.
    let swap_failed = |e: anyhow::Error| {
        match e.downcast_ref::<crate::engine::flow::AssemblySwapError>() {
            Some(_) => ApiError::Internal(e.to_string()),
            None => ApiError::BadRequest(e.to_string()),
        }
    };
    let outcome =
        swap.replace(new_assembly.clone(), leg_holds, None).await.map_err(swap_failed)?;

    // Saved — an unconfirmed swap too, since the stalled assembler runs it
    // when it resumes — unless the flow was restarted or stopped under it.
    let cfg_clone = {
        let mut cfg = state.config.write().await;
        swap.record(&mut cfg, new_assembly)
            .map_err(|e| ApiError::Conflict(e.to_string()))?;
        cfg.clone()
    };
    if let Err(e) = save_config_split_async(
        state.config_path.clone(),
        state.secrets_path.clone(),
        cfg_clone,
    )
    .await
    {
        tracing::warn!("update_flow_assembly '{flow_id}': persist failed: {e}");
    }
    drop(swap);
    if let crate::engine::flow::SwapOutcome::Unconfirmed(e) = outcome {
        return Err(swap_failed(e));
    }

    tracing::info!("update_flow_assembly '{flow_id}': hot-swap complete");
    Ok(Json(ApiResponse::ok(())))
}

/// `POST /api/v1/flows/{flow_id}/restart` -- Restart a flow (stop + start).
///
/// Looks up the flow by `flow_id`, destroys the running instance (if any), and
/// creates a fresh instance from the current configuration. This is useful for
/// picking up configuration changes or recovering from transient errors without
/// needing separate stop/start calls.
///
/// # Errors
///
/// - [`ApiError::NotFound`] (404) if no flow with the given `flow_id` exists in the config.
/// - [`ApiError::Internal`] (500) if the engine fails to create the new flow instance.
pub async fn restart_flow(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    // Refused before anything stops: a flow the config lacks, or one that
    // does not resolve.
    {
        let config = state.config.read().await;
        let flow = config
            .flows
            .iter()
            .find(|f| f.id == flow_id)
            .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?;
        resolve_flow(&config, flow)?;
    }

    // Stop, then start from the config as it stands once the old run has
    // gone, so a plan swap saved meanwhile is the plan the flow restarts on
    // (`FlowManager::restart_from_config`).
    let runtime = state
        .flow_manager
        .restart_from_config(&state.config, &flow_id)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to restart flow '{flow_id}': {e}")))?;

    #[cfg(feature = "webrtc")]
    register_whip_if_needed(&state, &runtime);
    #[cfg(feature = "webrtc")]
    register_whep_if_needed(&state, &runtime);
    let _ = runtime;

    tracing::info!("Restarted flow '{}'", flow_id);
    Ok(Json(ApiResponse::ok(())))
}

/// `POST /api/v1/flows/{flow_id}/outputs` -- Assign an existing output to a flow.
///
/// Accepts a JSON body with an `output_id` field. The output must already exist in
/// `AppConfig.outputs`. The output_id is appended to the flow's `output_ids` list
/// and persisted to disk. If the flow is currently running, the output is hot-added
/// to the engine without stopping the flow.
///
/// # Errors
///
/// - [`ApiError::NotFound`] (404) if the flow or the referenced output does not exist.
/// - [`ApiError::Conflict`] (409) if the output is already assigned to this flow or
///   is assigned to another flow.
/// - [`ApiError::Internal`] (500) if persisting the config to disk fails.
///
/// Note: if hot-adding the output to a running flow fails, the assignment is still
/// persisted to config and a warning is logged. A passive output is assigned with
/// no task, and activation starts it later.
pub async fn add_output(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
    Json(req): Json<AddOutputRequest>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let output_id = req.output_id;

    let mut config = state.config.write().await;

    // Verify the flow exists
    let flow_idx = config
        .flows
        .iter()
        .position(|f| f.id == flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?;

    // Verify the output exists in AppConfig.outputs
    let output = config
        .outputs
        .iter()
        .find(|o| o.id() == output_id)
        .ok_or_else(|| {
            ApiError::NotFound(format!("Output '{output_id}' does not exist in the configuration"))
        })?
        .clone();

    // Check the output isn't already assigned to this flow
    if config.flows[flow_idx].output_ids.contains(&output_id) {
        return Err(ApiError::Conflict(format!(
            "Output '{output_id}' is already assigned to flow '{flow_id}'"
        )));
    }

    // Check the output isn't assigned to another flow
    for f in &config.flows {
        if f.id != flow_id && f.output_ids.contains(&output_id) {
            return Err(ApiError::Conflict(format!(
                "Output '{output_id}' is already assigned to flow '{}'",
                f.id
            )));
        }
    }

    config.flows[flow_idx].output_ids.push(output_id.clone());
    save_config_split_async(state.config_path.clone(), state.secrets_path.clone(), config.clone()).await.map_err(|e| ApiError::Internal(e.to_string()))?;
    drop(config);

    // Hot-add output to running flow
    if state.flow_manager.is_running(&flow_id)
        && let Err(e) = state.flow_manager.add_output(&flow_id, output).await {
            tracing::warn!("Output '{output_id}' assigned but failed to hot-add: {e}");
        }

    tracing::info!("Assigned output '{}' to flow '{}'", output_id, flow_id);
    Ok(Json(ApiResponse::ok(())))
}

/// `DELETE /api/v1/flows/{flow_id}/outputs/{output_id}` -- Unassign an output from a flow.
///
/// Removes the `output_id` from the flow's `output_ids` list. The output definition
/// remains in `AppConfig.outputs` (it is simply unassigned from the flow) — that is
/// what distinguishes this endpoint from the manager's `remove_output` command, which
/// also drops an output nothing else references. The runtime removal is attempted
/// first and its failure is classified, not swallowed.
///
/// # Errors
///
/// - [`ApiError::NotFound`] (404) if the flow does not exist or the output_id is not
///   assigned to the flow.
/// - [`ApiError::Conflict`] (409) if the runtime removal failed in a way that means the
///   config must not be edited: the flow is between lives (retry), or it is running and
///   still holds the output. Matches the 409 this file already returns for "flow is not
///   running" on `stop_flow`.
/// - [`ApiError::Internal`] (500) if persisting the config to disk fails.
pub async fn remove_output(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path((flow_id, output_id)): Path<(String, String)>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    // Answer the 404s BEFORE touching either plane. The runtime removal below
    // cannot run under the write guard (`FlowRuntime::remove_output` awaits the
    // output task's join with a 5 s timeout), so the guard is taken afterwards
    // and the checks would otherwise land after the removal — stopping an
    // output and then telling the caller nothing happened. It also keeps a
    // typo'd id from raising a `output_detached_without_runtime_removal` event
    // about a flow that does not exist.
    {
        let config = state.config.read().await;
        let flow = config
            .flows
            .iter()
            .find(|f| f.id == flow_id)
            .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?;
        if !flow.output_ids.iter().any(|oid| oid == &output_id) {
            return Err(ApiError::NotFound(format!(
                "Output '{output_id}' is not assigned to flow '{flow_id}'"
            )));
        }
    }

    // Remove from the running engine first — deliberately NOT gated on
    // `is_running`.
    //
    // The gate looked like a cheap skip and was the same divergence the
    // manager-WS path closed. `is_running` is false for the whole of a restart
    // (`destroy_flow` drops the flow from the registry before awaiting a stop
    // that runs to tens of seconds; `create_flow` inserts it only once every
    // task has spawned), so a flow that is merely between lives skipped the
    // runtime plane entirely and had its config edited anyway. The rebuild then
    // resolves from a snapshot that still lists the output and brings it back
    // up — running, absent from `config.json`, and removable by nobody, which
    // is the exact state this endpoint exists to get out of.
    //
    // So attempt it unconditionally and let `resolve_failed_output_removal`
    // read the failure. It is the same helper the `remove_output` WS command
    // uses, on purpose: two hand-written copies of this decision is how the two
    // surfaces came to disagree in the first place.
    let runtime_removal = state.flow_manager.remove_output(&flow_id, &output_id).await;

    let mut config = state.config.write().await;

    if let Err(e) = runtime_removal {
        // `enabled` is read under the same guard the config edit runs under, so
        // it cannot move between the decision and the act.
        let enabled = config.flows.iter().any(|f| f.id == flow_id && f.enabled);
        if let Err(refusal) = resolve_failed_output_removal(
            &state.flow_manager,
            &flow_id,
            &output_id,
            enabled,
            &e,
        )
        .await
        {
            // Both refusals are "the request conflicts with the current state
            // of the resource", which is what 409 means here already — see
            // `stop_flow`'s "Flow is not running". The message carries the
            // retry advice; inventing a 503 for the retryable one would be a
            // second convention for the same class of answer.
            return Err(ApiError::Conflict(match refusal {
                OutputDetachRefusal::StillAttached(msg) | OutputDetachRefusal::BetweenLives(msg) => {
                    msg
                }
            }));
        }
    }

    let flow = config
        .flows
        .iter_mut()
        .find(|f| f.id == flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{flow_id}' not found")))?;

    let idx = flow
        .output_ids
        .iter()
        .position(|oid| oid == &output_id)
        .ok_or_else(|| {
            ApiError::NotFound(format!(
                "Output '{output_id}' is not assigned to flow '{flow_id}'"
            ))
        })?;

    flow.output_ids.remove(idx);
    save_config_split_async(state.config_path.clone(), state.secrets_path.clone(), config.clone()).await.map_err(|e| ApiError::Internal(e.to_string()))?;

    tracing::info!("Unassigned output '{}' from flow '{}'", output_id, flow_id);
    Ok(Json(ApiResponse::ok(())))
}

/// `GET /api/v1/config` -- Retrieve the full running configuration.
///
/// Returns the complete [`AppConfig`] including server settings and all flow
/// definitions. This reflects the current in-memory state, which may differ from
/// the on-disk file if external edits were made without reloading.
///
/// # Errors
///
/// This handler is infallible under normal operation since it only reads the config.
pub async fn get_config(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<AppConfig>>, ApiError> {
    let config = state.config.read().await;
    // Mask secrets for API display — shows that secrets are configured without exposing them
    let mut safe_config = config.clone();
    safe_config.mask_secrets();
    Ok(Json(ApiResponse::ok(safe_config)))
}

/// `PUT /api/v1/config` -- Replace the entire application configuration.
///
/// Accepts a full [`AppConfig`] JSON body, validates it, stops all currently running
/// flows, replaces the in-memory config, persists it to disk, and starts all flows
/// that have `enabled: true` in the new config, in the order a boot starts them
/// ([`AppConfig::flows_in_start_order`]). This is an atomic swap of the entire
/// configuration. A Hitless slot an earlier release accepted and validation now
/// refuses is repaired first, as at load
/// ([`crate::config::validation::repair_hitless_slots`]), and reported; so is
/// an AAC channel count the encoder has no mode for
/// ([`crate::config::validation::repair_aac_channel_counts`]), and an RTSP
/// `timeout_secs` outside 1-300 ([`crate::config::validation::repair_rtsp_inputs`],
/// which also reports an `rtsp_url` an edit of the input would refuse).
///
/// # Infrastructure secrets
///
/// An infrastructure secret the body leaves out keeps the node's own value.
/// [`get_config`] leaves every one of them out ([`AppConfig::mask_secrets`];
/// there is no placeholder to recognise), so the body a client reads, edits
/// and puts back carries none, and replacing the config wholesale used to
/// empty them all: the node secret, `server.auth`, `server.tls`, the tunnel
/// keys, the cellular routers' passwords. Only in memory at first —
/// `secrets.json` was not written while it would hold nothing — but the next
/// save with any secret in it rewrote the file without the node secret, and
/// the node could not authenticate to its manager after a restart.
/// They are kept by [`crate::config::secrets::SecretsConfig::merge_into`], as
/// on the manager's `update_config`, from the running config under its write
/// lock, so a rotation saved meanwhile is not written back over with the
/// secret it replaced.
///
/// A secret is kept only within a block the body keeps, because that is where
/// `merge_into` puts it back: `server.tls` and `server.auth` (every body
/// carries `server`), the manager's in its `manager` block, the NMOS bearer
/// token in `nmos_registration`, a tunnel's keys in the tunnel of that `id`
/// and a router password in the cellular uplink of that `interface`. A body
/// without the block, or with it `null`, removes the block and its secrets.
/// A body that names a different `manager.node_id` and leaves the secret out
/// keeps the running ID too: the secret brings the ID it was issued for.
///
/// An explicit `null` removes the secret it names
/// ([`SecretsConfig::forget_nulled`]). serde reads `null` and an absent key
/// alike, as `None`, so the body is taken as JSON and its nulls read there,
/// as `update_config` reads its pushed JSON for `recording`. Without that a
/// `PUT` could remove no secret at all, and nothing else turns `server.tls`
/// off: it has only two paths, neither of which may be empty. A `null`
/// `manager.node_id` removes the node secret with it, so a body naming a new
/// `registration_token` registers again at the next restart rather than
/// presenting the old pair. A tunnel the body adds or changes, a `null` key
/// included, is validated as `POST /api/v1/tunnels` validates it
/// (`validate_changed_tunnels`), so a relay tunnel's encryption key and a
/// direct tunnel's PSK cannot be removed while the tunnel stays.
///
/// A secret the body names is set, subject to validation like any field. This
/// is where a local admin parts from the manager, whose `update_config` may
/// set neither `server.auth` nor `server.tls`
/// ([`AppConfig::clear_node_local_secrets`]): these are the node's own API
/// access, and an admin authenticated to that API is who owns them — they
/// take effect at the next restart, since the router reads them once. A body
/// that names the setup token, `null` included, is refused instead
/// ([`ApiError::BadRequest`]): the node mints it, 256 random bits, to gate
/// `/setup` before any other credential exists, and no caller needs to choose
/// it — re-opening the wizard is `setup_enabled: true`, and the next start
/// mints a fresh one if none is held.
///
/// # Errors
///
/// - [`ApiError::BadRequest`] (400) if the body is not a config, the new config
///   fails validation (e.g., duplicate flow IDs, invalid addresses), a flow it
///   adds or changes brings an assembly the engine would refuse at the flow's
///   start ([`crate::config::validation::AssemblyRefusal`]; a flow the node
///   holds unchanged is not judged for that), a tunnel
///   it adds or changes fails the tunnel route's validation, a bonded input
///   or output it adds or changes sets `encryption_key` and has a RIST leg
///   (`validate_changed_bond_legs`), or the body names `setup_token`.
/// - [`ApiError::Internal`] (500) if persisting the config to disk fails, or if
///   individual flows fail to start (logged as errors but does not fail the request).
pub async fn replace_config(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<ApiResponse<AppConfig>>, ApiError> {
    if body.get("setup_token").is_some() {
        return Err(ApiError::BadRequest(
            "setup_token is minted by the node and cannot be set or cleared through the API; \
             leave it out (set setup_enabled: true to re-open the setup wizard)"
                .to_string(),
        ));
    }
    // Typed from the JSON rather than by the extractor, which keeps the JSON
    // for its nulls: see "Infrastructure secrets" above.
    let mut new_config =
        AppConfig::deserialize(&body).map_err(|e| ApiError::BadRequest(format!("not a valid config: {e}")))?;
    // A whole config repairs the Hitless slots, AAC channel counts and RTSP
    // timeouts earlier releases accepted rather than being refused for them,
    // as at load.
    let repairs = crate::config::validation::repair_hitless_slots(&mut new_config);
    let aac_repairs = crate::config::validation::repair_aac_channel_counts(&mut new_config);
    let rtsp_repairs = crate::config::validation::repair_rtsp_inputs(&mut new_config);

    // Held from here to the swap: see "Infrastructure secrets" above.
    let mut config = state.config.write().await;
    let mut kept = SecretsConfig::extract_from(&config);
    kept.forget_nulled(&body);
    kept.merge_into(&mut new_config);
    validate_config(&new_config).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    crate::config::validation::validate_changed_assemblies(&config, &new_config)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    crate::config::validation::validate_changed_output_delays(&config, &new_config)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    crate::config::validation::validate_changed_bond_legs(&config, &new_config)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    crate::config::validation::validate_changed_tunnels(&config.tunnels, &new_config.tunnels)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    repairs.report(state.flow_manager.event_sender());
    aac_repairs.report(state.flow_manager.event_sender());
    rtsp_repairs.report(state.flow_manager.event_sender());

    // Stop all running flows
    state.flow_manager.stop_all().await;

    *config = new_config.clone();
    save_config_split_async(state.config_path.clone(), state.secrets_path.clone(), config.clone()).await.map_err(|e| ApiError::Internal(e.to_string()))?;

    // Start all enabled flows from new config, in the order a boot starts
    // them: a flow owning an input another flow's assembly reads first.
    for flow in config.flows_in_start_order() {
        match config.resolve_flow(flow) {
            Ok(resolved) => {
                match state.flow_manager.create_flow(resolved).await {
                    Ok(_runtime) => {
                        #[cfg(feature = "webrtc")]
                        register_whip_if_needed(&state, &_runtime);
                        #[cfg(feature = "webrtc")]
                        register_whep_if_needed(&state, &_runtime);
                    }
                    Err(e) => tracing::error!("Failed to start flow '{}' after config replace: {e}", flow.id),
                }
            }
            Err(e) => tracing::error!("Failed to resolve flow '{}' after config replace: {e}", flow.id),
        }
    }

    tracing::info!("Replaced entire config with {} flow(s)", config.flows.len());
    // Mask secrets for API display
    let mut safe_config = new_config;
    safe_config.mask_secrets();
    Ok(Json(ApiResponse::ok(safe_config)))
}

/// `POST /api/v1/config/reload` -- Reload configuration from disk.
///
/// Reads the config file from [`AppState::config_path`], validates it, stops all
/// currently running flows, replaces the in-memory config with the disk version,
/// and starts all flows that have `enabled: true`, in the order a boot starts
/// them ([`AppConfig::flows_in_start_order`]). This is useful after manual
/// edits to the config file or after deploying a new config via external tooling.
/// Its Hitless slots, AAC channel counts and RTSP timeouts are repaired as at
/// load ([`crate::config::validation::repair_hitless_slots`],
/// [`crate::config::validation::repair_aac_channel_counts`],
/// [`crate::config::validation::repair_rtsp_inputs`]), the repair written
/// back to the file and reported.
///
/// # Errors
///
/// - [`ApiError::Internal`] (500) if the config file cannot be read or parsed.
/// - [`ApiError::BadRequest`] (400) if the loaded config fails validation.
///
/// Note: individual flow start failures are logged as errors but do not cause the
/// reload request itself to fail.
pub async fn reload_config(
    _admin: RequireAdmin,
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<AppConfig>>, ApiError> {
    let mut new_config = crate::config::persistence::load_config_split(&state.config_path, &state.secrets_path)
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    // Repaired, and the repair written back, as at load.
    let repairs = crate::config::validation::repair_hitless_slots(&mut new_config);
    let aac_repairs = crate::config::validation::repair_aac_channel_counts(&mut new_config);
    let rtsp_repairs = crate::config::validation::repair_rtsp_inputs(&mut new_config);
    validate_config(&new_config).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if !(repairs.is_empty() && aac_repairs.is_empty() && rtsp_repairs.is_empty())
        && let Err(e) = save_config_split_async(
            state.config_path.clone(),
            state.secrets_path.clone(),
            new_config.clone(),
        )
        .await
    {
        tracing::warn!(
            "could not write the repaired configuration back to {}: {e} — it runs repaired, and \
             the file keeps the old values until the next save",
            state.config_path.display()
        );
    }
    repairs.report(state.flow_manager.event_sender());
    aac_repairs.report(state.flow_manager.event_sender());
    rtsp_repairs.report(state.flow_manager.event_sender());

    // Stop all running flows
    state.flow_manager.stop_all().await;

    let mut config = state.config.write().await;
    *config = new_config.clone();

    // Start all enabled flows from reloaded config, in the order a boot
    // starts them: a flow owning an input another flow's assembly reads first.
    for flow in config.flows_in_start_order() {
        match config.resolve_flow(flow) {
            Ok(resolved) => {
                match state.flow_manager.create_flow(resolved).await {
                    Ok(_runtime) => {
                        #[cfg(feature = "webrtc")]
                        register_whip_if_needed(&state, &_runtime);
                        #[cfg(feature = "webrtc")]
                        register_whep_if_needed(&state, &_runtime);
                    }
                    Err(e) => tracing::error!("Failed to start flow '{}' after config reload: {e}", flow.id),
                }
            }
            Err(e) => tracing::error!("Failed to resolve flow '{}' after config reload: {e}", flow.id),
        }
    }

    tracing::info!(
        "Reloaded config from disk with {} flow(s)",
        config.flows.len()
    );
    // Mask secrets for API display
    let mut safe_config = new_config;
    safe_config.mask_secrets();
    Ok(Json(ApiResponse::ok(safe_config)))
}

/// `POST /api/v1/flows/{flow_id}/activate-input` — Select which input is active.
///
/// Atomically marks the target input `active = true` in the config, sets every
/// other input on the same flow to `active = false`, and tells the running
/// `FlowRuntime` to switch its active input. The actual switch is a single
/// watch channel update — no task restart, no reconnect gap. The flags are
/// set and the config persisted only once the running flow has switched, so a
/// refused Take leaves both as they were.
///
/// # Errors
///
/// - `NotFound` if the flow does not exist.
/// - `BadRequest` if `input_id` is not a member of the flow.
/// - `Conflict` if the flow's PID-bus assembler refused the Take, nothing
///   switched: a Switch slot it would move has a leg on the input that
///   carries another codec than the slot's PMT names
///   (`pid_bus_take_stream_type_mismatch`, with a Warning event of that code).
/// - `Internal` if the running flow failed the switch otherwise, an assembler
///   that gave no answer within 3 s included (nothing switched, a Warning
///   `pid_bus_assembler_unresponsive`).
///
/// The error body has no field for a code, so a refused Take's text ends with
/// it in brackets ([`TakeRefused`](crate::engine::ts_assembler::TakeRefused)).
pub async fn activate_input(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(flow_id): Path<String>,
    Json(req): Json<ActivateInputRequest>,
) -> Result<Json<ApiResponse<FlowConfig>>, ApiError> {
    let mut config = state.config.write().await;
    // Locate the target flow and verify the input is a member.
    let flow_idx = config
        .flows
        .iter()
        .position(|f| f.id == flow_id)
        .ok_or_else(|| ApiError::NotFound(format!("Flow '{}' not found", flow_id)))?;
    if !config.flows[flow_idx].input_ids.iter().any(|id| id == &req.input_id) {
        return Err(ApiError::BadRequest(format!(
            "Input '{}' is not a member of flow '{}'",
            req.input_id, flow_id
        )));
    }
    // Flip active flags in a copy of config.inputs for the members of this
    // flow, validated before the runtime is touched so a validation failure
    // leaves the state unchanged.
    let member_ids: Vec<String> = config.flows[flow_idx].input_ids.clone();
    let mut updated = config.clone();
    for def in updated.inputs.iter_mut() {
        if member_ids.contains(&def.id) {
            def.active = def.id == req.input_id;
        }
    }
    validate_config(&updated).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    // Apply the switch to the running flow before the flags land: a Take
    // the running flow refuses must not be recorded as made. If the flow is
    // not running we silently skip (the new active flag will take effect on
    // next start).
    if state.flow_manager.is_running(&flow_id) {
        state
            .flow_manager
            .switch_active_input(&flow_id, &req.input_id, req.splice_mode_override)
            .await
            .map_err(|e| {
                let refused = e.downcast_ref::<crate::engine::ts_assembler::TakeRefused>();
                match refused.map(|refused| refused.code) {
                    Some(crate::engine::ts_assembler::TakeRefused::STREAM_TYPE_MISMATCH) => {
                        ApiError::Conflict(e.to_string())
                    }
                    _ => ApiError::Internal(e.to_string()),
                }
            })?;
    }
    let flow_snapshot = updated.flows[flow_idx].clone();
    *config = updated;
    save_config_split_async(state.config_path.clone(), state.secrets_path.clone(), config.clone())
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    drop(config);
    Ok(Json(ApiResponse::ok(flow_snapshot)))
}

/// `POST /api/v1/outputs/{output_id}/active` — Toggle an output active/passive.
///
/// Sets the output's `active` flag and applies the definition as it stands now
/// on the running flow that lists it, starting or stopping the output task
/// without restarting the flow's input or any sibling output. With no running
/// flow listing it, only the flag changes, and flow start honours it. The flag
/// is persisted, and the config write guard is held across the toggle so nothing
/// else edits the output meanwhile.
///
/// # Errors
///
/// - `NotFound` if the output does not exist.
/// - `Internal` if the engine refuses the start, with the flag left as it was;
///   or if the config cannot be saved. A socket failure answers success: an
///   output opens its socket on its own task, after this returns.
pub async fn set_output_active(
    _admin: RequireAdmin,
    State(state): State<AppState>,
    Path(output_id): Path<String>,
    Json(req): Json<SetOutputActiveRequest>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let mut config = state.config.write().await;
    let outcome = apply_output_activation(&state.flow_manager, &mut config, &output_id, req.active)
        .await
        .map_err(ApiError::NotFound)?;
    save_config_split_async(state.config_path.clone(), state.secrets_path.clone(), config.clone())
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if let OutputActivation::Failed(message) = outcome {
        return Err(ApiError::Internal(message));
    }
    Ok(Json(ApiResponse::ok(())))
}

#[cfg(test)]
pub(crate) mod passive_output_tests {
    //! The REST routes that change or start an output honour `active`. Their
    //! outcomes are pinned at the engine and in `output_activation_tests` in
    //! `manager::client`; these pin that the REST mirrors take the same path.
    use super::whole_config_tests::state;
    use super::*;

    use tokio::sync::mpsc;

    use crate::config::models::OutputConfig;
    use crate::manager::events::Event;

    /// Flow `f1` running on a UDP input bound to `port`, listing `listed`, with
    /// `spare` defined and attached to nothing, behind the state the API serves
    /// it from.
    pub(crate) async fn running_flow(
        dir: &std::path::Path,
        port: u16,
        listed: Vec<OutputConfig>,
        spare: Vec<OutputConfig>,
    ) -> (AppState, mpsc::Receiver<Event>) {
        let (state, events) = state(dir);
        let flow: crate::config::models::FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "f1", "name": "f1", "input_ids": ["a"],
            "output_ids": listed.iter().map(|o| o.id().to_string()).collect::<Vec<_>>(),
        }))
        .expect("flow fixture");
        {
            let mut config = state.config.write().await;
            config.inputs = serde_json::from_value(serde_json::json!([{
                "id": "a", "name": "a", "active": true,
                "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
            }]))
            .expect("input fixture");
            config.outputs = listed;
            config.outputs.extend(spare);
            config.flows = vec![flow];
            let resolved = config.resolve_flow(&config.flows[0]).expect("resolve");
            state.flow_manager.create_flow(resolved).await.expect("create_flow");
        }
        (state, events)
    }

    pub(crate) fn udp_output(id: &str, port: u16, active: bool) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": active,
            "type": "udp", "dest_addr": format!("127.0.0.1:{port}")
        }))
        .expect("output fixture")
    }

    async fn stored_active(state: &AppState, id: &str) -> bool {
        let config = state.config.read().await;
        config.outputs.iter().find(|o| o.id() == id).expect("stored").active()
    }

    async fn post_active(
        state: &AppState,
        id: &str,
        active: bool,
    ) -> Result<Json<ApiResponse<()>>, ApiError> {
        set_output_active(
            RequireAdmin,
            State(state.clone()),
            Path(id.to_string()),
            Json(SetOutputActiveRequest { active }),
        )
        .await
    }

    /// Assigning attaches and persists; a passive output gets no task.
    #[tokio::test]
    async fn assigning_a_passive_output_does_not_start_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) =
            running_flow(dir.path(), 27870, vec![], vec![udp_output("o", 27871, false)]).await;
        let assigned = add_output(
            RequireAdmin,
            State(state.clone()),
            Path("f1".to_string()),
            Json(AddOutputRequest { output_id: "o".to_string() }),
        )
        .await;
        assert!(assigned.is_ok());
        assert!(!state.flow_manager.output_is_running("f1", "o").await);
        assert!(!stored_active(&state, "o").await);
        assert!(state.config.read().await.flows[0].output_ids.iter().any(|id| id == "o"));
        let _ = state.flow_manager.destroy_flow("f1").await;
    }

    /// The route acts on the definition in the config now, so an output
    /// assigned after the flow started can be switched on and off.
    #[tokio::test]
    async fn the_toggle_starts_and_stops_an_output_assigned_after_flow_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) =
            running_flow(dir.path(), 27872, vec![], vec![udp_output("o", 27873, false)]).await;
        state.config.write().await.flows[0].output_ids.push("o".to_string());

        assert!(post_active(&state, "o", true).await.is_ok());
        assert!(state.flow_manager.output_is_running("f1", "o").await);
        assert!(stored_active(&state, "o").await);
        assert!(state.config_path.exists(), "the flag is persisted");

        assert!(post_active(&state, "o", false).await.is_ok());
        assert!(!state.flow_manager.output_is_running("f1", "o").await);
        assert!(!stored_active(&state, "o").await);
        let _ = state.flow_manager.destroy_flow("f1").await;
    }

    #[tokio::test]
    async fn the_toggle_answers_404_for_an_unknown_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = running_flow(dir.path(), 27874, vec![], vec![]).await;
        assert!(matches!(post_active(&state, "ghost", true).await, Err(ApiError::NotFound(_))));
        assert!(!state.config_path.exists(), "nothing written");
        let _ = state.flow_manager.destroy_flow("f1").await;
    }

    /// 500, with the flag left as it was. Stated as an MXL output, which the
    /// engine refuses on a build without that feature.
    #[cfg(not(feature = "mxl"))]
    #[tokio::test]
    async fn the_toggle_answers_500_for_a_refused_start_with_the_flag_left_as_it_was() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mxl: OutputConfig = serde_json::from_value(serde_json::json!({
            "id": "m", "name": "m", "active": false, "type": "mxl_audio",
            "domain_path": "/dev/shm/bilbycast-test", "flow_name": "f",
        }))
        .expect("output fixture");
        let (state, _events) = running_flow(dir.path(), 27875, vec![mxl], vec![]).await;
        assert!(matches!(post_active(&state, "m", true).await, Err(ApiError::Internal(_))));
        assert!(!stored_active(&state, "m").await);
        let saved = std::fs::read_to_string(&state.config_path).expect("saved");
        let saved: serde_json::Value = serde_json::from_str(&saved).expect("saved is JSON");
        assert_eq!(saved["outputs"][0]["active"], false);
        let _ = state.flow_manager.destroy_flow("f1").await;
    }
}

#[cfg(test)]
mod assembly_swap_tests {
    //! `PUT /api/v1/flows/{id}/assembly` on a running flow.
    use super::*;

    use std::time::Duration;

    use super::whole_config_tests::state;
    use crate::config::models::FlowAssembly;
    use crate::engine::ts_assembler::PlanCommand;

    /// A swap whose client closes the connection before the answer runs to
    /// its end: the plan is saved, and the Hitless channels it retired are off
    /// the node's bus. The swap was dropped with the handler: on air unsaved,
    /// its retired channels on the bus for the life of the node.
    #[tokio::test]
    async fn a_swap_whose_client_goes_away_is_finished() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let assembly = |main: &str, backup: &str| -> FlowAssembly {
            let pid = |input_id: &str, pid: u16| {
                serde_json::json!({ "type": "pid", "input_id": input_id, "source_pid": pid })
            };
            let hitless = |of: u16| {
                serde_json::json!({ "type": "hitless", "mode": "primary_preference",
                                    "primary": pid(main, of), "backup": pid(backup, of) })
            };
            serde_json::from_value(serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": main, "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                    { "source": pid(main, 256), "out_pid": 512, "stream_type": 27 },
                    { "source": hitless(257), "out_pid": 513, "stream_type": 15 },
                    { "source": hitless(258), "out_pid": 514, "stream_type": 15 }
                ] }]
            }))
            .expect("assembly fixture")
        };
        let resolved = {
            let mut config = state.config.write().await;
            config.inputs = serde_json::from_value(serde_json::json!([
                { "id": "a", "name": "a", "type": "udp", "bind_addr": "127.0.0.1:29904" },
                { "id": "b", "name": "b", "type": "udp", "bind_addr": "127.0.0.1:29905" }
            ]))
            .expect("inputs fixture");
            config.flows = vec![
                serde_json::from_value(serde_json::json!({
                    "id": "f1", "name": "f1", "input_ids": ["a", "b"], "output_ids": [],
                    "assembly": assembly("a", "b")
                }))
                .expect("flow fixture"),
            ];
            config.resolve_flow(&config.flows[0]).expect("resolve")
        };
        let runtime = state.flow_manager.create_flow(resolved).await.expect("create_flow");
        // A failed assertion must not leave the flow running: its input
        // thread would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let state = state.clone();
            async move {
                let retired = [runtime.hitless_bus_key(513), runtime.hitless_bus_key(514)];
                let bus = state.flow_manager.node_es_bus();
                let on_bus = || retired.iter().filter(|key| bus.keys().contains(key)).count();
                assert_eq!(on_bus(), 2, "the slots' channels are on the bus");

                // The assembler holds the swap up until after the client goes.
                let (release, stalled) = tokio::sync::oneshot::channel();
                let assembler = runtime.pid_bus_assembler_handle.as_ref().expect("an assembler");
                assembler.plan_tx.send(PlanCommand::Stall { release: stalled }).await.expect("the assembler runs");
                let put = update_flow_assembly(
                    RequireAdmin,
                    State(state.clone()),
                    Path("f1".to_string()),
                    Json(assembly("b", "a")),
                );
                let answered = tokio::time::timeout(Duration::from_millis(200), put).await;
                assert!(answered.is_err(), "the client has gone before the answer");
                drop(release);

                let finished = async {
                    loop {
                        let saved = state.config.read().await.flows[0].assembly.clone();
                        if saved == Some(assembly("b", "a")) && state.config_path.exists() && on_bus() == 0 {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(10), finished)
                    .await
                    .expect("the plan is saved, and the retired channels off the bus");
            }
        });
        let outcome = checks.await;
        let _ = state.flow_manager.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
        let left: Vec<_> =
            state.flow_manager.node_es_bus().keys().into_iter().filter(|(id, _)| id.starts_with("hitless:")).collect();
        assert!(left.is_empty(), "the stop leaves no Hitless channel: {left:?}");
    }
}

#[cfg(test)]
mod whole_config_tests {
    //! The two REST routes that take a whole config. Both repair a Hitless
    //! slot an earlier release accepted, as the load does, instead of
    //! refusing it; and a `PUT` keeps the infrastructure secrets it leaves out.
    use super::*;

    use std::sync::Arc;
    use std::time::Instant;

    use tokio::sync::{RwLock, broadcast, mpsc};

    use crate::api::nmos_is05::Is05State;
    use crate::api::nmos_is08::Is08State;
    use crate::config::models::{HitlessMode, SlotSource};
    use crate::engine::manager::FlowManager;
    use crate::engine::resource_monitor::SystemResourceState;
    use crate::manager::events::Event;
    use crate::tunnel::manager::TunnelManager;

    /// The API's state over an empty config, its files in `dir`; the event
    /// receiver is returned.
    pub(super) fn state(dir: &std::path::Path) -> (AppState, mpsc::Receiver<Event>) {
        let (event_sender, events) = crate::manager::events::event_channel();
        let resource_state = Arc::new(SystemResourceState::new());
        let flow_manager = Arc::new(FlowManager::new(
            Arc::new(crate::stats::collector::StatsCollector::new()),
            false,
            event_sender.clone(),
            resource_state.clone(),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let (ws_stats_tx, _) = broadcast::channel(4);
        let state = AppState {
            config: Arc::new(RwLock::new(AppConfig::default())),
            config_path: dir.join("config.json"),
            secrets_path: dir.join("secrets.json"),
            flow_manager,
            tunnel_manager: Arc::new(TunnelManager::new(event_sender.clone())),
            start_time: Instant::now(),
            ws_stats_tx,
            auth_state: None,
            is05_state: Arc::new(Is05State::new()),
            is08_state: Is08State::load_or_default(dir.join("nmos_channel_map.json")),
            #[cfg(feature = "webrtc")]
            webrtc_sessions: None,
            event_sender: Some(event_sender),
            resource_state,
            standby_listeners: None,
            token_rate_limiter: None,
            manager_link: crate::manager::link_state::ManagerLinkState::new(false),
            ptp_node_state: crate::engine::st2110::ptp::PtpStateHandle::new(0),
            api_listen: Arc::new(
                crate::api::listen::ApiListen::from_server(&Default::default())
                    .expect("the default bind parses"),
            ),
        };
        (state, events)
    }

    /// A config an earlier release accepted: flow "f"'s seq-aware slot has
    /// an SRT backup, which carries no sequence number.
    fn pre_upgrade_config() -> AppConfig {
        let pid = |input_id: &str| serde_json::json!({ "type": "pid", "input_id": input_id, "source_pid": 256 });
        let mut config = serde_json::to_value(AppConfig::default()).expect("serialise");
        config.as_object_mut().unwrap().extend(
            serde_json::json!({
                "inputs": [
                    { "id": "in-a", "name": "in-a", "type": "rtp", "bind_addr": "127.0.0.1:29895" },
                    { "id": "in-b", "name": "in-b", "type": "srt", "mode": "listener",
                      "local_addr": "127.0.0.1:29896" }
                ],
                "flows": [{
                    "id": "f", "name": "f", "enabled": false,
                    "input_ids": ["in-a", "in-b"], "output_ids": [],
                    "assembly": {
                        "kind": "spts",
                        "pcr_source": { "input_id": "in-a", "pid": 256 },
                        "programs": [{
                            "program_number": 1, "pmt_pid": 4096,
                            // The PCR from a slot of its own: a Hitless
                            // slot carries its merger's output, not its legs.
                            "streams": [{
                                "out_pid": 256, "stream_type": 27,
                                "source": { "type": "hitless", "mode": "seq_aware",
                                            "primary": pid("in-a"), "backup": pid("in-b") }
                            }, {
                                "out_pid": 257, "stream_type": 15,
                                "source": { "type": "pid", "input_id": "in-a", "source_pid": 257 }
                            }]
                        }]
                    }
                }]
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        serde_json::from_value(config).expect("config fixture")
    }

    /// `POST /api/v1/flows` and `PUT /api/v1/flows/{id}` refuse an enabled
    /// flow an input another enabled flow holds — 400, the whole-config
    /// message, nothing started or saved. They validated the flow alone and
    /// saved one input in two enabled flows, a config the next load refused.
    #[tokio::test]
    async fn create_and_update_refuse_an_input_another_flow_holds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let flow = |id: &str, enabled: bool, inputs: &[&str]| -> FlowConfig {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "enabled": enabled, "input_ids": inputs, "output_ids": []
            }))
            .expect("flow fixture")
        };
        {
            let mut config = state.config.write().await;
            config.inputs = serde_json::from_value(serde_json::json!([
                { "id": "a", "name": "a", "type": "udp", "bind_addr": "127.0.0.1:29900" },
                { "id": "b", "name": "b", "type": "udp", "bind_addr": "127.0.0.1:29901" }
            ]))
            .expect("inputs fixture");
            config.flows = vec![flow("g", true, &["a"]), flow("h", false, &["b"])];
        }
        let held = |message: String| {
            assert!(message.contains("already assigned to another flow ('g')"), "{message}");
        };

        let created = create_flow(RequireAdmin, State(state.clone()), Json(flow("f", true, &["a"]))).await;
        assert!(matches!(created, Err(ApiError::BadRequest(_))), "400");
        held(refusal(created));
        let updated = update_flow(
            RequireAdmin,
            State(state.clone()),
            Path("h".to_string()),
            Json(flow("h", true, &["a", "b"])),
        )
        .await;
        assert!(matches!(updated, Err(ApiError::BadRequest(_))), "400");
        held(refusal(updated));
        let config = state.config.read().await.clone();
        assert_eq!(config.flows.len(), 2, "nothing saved");
        assert!(!config.flows[1].enabled && config.flows[1].input_ids == ["b"]);
        assert!(!state.config_path.exists(), "nothing written");
        assert!(state.flow_manager.get_runtime("f").is_none() && state.flow_manager.get_runtime("h").is_none());
    }

    /// `POST /api/v1/flows/{id}/start` starts a disabled flow too, so it is
    /// judged as running: refused 400 while another flow runs one of its
    /// inputs — an enabled one, or a disabled one it started — and nothing
    /// starts. It checked nothing, and started a second runtime of the input.
    #[tokio::test]
    async fn start_refuses_an_input_another_flow_runs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let flow = |id: &str, enabled: bool, inputs: &[&str]| -> FlowConfig {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "enabled": enabled, "input_ids": inputs, "output_ids": []
            }))
            .expect("flow fixture")
        };
        {
            let mut config = state.config.write().await;
            config.inputs = serde_json::from_value(serde_json::json!([
                { "id": "a", "name": "a", "type": "udp", "bind_addr": "127.0.0.1:29902" },
                { "id": "b", "name": "b", "type": "udp", "bind_addr": "127.0.0.1:29903" }
            ]))
            .expect("inputs fixture");
            config.flows = vec![
                flow("g", true, &["a"]),
                flow("parked", false, &["a"]),
                flow("p1", false, &["b"]),
                flow("p2", false, &["b"]),
            ];
        }
        let start = |id: &str| start_flow(RequireAdmin, State(state.clone()), Path(id.to_string()));

        let started = start("parked").await;
        assert!(matches!(started, Err(ApiError::BadRequest(_))), "400");
        assert!(refusal(started).contains("already assigned to another flow ('g')"));
        assert!(state.flow_manager.get_runtime("parked").is_none(), "nothing started");

        assert!(start("p1").await.is_ok(), "no other flow runs b");
        let started = start("p2").await;
        assert!(refusal(started).contains("already assigned to another flow ('p1')"), "p1 runs b, saved disabled");
        assert!(state.flow_manager.get_runtime("p2").is_none(), "nothing started");
        let _ = state.flow_manager.destroy_flow("p1").await;
    }

    /// What a refused request answered.
    fn refusal<T>(result: Result<T, ApiError>) -> String {
        match result {
            Ok(_) => String::new(),
            Err(ApiError::NotFound(e) | ApiError::BadRequest(e) | ApiError::Conflict(e) | ApiError::Internal(e)) => e,
        }
    }

    /// The slot is on primary preference in memory and on disk, and the
    /// repair was reported.
    async fn assert_repaired(state: &AppState, events: &mut mpsc::Receiver<Event>) {
        match &state.config.read().await.flows[0].assembly.as_ref().unwrap().programs[0].streams[0]
            .source
        {
            SlotSource::Hitless { mode, .. } => assert_eq!(*mode, HitlessMode::PrimaryPreference),
            other => panic!("{other:?}"),
        }
        let saved = std::fs::read_to_string(&state.config_path).expect("persisted");
        assert!(saved.contains("\"hitless\"") && !saved.contains("seq_aware"), "{saved}");
        let reported = std::iter::from_fn(|| events.try_recv().ok()).any(|e| {
            e.details.as_ref().is_some_and(|d| {
                d["error_code"] == "hitless_seq_aware_leg_unsequenced"
                    && d["repaired_to"] == "primary_preference"
            })
        });
        assert!(reported, "the repair is reported");
    }

    /// `POST /api/v1/config/reload` of such a config on disk: repaired,
    /// written back and reported. It was refused with 400.
    #[tokio::test]
    async fn reload_repairs_an_unsequenced_seq_aware_slot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, mut events) = state(dir.path());
        crate::config::persistence::save_config_split(
            &state.config_path,
            &state.secrets_path,
            &pre_upgrade_config(),
        )
        .expect("write the config to reload");
        let reloaded = reload_config(RequireAdmin, State(state.clone())).await;
        assert!(reloaded.is_ok(), "a whole config is repaired, not refused: {}", refusal(reloaded));
        assert_repaired(&state, &mut events).await;
    }

    /// `PUT /api/v1/config` of such a config: repaired, saved and reported.
    /// It was refused with 400.
    #[tokio::test]
    async fn put_config_repairs_an_unsequenced_seq_aware_slot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, mut events) = state(dir.path());
        let body = serde_json::to_value(pre_upgrade_config()).expect("serialise");
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
        assert!(replaced.is_ok(), "a whole config is repaired, not refused: {}", refusal(replaced));
        assert_repaired(&state, &mut events).await;
    }

    /// A config an earlier release accepted with RTSP inputs an edit now
    /// refuses: `timeout_secs` 0 and 600, which it read nowhere, and an
    /// `rtsps://` URL, which never connected.
    fn pre_upgrade_rtsp_config() -> AppConfig {
        let mut config = serde_json::to_value(AppConfig::default()).expect("serialise");
        config["inputs"] = serde_json::json!([
            { "id": "cam-a", "name": "cam-a", "type": "rtsp", "rtsp_url": "rtsp://camera.local/s", "timeout_secs": 0 },
            { "id": "cam-b", "name": "cam-b", "type": "rtsp", "rtsp_url": "rtsps://camera.local/s", "timeout_secs": 600 }
        ]);
        serde_json::from_value(config).expect("config fixture")
    }

    /// The timeouts set to 300 in memory and on disk — 0 bounded nothing,
    /// so it gets the most time the bound allows — the URL kept, and both
    /// reported.
    async fn assert_rtsp_repaired(state: &AppState, events: &mut mpsc::Receiver<Event>) {
        let kept: Vec<_> = state
            .config
            .read()
            .await
            .inputs
            .iter()
            .map(|i| match &i.config {
                crate::config::models::InputConfig::Rtsp(r) => (r.rtsp_url.clone(), r.timeout_secs),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            kept,
            [("rtsp://camera.local/s".to_string(), 300), ("rtsps://camera.local/s".to_string(), 300)]
        );
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state.config_path).expect("persisted")).expect("json");
        assert_eq!((saved["inputs"][0]["timeout_secs"].as_u64(), saved["inputs"][1]["timeout_secs"].as_u64()), (Some(300), Some(300)));
        assert_eq!(saved["inputs"][1]["rtsp_url"], "rtsps://camera.local/s");
        let codes: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| Some((e.input_id?, e.details?["error_code"].as_str()?.to_string())))
            .collect();
        for want in [("cam-a", "rtsp_timeout_repaired"), ("cam-b", "rtsp_timeout_repaired"), ("cam-b", "rtsps_unsupported")] {
            assert!(codes.iter().any(|(i, c)| (i.as_str(), c.as_str()) == want), "{want:?} in {codes:?}");
        }
    }

    /// `POST /api/v1/config/reload` of such a config: repaired, written back,
    /// kept and reported. It was refused with 400.
    #[tokio::test]
    async fn reload_repairs_rtsp_timeouts_and_keeps_rtsps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, mut events) = state(dir.path());
        crate::config::persistence::save_config_split(&state.config_path, &state.secrets_path, &pre_upgrade_rtsp_config())
            .expect("write the config to reload");
        let reloaded = reload_config(RequireAdmin, State(state.clone())).await;
        assert!(reloaded.is_ok(), "a whole config is repaired, not refused: {}", refusal(reloaded));
        assert_rtsp_repaired(&state, &mut events).await;
    }

    /// `PUT /api/v1/config` of such a config: repaired, saved, kept and
    /// reported. It was refused with 400.
    #[tokio::test]
    async fn put_config_repairs_rtsp_timeouts_and_keeps_rtsps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, mut events) = state(dir.path());
        let body = serde_json::to_value(pre_upgrade_rtsp_config()).expect("serialise");
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
        assert!(replaced.is_ok(), "a whole config is repaired, not refused: {}", refusal(replaced));
        assert_rtsp_repaired(&state, &mut events).await;
    }

    /// Flow `reader`, assembled from input `h` and with its PCR there, listed
    /// ahead of flow `host`, which owns `h` (UDP on `port`).
    fn reader_ahead_of_host(port: u16) -> AppConfig {
        let mut config = serde_json::to_value(AppConfig::default()).expect("serialise");
        config["inputs"] = serde_json::json!([
            { "id": "h", "name": "h", "type": "udp", "bind_addr": format!("127.0.0.1:{port}") }
        ]);
        config["flows"] = serde_json::json!([{
            "id": "reader", "name": "reader", "enabled": true, "input_ids": [], "output_ids": [],
            "assembly": {
                "kind": "spts",
                "pcr_source": { "input_id": "h", "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [{
                    "out_pid": 256, "stream_type": 27,
                    "source": { "type": "pid", "input_id": "h", "source_pid": 256 }
                }]}]
            }
        }, {
            "id": "host", "name": "host", "enabled": true, "input_ids": ["h"], "output_ids": []
        }]);
        serde_json::from_value(config).expect("config fixture")
    }

    /// The flows the "started" events since the last look name, in order.
    fn started(events: &mut mpsc::Receiver<Event>) -> Vec<String> {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| Some(e.message.strip_prefix("Flow '")?.strip_suffix("' started")?.to_string()))
            .collect()
    }

    /// `PUT /api/v1/config` and `POST /api/v1/config/reload` start a flow
    /// owning an input another flow's assembly reads ahead of that flow, as a
    /// boot does, whatever their order in `flows`: an Essence slot on the
    /// input resolves against its catalogue at its flow's start, and a PCR
    /// source there is sampled from the input only if it runs then. They
    /// started the flows in `flows` order.
    #[tokio::test]
    async fn a_whole_config_starts_a_flow_owning_an_input_another_reads_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, mut events) = state(dir.path());
        let checks = {
            let state = state.clone();
            async move {
                let body = serde_json::to_value(reader_ahead_of_host(29970)).expect("serialise");
                let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
                assert!(replaced.is_ok(), "{}", refusal(replaced));
                assert_eq!(started(&mut events), ["host", "reader"], "PUT");
                let reloaded = reload_config(RequireAdmin, State(state)).await;
                assert!(reloaded.is_ok(), "{}", refusal(reloaded));
                assert_eq!(started(&mut events), ["host", "reader"], "reload");
            }
        };
        // Stopped whether they pass or not: a running input's thread would
        // hold the test runtime's shutdown for ever.
        let outcome = tokio::spawn(checks).await;
        state.flow_manager.stop_all().await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    // ── Infrastructure secrets ─────────────────────────────────────

    const JWT_SECRET: &str = "node-local-jwt-secret-32-characters-long";

    fn tunnel(id: &str, local_port: u16) -> crate::tunnel::TunnelConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "protocol": "udp", "mode": "direct", "direction": "egress",
            "local_addr": format!("127.0.0.1:{local_port}"),
            "peer_addr": "127.0.0.1:29911",
            "tunnel_encryption_key": "a".repeat(64),
            "tunnel_bind_secret": "b".repeat(64),
            "tunnel_psk": "direct-tunnel-psk",
        }))
        .expect("tunnel fixture")
    }

    /// A relay tunnel, which carries its media end-to-end encrypted with
    /// the key it holds.
    fn relay_tunnel(id: &str, local_port: u16) -> crate::tunnel::TunnelConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "protocol": "udp", "mode": "relay", "direction": "egress",
            "local_addr": format!("127.0.0.1:{local_port}"),
            "relay_addrs": ["127.0.0.1:4433"],
            "tunnel_encryption_key": "a".repeat(64),
        }))
        .expect("relay tunnel fixture")
    }

    /// Run `node` in `state`, as a load leaves it, with its files written.
    async fn install(state: &AppState, node: AppConfig) {
        crate::config::persistence::save_config_split(&state.config_path, &state.secrets_path, &node)
            .expect("write the node's files");
        *state.config.write().await = node;
    }

    /// Put the node in `state` as it runs after a load — registered with its
    /// manager, its API behind auth and TLS, holding a tunnel's keys and its
    /// setup token — with its files written.
    async fn provision(state: &AppState, tunnel: crate::tunnel::TunnelConfig) {
        let mut node = AppConfig {
            manager: Some(
                serde_json::from_value(serde_json::json!({
                    "enabled": true,
                    "urls": ["wss://manager.example/ws/node"],
                    "node_id": "node-1",
                    "node_secret": "node-secret",
                }))
                .expect("manager fixture"),
            ),
            setup_token: Some("node-minted-token".into()),
            tunnels: vec![tunnel],
            ..Default::default()
        };
        node.server.auth = Some(auth(JWT_SECRET));
        node.server.tls = Some(crate::config::models::TlsConfig {
            cert_path: "/etc/bilbycast/edge-cert.pem".into(),
            key_path: "/etc/bilbycast/edge-key.pem".into(),
        });
        install(state, node).await;
    }

    fn auth(jwt_secret: &str) -> crate::api::auth::AuthConfig {
        serde_json::from_value(serde_json::json!({
            "enabled": true,
            "jwt_secret": jwt_secret,
            "clients": [{ "client_id": "admin", "client_secret": "admin-secret", "role": "admin" }],
        }))
        .expect("auth fixture")
    }

    /// What `GET /api/v1/config` answers, as JSON, as a client over HTTP
    /// reads it.
    async fn masked_get_body(state: &AppState) -> serde_json::Value {
        let Ok(Json(got)) = get_config(State(state.clone())).await else {
            panic!("GET /api/v1/config failed");
        };
        let body = serde_json::to_value(&got).expect("serialise");
        assert!(body["data"]["manager"].get("node_secret").is_none(), "the GET leaves the secret out: {body}");
        body["data"].clone()
    }

    /// The running config, and what a restart reads.
    async fn running_and_restarted(state: &AppState) -> [(&'static str, AppConfig); 2] {
        let restarted = crate::config::persistence::load_config_split(&state.config_path, &state.secrets_path)
            .expect("what a restart reads");
        [("running", state.config.read().await.clone()), ("restarted", restarted)]
    }

    fn assert_holds_every_secret(config: &AppConfig, tunnel_id: &str, what: &str) {
        let manager = config.manager.as_ref().unwrap_or_else(|| panic!("{what}: no manager section"));
        assert_eq!(manager.node_id.as_deref(), Some("node-1"), "{what}");
        assert_eq!(manager.node_secret.as_deref(), Some("node-secret"), "{what}: the node secret");
        let auth = config.server.auth.as_ref().unwrap_or_else(|| panic!("{what}: the API auth is gone"));
        assert!(auth.enabled, "{what}");
        assert_eq!(auth.jwt_secret, JWT_SECRET, "{what}");
        assert_eq!(config.setup_token.as_deref(), Some("node-minted-token"), "{what}");
        let tunnel = config.tunnels.iter().find(|t| t.id == tunnel_id).unwrap_or_else(|| panic!("{what}: no tunnel"));
        assert_eq!(tunnel.tunnel_encryption_key, Some("a".repeat(64)), "{what}: the tunnel key");
        assert_eq!(tunnel.tunnel_bind_secret, Some("b".repeat(64)), "{what}: the bind secret");
        assert!(config.server.tls.is_some(), "{what}: the API's TLS is gone");
    }

    /// `PUT` the masked `GET` body back, then save as any later change does.
    /// The `PUT` emptied every infrastructure secret in memory; `secrets.json`
    /// held on only while nothing was left to write, and the next save with a
    /// secret in it — here a tunnel the manager creates — rewrote it without
    /// the node secret, so a restart could not authenticate to the manager.
    #[tokio::test]
    async fn putting_back_the_masked_get_body_keeps_every_secret() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let existing = "11111111-2222-3333-4444-555555555555";
        provision(&state, tunnel(existing, 29901)).await;

        let body = masked_get_body(&state).await;
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
        assert!(replaced.is_ok(), "the masked GET body must be accepted: {}", refusal(replaced));

        let saved = {
            let mut running = state.config.write().await;
            running.tunnels.push(tunnel("66666666-7777-8888-9999-000000000000", 29902));
            running.clone()
        };
        crate::config::persistence::save_config_split(&state.config_path, &state.secrets_path, &saved)
            .expect("the next save");
        let restarted = crate::config::persistence::load_config_split(&state.config_path, &state.secrets_path)
            .expect("what a restart reads");
        assert_holds_every_secret(&restarted, existing, "secrets.json after the next save");
        assert_holds_every_secret(&*state.config.read().await, existing, "the running config");
    }

    /// A local admin sets the API auth a `PUT` names — the manager may not —
    /// and is refused a setup token, which only the node mints.
    #[tokio::test]
    async fn a_put_sets_the_auth_it_names_and_is_refused_a_setup_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        provision(&state, tunnel("11111111-2222-3333-4444-555555555555", 29903)).await;
        let rotated = "rotated-jwt-secret-also-32-characters-long";

        let mut body = masked_get_body(&state).await;
        body["server"]["auth"] = serde_json::to_value(auth(rotated)).expect("serialise");
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
        assert!(replaced.is_ok(), "{}", refusal(replaced));
        for (what, config) in running_and_restarted(&state).await {
            assert_eq!(config.server.auth.as_ref().map(|a| a.jwt_secret.as_str()), Some(rotated), "{what}");
            assert_eq!(config.manager.unwrap().node_secret.as_deref(), Some("node-secret"), "{what}");
        }

        // Neither set nor cleared: `null` names it too.
        for named in [serde_json::json!("chosen-by-the-caller"), serde_json::Value::Null] {
            let mut body = masked_get_body(&state).await;
            body["setup_token"] = named.clone();
            let refused = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
            assert!(refusal(refused).contains("setup_token"), "a PUT naming setup_token {named} must be refused");
            assert_eq!(state.config.read().await.setup_token.as_deref(), Some("node-minted-token"));
        }
    }

    /// An explicit `null` removes the secret it names, where leaving it out
    /// keeps it. serde reads both as `None`, so every `null` used to be put
    /// back: nothing a `PUT` could say turned the API's TLS off.
    #[tokio::test]
    async fn a_put_removes_the_secrets_it_names_null() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let id = "11111111-2222-3333-4444-555555555555";
        provision(&state, tunnel(id, 29904)).await;

        let mut body = masked_get_body(&state).await;
        body["server"]["tls"] = serde_json::Value::Null;
        body["server"]["auth"] = serde_json::Value::Null;
        body["tunnels"][0]["tunnel_bind_secret"] = serde_json::Value::Null;
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
        assert!(replaced.is_ok(), "{}", refusal(replaced));

        for (what, config) in running_and_restarted(&state).await {
            assert!(config.server.tls.is_none(), "{what}: TLS named null is still configured");
            assert!(config.server.auth.is_none(), "{what}: auth named null is still configured");
            let tunnel = config.tunnels.iter().find(|t| t.id == id).expect("the tunnel");
            assert!(tunnel.tunnel_bind_secret.is_none(), "{what}: the bind secret named null");
            // What the body left out is kept.
            assert_eq!(tunnel.tunnel_encryption_key, Some("a".repeat(64)), "{what}");
            assert_eq!(config.manager.unwrap().node_secret.as_deref(), Some("node-secret"), "{what}");
        }
    }

    /// A body that drops the node ID and names a new registration token
    /// registers again at the next restart. Its secret, left out, was kept
    /// and brought its node ID back, so the restart presented the old pair
    /// and never the token.
    #[tokio::test]
    async fn a_put_dropping_the_node_id_registers_with_the_token_it_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        provision(&state, tunnel("11111111-2222-3333-4444-555555555555", 29905)).await;

        let mut body = masked_get_body(&state).await;
        body["manager"]["node_id"] = serde_json::Value::Null;
        body["manager"]["registration_token"] = "new-registration-token".into();
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
        assert!(replaced.is_ok(), "{}", refusal(replaced));

        for (what, config) in running_and_restarted(&state).await {
            let manager = config.manager.expect("the manager block");
            assert_eq!(manager.node_id, None, "{what}");
            assert_eq!(manager.node_secret, None, "{what}: the secret outlived its node ID");
            assert_eq!(manager.registration_token.as_deref(), Some("new-registration-token"), "{what}");
        }
    }

    /// A `null` on the node's last infrastructure secret removes it at the
    /// restart too. `secrets.json` was not written while it would hold
    /// nothing, so the restart loaded the secret back from it.
    #[tokio::test]
    async fn a_put_removes_the_last_secret_it_names_null() {
        let tls = || crate::config::models::TlsConfig {
            cert_path: "/etc/bilbycast/edge-cert.pem".into(),
            key_path: "/etc/bilbycast/edge-key.pem".into(),
        };
        let registered = AppConfig {
            setup_enabled: false,
            manager: Some(
                serde_json::from_value(serde_json::json!({
                    "enabled": true,
                    "urls": ["wss://manager.example/ws/node"],
                    "node_id": "node-1",
                    "node_secret": "node-secret",
                }))
                .expect("manager fixture"),
            ),
            ..Default::default()
        };
        let mut standalone = AppConfig { setup_enabled: false, ..Default::default() };
        standalone.server.tls = Some(tls());
        let mut standalone_with_auth = standalone.clone();
        standalone_with_auth.server.auth = Some(auth(JWT_SECRET));

        for (node, nulled) in [
            (&registered, &["manager", "node_secret"][..]),
            (&registered, &["manager", "node_id"][..]),
            (&standalone, &["server", "tls"][..]),
            (&standalone_with_auth, &["server", "tls", "auth"][..]),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let (state, _events) = state(dir.path());
            install(&state, node.clone()).await;

            let mut body = masked_get_body(&state).await;
            for key in &nulled[1..] {
                body[nulled[0]][*key] = serde_json::Value::Null;
            }
            let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
            assert!(replaced.is_ok(), "{nulled:?}: {}", refusal(replaced));

            for (what, config) in running_and_restarted(&state).await {
                let what = format!("{what}, {nulled:?} named null");
                assert!(SecretsConfig::extract_from(&config).is_empty(), "{what}: a secret is still held");
                assert!(config.server.tls.is_none() && config.server.auth.is_none(), "{what}");
                if let Some(manager) = config.manager {
                    assert_eq!(manager.node_secret, None, "{what}");
                }
            }
        }
    }

    /// A tunnel the `PUT` adds or changes is validated as on
    /// `POST /api/v1/tunnels`. A relay tunnel's key named `null` was saved,
    /// and the next start forwarded its media across the relay unencrypted;
    /// a direct tunnel's PSK named `null` left a tunnel that does not start.
    #[tokio::test]
    async fn a_put_cannot_leave_a_tunnel_that_will_not_start_or_is_unencrypted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let relay = "11111111-2222-3333-4444-555555555555";
        let direct = "66666666-7777-8888-9999-000000000000";
        provision(&state, relay_tunnel(relay, 29906)).await;
        let mut node = state.config.read().await.clone();
        node.tunnels.push(tunnel(direct, 29907));
        install(&state, node).await;

        let body = masked_get_body(&state).await;
        let mut nulled_key = body.clone();
        nulled_key["tunnels"][0]["tunnel_encryption_key"] = serde_json::Value::Null;
        let mut nulled_psk = body.clone();
        nulled_psk["tunnels"][1]["tunnel_psk"] = serde_json::Value::Null;
        // Added under a new id, with no key: no null involved.
        let mut added_keyless = body;
        let mut keyless_relay = relay_tunnel("12121212-3434-5656-7878-909090909090", 29908);
        keyless_relay.tunnel_encryption_key = None;
        added_keyless["tunnels"].as_array_mut().unwrap().push(serde_json::to_value(keyless_relay).expect("serialise"));

        for (names, body) in [
            ("tunnel_encryption_key", nulled_key),
            ("tunnel_psk", nulled_psk),
            ("tunnel_encryption_key", added_keyless),
        ] {
            let refused = refusal(replace_config(RequireAdmin, State(state.clone()), Json(body)).await);
            assert!(refused.contains(names), "a PUT leaving a tunnel without its {names} must be refused: {refused:?}");

            for (what, config) in running_and_restarted(&state).await {
                assert_eq!(config.tunnels.len(), 2, "{what}");
                let held = |id: &str| config.tunnels.iter().find(|t| t.id == id).expect("the tunnel").clone();
                assert_eq!(held(relay).tunnel_encryption_key, Some("a".repeat(64)), "{what}");
                assert_eq!(held(direct).tunnel_psk.as_deref(), Some("direct-tunnel-psk"), "{what}");
            }
        }
    }

    /// A tunnel the body leaves as it runs is not validated again: a node may
    /// hold one the tunnel route would refuse (the boot gate does not run
    /// that validation), and every edit put back around it would be refused.
    #[tokio::test]
    async fn a_put_leaves_a_tunnel_it_does_not_change_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let mut keyless_relay = relay_tunnel("11111111-2222-3333-4444-555555555555", 29909);
        keyless_relay.tunnel_encryption_key = None;
        install(&state, AppConfig { tunnels: vec![keyless_relay], ..Default::default() }).await;

        let mut body = masked_get_body(&state).await;
        body["device_name"] = "renamed".into();
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(body)).await;
        assert!(replaced.is_ok(), "an unchanged tunnel must not refuse the edit: {}", refusal(replaced));
        assert_eq!(state.config.read().await.device_name.as_deref(), Some("renamed"));
    }
}

#[cfg(test)]
mod psi_limit_tests {
    //! An assembly whose PAT or PMT would not fit the one TS packet the
    //! assembler sends each in, or with a shape the engine cannot play
    //! (`config::validation::AssemblyRefusal`), on the REST routes that write
    //! one.
    use super::*;

    use super::whole_config_tests::state;
    use crate::config::models::FlowAssembly;

    fn refusal<T>(result: Result<T, ApiError>) -> String {
        match result {
            Err(ApiError::BadRequest(e)) => e,
            Err(ApiError::NotFound(e) | ApiError::Conflict(e) | ApiError::Internal(e)) => {
                panic!("not a 400: {e}")
            }
            Ok(_) => panic!("taken"),
        }
    }

    /// An MPTS of `programs` programs of `streams` streams each from `input`.
    fn assembly(input: &str, programs: u16, streams: u16) -> FlowAssembly {
        serde_json::from_value(serde_json::json!({
            "kind": "mpts",
            "pcr_source": { "input_id": input, "pid": 256 },
            "programs": (0..programs).map(|p| serde_json::json!({
                "program_number": p + 1,
                "pmt_pid": 0x1000 + p,
                "streams": (0..streams).map(|i| serde_json::json!({
                    "source": { "type": "pid", "input_id": input, "source_pid": 256 + i },
                    "out_pid": 0x100 + 0x40 * p + i,
                    "stream_type": 27,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }))
        .expect("assembly fixture")
    }

    fn flow(id: &str, enabled: bool, input: &str, assembly: FlowAssembly) -> FlowConfig {
        let mut flow: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "enabled": enabled, "input_ids": [input], "output_ids": []
        }))
        .expect("flow fixture");
        flow.assembly = Some(assembly);
        flow
    }

    /// `POST` / `PUT /api/v1/flows`, `PUT /api/v1/flows/{id}/assembly` and
    /// `PUT /api/v1/config` refuse a PMT of 34 streams or a PAT of 43
    /// programs with 400 naming `pid_bus_psi_too_large`, before anything is
    /// saved, started or swapped. They took it: a started flow's assembler
    /// panicked writing past the packet, and a swap was saved and acked. A
    /// whole config that keeps such a flow the node already holds unchanged
    /// is taken, as the load takes it, and so is an edit of that flow that
    /// leaves its assembly alone: the flow is refused at its start.
    #[tokio::test]
    async fn the_routes_refuse_an_assembly_past_one_psi_packet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        {
            let mut config = state.config.write().await;
            config.inputs = serde_json::from_value(serde_json::json!([
                { "id": "a", "name": "a", "type": "udp", "bind_addr": "127.0.0.1:29921" },
                { "id": "b", "name": "b", "type": "udp", "bind_addr": "127.0.0.1:29922" }
            ]))
            .expect("inputs fixture");
            // Held from before the limit, as a `config.json` loaded at boot.
            config.flows = vec![flow("held", false, "a", assembly("a", 1, 34))];
        }
        let names = |message: String, what: &str| {
            assert!(message.contains("pid_bus_psi_too_large"), "{message}");
            assert!(message.contains(what), "{message}");
        };

        let created =
            create_flow(RequireAdmin, State(state.clone()), Json(flow("new", false, "a", assembly("a", 1, 34))))
                .await;
        names(refusal(created), "program 1 has 34 streams");
        let created =
            create_flow(RequireAdmin, State(state.clone()), Json(flow("new", false, "a", assembly("a", 43, 1))))
                .await;
        names(refusal(created), "43 programs");
        let updated = update_flow(
            RequireAdmin,
            State(state.clone()),
            Path("held".to_string()),
            Json(flow("held", false, "a", assembly("a", 1, 35))),
        )
        .await;
        names(refusal(updated), "program 1 has 35 streams");
        assert_eq!(state.config.read().await.flows.len(), 1, "nothing saved");
        assert!(!state.config_path.exists(), "nothing written");

        // The node's config, renamed, with `change` made to it.
        let current = state.config.read().await.clone();
        let whole = |change: &dyn Fn(&mut AppConfig)| {
            let mut config = current.clone();
            config.device_name = Some("renamed".into());
            change(&mut config);
            serde_json::to_value(config).expect("serialise")
        };
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(whole(&|_| {}))).await;
        assert!(replaced.is_ok(), "a held flow left as it was is taken: {}", refusal(replaced));
        let refused = replace_config(
            RequireAdmin,
            State(state.clone()),
            Json(whole(&|c| c.flows[0].assembly = Some(assembly("a", 1, 36)))),
        )
        .await;
        names(refusal(refused), "program 1 has 36 streams");
        let refused = replace_config(
            RequireAdmin,
            State(state.clone()),
            Json(whole(&|c| c.flows.push(flow("new", false, "b", assembly("b", 43, 1))))),
        )
        .await;
        names(refusal(refused), "43 programs");
        let config = state.config.read().await.clone();
        assert_eq!(config.flows.len(), 1);
        assert_eq!(config.flows[0].assembly, Some(assembly("a", 1, 34)), "the held flow as it was");

        // An edit of the held flow that leaves its assembly as it is — a
        // rename here — is taken, as the whole config takes it. It was
        // refused, so the flow could be neither renamed nor disabled through
        // its own route without its assembly being fixed first.
        let mut renamed = flow("held", false, "a", assembly("a", 1, 34));
        renamed.name = "Held, renamed".into();
        let updated =
            update_flow(RequireAdmin, State(state.clone()), Path("held".to_string()), Json(renamed)).await;
        assert!(updated.is_ok(), "an edit leaving the held assembly alone: {}", refusal(updated));
        let config = state.config.read().await.clone();
        assert_eq!(config.flows[0].name, "Held, renamed");
        assert_eq!(config.flows[0].assembly, Some(assembly("a", 1, 34)));

        // A running flow's plan swap.
        let created =
            create_flow(RequireAdmin, State(state.clone()), Json(flow("ok", true, "b", assembly("b", 1, 2)))).await;
        assert!(created.is_ok(), "an assembly within the limits is taken");
        assert!(state.flow_manager.get_runtime("ok").is_some(), "and starts");
        // A failed assertion must not leave the flow running: its input
        // thread would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let state = state.clone();
            async move {
                let swapped = update_flow_assembly(
                    RequireAdmin,
                    State(state.clone()),
                    Path("ok".to_string()),
                    Json(assembly("b", 1, 34)),
                )
                .await;
                names(refusal(swapped), "program 1 has 34 streams");
                let runtime = state.flow_manager.get_runtime("ok").expect("still running");
                assert!(runtime.begin_assembly_swap().await.runs(&assembly("b", 1, 2)).await);
                let config = state.config.read().await;
                let ok = config.flows.iter().find(|f| f.id == "ok").expect("saved");
                assert_eq!(ok.assembly, Some(assembly("b", 1, 2)), "nothing saved");
            }
        });
        let outcome = checks.await;
        let _ = state.flow_manager.destroy_flow("ok").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// One program whose slots read `sources` (JSON), out PIDs 0x200 up, the
    /// PCR source on PID 0x100 of `a`.
    fn unplayable(sources: serde_json::Value) -> FlowAssembly {
        let streams: Vec<_> = sources
            .as_array()
            .expect("slots")
            .iter()
            .enumerate()
            .map(|(i, source)| serde_json::json!({ "source": source, "out_pid": 0x200 + i, "stream_type": 27 }))
            .collect();
        serde_json::from_value(serde_json::json!({
            "kind": "spts",
            "pcr_source": { "input_id": "a", "pid": 0x100 },
            "programs": [{ "program_number": 1, "pmt_pid": 0x1000, "streams": streams }]
        }))
        .expect("assembly fixture")
    }

    /// The REST routes that write an assembly refuse a Hitless slot with an
    /// essence leg, a Switch slot with two legs on one input and a PCR source
    /// only a Hitless slot's leg reads, with 400 naming the engine's code,
    /// nothing saved, started or swapped; they saved them, and the engine
    /// refused the flow at its start (or, the second, started it, and up to
    /// v0.119.0 played both legs at once). A held flow left as it was is
    /// taken, as the load takes it, and so is a swap of a running flow's plan
    /// that leaves its Switch slot of two legs on one input as it is.
    #[tokio::test]
    async fn the_routes_refuse_an_assembly_the_engine_cannot_play() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let pid = |input: &str, pid: u16| serde_json::json!({ "type": "pid", "input_id": input, "source_pid": pid });
        let shared = unplayable(serde_json::json!([{
            "type": "switch", "initial_input_id": "a", "legs": [pid("a", 0x100), pid("a", 0x101)]
        }]));
        let essence_leg = unplayable(serde_json::json!([{
            "type": "hitless", "primary": pid("a", 0x100),
            "backup": { "type": "essence", "input_id": "b", "kind": "video" }
        }]));
        let pcr_on_a_leg = unplayable(serde_json::json!([
            { "type": "hitless", "primary": pid("a", 0x100), "backup": pid("b", 0x100) },
            pid("b", 0x101)
        ]));
        {
            let mut config = state.config.write().await;
            config.inputs = serde_json::from_value(serde_json::json!([
                { "id": "a", "name": "a", "type": "udp", "bind_addr": "127.0.0.1:29926" },
                { "id": "b", "name": "b", "type": "udp", "bind_addr": "127.0.0.1:29927" },
                { "id": "c", "name": "c", "type": "udp", "bind_addr": "127.0.0.1:29928" }
            ]))
            .expect("inputs fixture");
            // Held from before the refusal, as a `config.json` loaded at boot.
            config.flows = vec![flow("held", false, "a", shared.clone())];
        }
        let names = |message: String, code: &str| {
            assert!(message.ends_with(&format!("({code})")), "{message}");
        };

        let created =
            create_flow(RequireAdmin, State(state.clone()), Json(flow("new", false, "a", essence_leg.clone()))).await;
        names(refusal(created), "pid_bus_hitless_leg_not_pid");
        let updated = update_flow(
            RequireAdmin,
            State(state.clone()),
            Path("held".to_string()),
            Json(flow("held", false, "a", pcr_on_a_leg.clone())),
        )
        .await;
        names(refusal(updated), "pid_bus_pcr_source_unresolved");
        let current = state.config.read().await.clone();
        let whole = |change: &dyn Fn(&mut AppConfig)| {
            let mut config = current.clone();
            config.device_name = Some("renamed".into());
            change(&mut config);
            serde_json::to_value(config).expect("serialise")
        };
        let refused = replace_config(
            RequireAdmin,
            State(state.clone()),
            Json(whole(&|c| c.flows.push(flow("new", false, "b", pcr_on_a_leg.clone())))),
        )
        .await;
        names(refusal(refused), "pid_bus_pcr_source_unresolved");
        assert!(!state.config_path.exists(), "nothing written");

        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(whole(&|_| {}))).await;
        assert!(replaced.is_ok(), "a held flow left as it was is taken: {}", refusal(replaced));
        let mut renamed = flow("held", false, "a", shared.clone());
        renamed.name = "Held, renamed".into();
        let updated =
            update_flow(RequireAdmin, State(state.clone()), Path("held".to_string()), Json(renamed)).await;
        assert!(updated.is_ok(), "an edit leaving the held assembly alone: {}", refusal(updated));
        let config = state.config.read().await.clone();
        assert_eq!(config.flows.len(), 1);
        assert_eq!((config.flows[0].name.as_str(), config.flows[0].assembly.as_ref()), ("Held, renamed", Some(&shared)));

        // A running flow's plan swap.
        let mut playable = unplayable(serde_json::json!([pid("b", 0x100)]));
        playable.pcr_source = Some(crate::config::models::PcrSource { input_id: "b".into(), pid: 0x100 });
        let created =
            create_flow(RequireAdmin, State(state.clone()), Json(flow("ok", true, "b", playable.clone()))).await;
        assert!(created.is_ok(), "a playable assembly is taken");
        assert!(state.flow_manager.get_runtime("ok").is_some(), "and starts");
        // A flow `config.json` holds with a Switch slot of two legs on one
        // input, which the engine starts.
        let on_c = |legs: serde_json::Value, beside: Option<serde_json::Value>| {
            let slot = serde_json::json!({ "type": "switch", "initial_input_id": "c", "legs": legs });
            let mut assembly = unplayable(serde_json::Value::Array([Some(slot), beside].into_iter().flatten().collect()));
            assembly.pcr_source = Some(crate::config::models::PcrSource { input_id: "c".into(), pid: 0x100 });
            assembly
        };
        let held_on_c = on_c(serde_json::json!([pid("c", 0x100), pid("c", 0x101)]), None);
        {
            let mut config = state.config.write().await;
            config.flows.push(flow("held_c", true, "c", held_on_c.clone()));
            let resolved = config.resolve_flow(config.flows.last().expect("pushed")).expect("resolve");
            state.flow_manager.create_flow(resolved).await.expect("the engine starts it");
        }
        let checks = tokio::spawn({
            let state = state.clone();
            async move {
                let mut shared_b = shared.clone();
                shared_b.programs[0].streams[0].source = serde_json::from_value(serde_json::json!({
                    "type": "switch", "initial_input_id": "b", "legs": [pid("b", 0x100), pid("b", 0x101)]
                }))
                .expect("slot fixture");
                shared_b.pcr_source = playable.pcr_source.clone();
                let swapped =
                    update_flow_assembly(RequireAdmin, State(state.clone()), Path("ok".to_string()), Json(shared_b))
                        .await;
                names(refusal(swapped), "pid_bus_switch_legs_share_input");
                let runtime = state.flow_manager.get_runtime("ok").expect("still running");
                assert!(runtime.begin_assembly_swap().await.runs(&playable).await);
                let config = state.config.read().await;
                let ok = config.flows.iter().find(|f| f.id == "ok").expect("saved");
                assert_eq!(ok.assembly, Some(playable), "nothing saved");
                drop(config);

                // A swap of it that leaves that slot as it is is taken, and
                // one that changes it is refused for it.
                let beside = on_c(serde_json::json!([pid("c", 0x100), pid("c", 0x101)]), Some(pid("c", 0x102)));
                let swapped = update_flow_assembly(
                    RequireAdmin,
                    State(state.clone()),
                    Path("held_c".to_string()),
                    Json(beside.clone()),
                )
                .await;
                assert!(swapped.is_ok(), "the held slot left as it is: {}", refusal(swapped));
                let reordered = on_c(serde_json::json!([pid("c", 0x101), pid("c", 0x100)]), Some(pid("c", 0x102)));
                let swapped =
                    update_flow_assembly(RequireAdmin, State(state.clone()), Path("held_c".to_string()), Json(reordered))
                        .await;
                names(refusal(swapped), "pid_bus_switch_legs_share_input");
                let config = state.config.read().await;
                let held_c = config.flows.iter().find(|f| f.id == "held_c").expect("saved");
                assert_eq!(held_c.assembly, Some(beside), "the swap taken saved, the one refused not");
            }
        });
        let outcome = checks.await;
        let _ = state.flow_manager.destroy_flow("held_c").await;
        let _ = state.flow_manager.destroy_flow("ok").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }
}

#[cfg(test)]
mod output_delay_range_tests {
    //! edge#235 on the REST routes that write an output: a `delay` outside
    //! its documented range is refused where the write brings or changes it.
    use super::*;

    use super::whole_config_tests::state;
    use crate::api::outputs::{create_output, update_output};
    use crate::config::models::OutputConfig;

    fn output(id: &str, name: &str, delay: serde_json::Value) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": name, "type": "udp", "dest_addr": "127.0.0.1:29941", "delay": delay
        }))
        .expect("output fixture")
    }

    fn refusal<T>(result: Result<T, ApiError>) -> String {
        match result {
            Err(ApiError::BadRequest(e)) => e,
            Err(ApiError::NotFound(e) | ApiError::Conflict(e) | ApiError::Internal(e)) => {
                panic!("not a 400: {e}")
            }
            Ok(_) => panic!("taken"),
        }
    }

    #[tokio::test]
    async fn the_routes_refuse_a_new_or_changed_delay_out_of_range() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let sixty_s = serde_json::json!({ "mode": "fixed", "ms": 60_000 });
        // Held from before the check, as a `config.json` loaded at boot.
        state.config.write().await.outputs = vec![output("held", "held", sixty_s.clone())];

        let created = create_output(State(state.clone()), RequireAdmin, Json(output("new", "new", sixty_s.clone()))).await;
        assert!(refusal(created).contains("0-10000 ms"));
        let changed = update_output(
            State(state.clone()),
            RequireAdmin,
            Path("held".to_string()),
            Json(output("held", "held", serde_json::json!({ "mode": "target_ms", "ms": 0 }))),
        )
        .await;
        assert!(refusal(changed).contains("1-10000 ms"));
        let renamed = update_output(
            State(state.clone()),
            RequireAdmin,
            Path("held".to_string()),
            Json(output("held", "renamed", sixty_s.clone())),
        )
        .await;
        assert!(renamed.is_ok(), "an edit that leaves the delay alone: {}", refusal(renamed));

        let current = state.config.read().await.clone();
        let whole = |change: &dyn Fn(&mut AppConfig)| {
            let mut config = current.clone();
            config.device_name = Some("renamed".into());
            change(&mut config);
            serde_json::to_value(config).expect("serialise")
        };
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(whole(&|_| {}))).await;
        assert!(replaced.is_ok(), "a held delay left as it was: {}", refusal(replaced));
        let refused = replace_config(
            RequireAdmin,
            State(state.clone()),
            Json(whole(&|c| c.outputs.push(output("new", "new", serde_json::json!({ "mode": "fixed", "ms": 10_001 }))))),
        )
        .await;
        assert!(refusal(refused).contains("Output 'new'"));
        let outputs = state.config.read().await.outputs.clone();
        assert_eq!(outputs, vec![output("held", "renamed", sixty_s)], "nothing else saved");
    }
}

#[cfg(test)]
mod bond_rist_leg_tests {
    //! A bonded input or output whose `encryption_key` is set and that has a
    //! RIST leg, on the REST routes that write one.
    use super::*;

    use super::whole_config_tests::state;
    use crate::api::inputs::{create_input, update_input};
    use crate::api::outputs::{create_output, update_output};
    use crate::config::validation::tests::{bonded_input, bonded_output};

    fn refused<T>(result: Result<T, ApiError>, what: &str) {
        match result {
            Err(ApiError::BadRequest(e)) => {
                assert!(e.contains("bond_rist_leg_unencrypted"), "{e}");
                assert!(e.contains(what), "{e}");
            }
            Err(ApiError::NotFound(e) | ApiError::Conflict(e) | ApiError::Internal(e)) => {
                panic!("not a 400: {e}")
            }
            Ok(_) => panic!("taken"),
        }
    }

    /// `POST` / `PUT /api/v1/inputs` and `/api/v1/outputs` refuse such a
    /// bond with 400 naming the leg and `bond_rist_leg_unencrypted`, and
    /// `PUT /api/v1/config` refuses one it adds or whose key or legs it
    /// changes, nothing saved. A whole config that keeps one the node
    /// already holds as it was is taken, as the load takes it: the bond is
    /// refused at its start.
    #[tokio::test]
    async fn the_routes_refuse_a_keyed_bond_with_a_rist_leg() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        {
            // Held from before the rule, as a `config.json` loaded at boot.
            let mut config = state.config.write().await;
            config.inputs = vec![bonded_input("in", true, true)];
            config.outputs = vec![bonded_output("out", true, true)];
        }
        let held = state.config.read().await.clone();
        let saved = async || serde_json::to_value(&*state.config.read().await).expect("serialise");

        refused(
            create_input(State(state.clone()), RequireAdmin, Json(bonded_input("new-in", true, true))).await,
            "bonded input 'new-in' RIST path 'rist'",
        );
        refused(
            update_input(State(state.clone()), RequireAdmin, Path("in".into()), Json(bonded_input("in", true, true)))
                .await,
            "bonded input 'in' RIST path 'rist'",
        );
        refused(
            create_output(State(state.clone()), RequireAdmin, Json(bonded_output("new-out", true, true))).await,
            "bonded output 'new-out' RIST path 'rist'",
        );
        refused(
            update_output(
                State(state.clone()),
                RequireAdmin,
                Path("out".into()),
                Json(bonded_output("out", true, true)),
            )
            .await,
            "bonded output 'out' RIST path 'rist'",
        );
        assert_eq!(saved().await, serde_json::to_value(&held).expect("serialise"), "nothing saved");
        assert!(!state.config_path.exists(), "nothing written");

        // The node's config, renamed, with `change` made to it.
        let whole = |change: &dyn Fn(&mut AppConfig)| {
            let mut config = held.clone();
            config.device_name = Some("renamed".into());
            change(&mut config);
            serde_json::to_value(config).expect("serialise")
        };
        refused(
            replace_config(
                RequireAdmin,
                State(state.clone()),
                Json(whole(&|c| c.outputs.push(bonded_output("new-out", true, true)))),
            )
            .await,
            "bonded output 'new-out' RIST path 'rist'",
        );
        let mut unkeyed = held.clone();
        unkeyed.inputs = vec![bonded_input("in", false, true)];
        unkeyed.outputs = vec![bonded_output("out", false, true)];
        *state.config.write().await = unkeyed.clone();
        refused(
            replace_config(RequireAdmin, State(state.clone()), Json(whole(&|_| {}))).await,
            "bonded input 'in' RIST path 'rist'",
        );
        assert_eq!(saved().await, serde_json::to_value(&unkeyed).expect("serialise"), "nothing saved");

        *state.config.write().await = held.clone();
        let replaced = replace_config(RequireAdmin, State(state.clone()), Json(whole(&|_| {}))).await;
        assert!(replaced.is_ok(), "a held bond left as it was is taken");
        let config = state.config.read().await.clone();
        assert_eq!(config.device_name.as_deref(), Some("renamed"));
        assert_eq!(
            serde_json::to_value((config.inputs, config.outputs)).expect("serialise"),
            serde_json::to_value((held.inputs, held.outputs)).expect("serialise"),
            "the held bonds as they were"
        );
    }
}

#[cfg(test)]
mod take_refusal_tests {
    //! `POST /api/v1/flows/{id}/activate-input` on an assembled flow whose
    //! assembler refuses the Take.
    use super::*;

    use super::whole_config_tests::state;

    /// Seed `catalogue` as if the input's PMT listed PID 256 as H.264 and PID
    /// 257 as `second`.
    fn seed(catalogue: &crate::engine::ts_psi_catalog::PsiCatalogStore, second: u8) {
        use crate::engine::ts_psi_catalog::*;
        let stream = |pid: u16, stream_type: u8| CatalogStream {
            pid,
            stream_type,
            codec: "test".to_string(),
            kind: CatalogStreamKind::Video,
            descriptors_hex: String::new(),
        };
        let program = CatalogProgram {
            program_number: 1,
            pmt_pid: 4096,
            pcr_pid: Some(256),
            streams: vec![stream(256, 27), stream(257, second)],
        };
        PsiCatalogStore::seed_for_test(catalogue, PsiCatalog { programs: vec![program], last_updated_us: 1 });
    }

    /// A refused Take is a `409` whose text names its code, the REST error
    /// body having no field for it, and the active flags are neither changed
    /// nor saved: they were set and saved before the flow was asked, so a
    /// refusal left `config.json` naming an input that was not on air.
    #[tokio::test]
    async fn a_refused_take_is_a_conflict_and_saves_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state, _events) = state(dir.path());
        let legs = |pid: u16| {
            serde_json::json!({
                "type": "switch", "initial_input_id": "a",
                "legs": [
                    { "type": "pid", "input_id": "a", "source_pid": pid },
                    { "type": "pid", "input_id": "b", "source_pid": pid }
                ]
            })
        };
        let resolved = {
            let mut config = state.config.write().await;
            config.inputs = serde_json::from_value(serde_json::json!([
                { "id": "a", "name": "a", "active": true, "type": "udp", "bind_addr": "127.0.0.1:29962" },
                { "id": "b", "name": "b", "active": false, "type": "udp", "bind_addr": "127.0.0.1:29963" }
            ]))
            .expect("inputs fixture");
            config.flows = vec![
                serde_json::from_value(serde_json::json!({
                    "id": "f1", "name": "f1", "input_ids": ["a", "b"], "output_ids": [],
                    "assembly": {
                        "kind": "spts",
                        "pcr_source": { "input_id": "a", "pid": 256 },
                        "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                            { "source": legs(256), "out_pid": 512, "stream_type": 27 },
                            { "source": legs(257), "out_pid": 513, "stream_type": 27 }
                        ] }]
                    }
                }))
                .expect("flow fixture"),
            ];
            config.resolve_flow(&config.flows[0]).expect("resolve")
        };
        let runtime = state.flow_manager.create_flow(resolved).await.expect("create_flow");
        let checks = tokio::spawn({
            let state = state.clone();
            async move {
                for _ in 0..300 {
                    if runtime.stats.on_air.contains("a") {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let b = runtime.stats.per_input_counters.get("b").expect("b's counters").psi_catalog.clone();
                seed(&b, 0x24);
                let take = || {
                    let request = ActivateInputRequest { input_id: "b".into(), splice_mode_override: None };
                    activate_input(RequireAdmin, State(state.clone()), Path("f1".to_string()), Json(request))
                };
                let active = async || -> Vec<bool> {
                    state.config.read().await.inputs.iter().map(|i| i.active).collect()
                };
                match take().await {
                    Err(ApiError::Conflict(message)) => {
                        assert!(message.contains("refused, nothing switched"), "{message}");
                        let code = crate::engine::ts_assembler::TakeRefused::STREAM_TYPE_MISMATCH;
                        assert!(message.contains(&format!("({code})")), "the code, for want of a field: {message}");
                    }
                    other => {
                        use axum::response::IntoResponse;
                        let answered = other.map(|_| ()).map_err(|e| e.into_response().status());
                        panic!("a refused Take answered {answered:?}")
                    }
                }
                assert_eq!(active().await, [true, false], "the flags as they were");
                assert!(!state.config_path.exists(), "nothing saved");
                assert_eq!(runtime.active_input_tx.borrow().as_str(), "a");

                seed(&b, 27);
                assert!(take().await.is_ok(), "the same Take, matched");
                assert_eq!(active().await, [false, true]);
                assert!(state.config_path.exists());
            }
        });
        let outcome = checks.await;
        let _ = state.flow_manager.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }
}
