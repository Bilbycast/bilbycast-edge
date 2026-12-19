// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::HashSet;
use std::net::SocketAddr;

use anyhow::{bail, Result};

use super::models::*;

/// Validates the entire application configuration.
///
/// Performs the following checks:
/// 1. **Top-level inputs**: duplicate ID detection, per-input validation via
///    [`validate_input_definition`].
/// 2. **Top-level outputs**: duplicate ID detection, per-output validation via
///    [`validate_output`].
/// 3. **Flows**: duplicate flow ID detection, per-flow metadata validation via
///    [`validate_flow`], `input_id` / `output_ids` reference resolution against
///    the top-level definitions, and assignment uniqueness (no input or output
///    used by more than one flow).
/// 4. **Upstream-aware output re-validation**: outputs whose flow has an
///    uncompressed audio input are re-validated with the real upstream audio
///    shape so transcode channel-map presets resolve correctly.
/// 5. **Flow groups**: cross-references between flows and groups.
///
/// # Errors
///
/// Returns an error describing the first validation failure encountered.
pub fn validate_config(config: &AppConfig) -> Result<()> {
    // Schema version gate. The current schema is v2, where inputs and outputs
    // live in top-level `inputs` / `outputs` arrays and flows reference them
    // by ID. Older v1 configs nested `input` and `outputs` inside each flow;
    // serde silently ignores those unknown fields, which would produce a
    // running flow with zero inputs/outputs and no error. Fail closed instead
    // and tell the operator how to migrate.
    if config.version != 2 {
        bail!(
            "Unsupported config schema version {} — this build requires version 2. \
             If this is a legacy v1 config (with nested `input`/`outputs` inside flows), \
             run `python3 testbed/quality/migrate_v1_to_v2.py` to migrate it in place.",
            config.version
        );
    }

    // Validate optional dual-stack listener list for the API server.
    if let Some(ref addrs) = config.server.listen_addrs {
        parse_listen_addrs(addrs, "server.listen_addrs")?;
    }

    // Browser origins allowed to drive NMOS connection management.
    if let Some(ref origins) = config.server.nmos_browser_control {
        validate_browser_origins(origins, "server.nmos_browser_control")?;
    }

    // Node-wide tuning defaults.
    if let Some(ref tuning) = config.tuning {
        validate_node_tuning(tuning)?;
    }

    // Validate monitor config if present
    if let Some(ref monitor) = config.monitor {
        let monitor_addr = format!("{}:{}", monitor.listen_addr, monitor.listen_port);
        validate_socket_addr(&monitor_addr, "monitor listen address")?;
        if let Some(ref addrs) = monitor.listen_addrs {
            parse_listen_addrs(addrs, "monitor.listen_addrs")?;
        }
        if monitor.listen_addr == config.server.listen_addr
            && monitor.listen_port == config.server.listen_port
        {
            bail!("Monitor listen address must differ from the API server address");
        }
    }

    // Validate logging shipper if present
    if let Some(ref logging) = config.logging {
        validate_logging_config(logging)?;
    }

    // Validate cellular-uplink telemetry sources (read-only RutOS routers).
    validate_cellular_uplinks(&config.cellular_uplinks)?;

    // Validate Starlink dish telemetry sources (read-only, no credential).
    validate_starlink_uplinks(&config.starlink_uplinks)?;

    // Validate shared-leg capacity-broker uplink declarations.
    validate_bond_uplinks(&config.bond_uplinks)?;

    // Validate TLS config if present
    if let Some(ref tls) = config.server.tls {
        if tls.cert_path.is_empty() {
            bail!("TLS cert_path cannot be empty");
        }
        if tls.key_path.is_empty() {
            bail!("TLS key_path cannot be empty");
        }
    }

    // Validate auth config if present
    if let Some(ref auth) = config.server.auth {
        if auth.enabled {
            if auth.jwt_secret.len() < 32 {
                bail!("Auth jwt_secret must be at least 32 characters for security");
            }
            if auth.clients.is_empty() {
                bail!("Auth is enabled but no clients are configured");
            }
            for client in &auth.clients {
                if client.client_id.is_empty() {
                    bail!("Auth client_id cannot be empty");
                }
                if client.client_secret.is_empty() {
                    bail!("Auth client_secret cannot be empty");
                }
                if client.role != "admin" && client.role != "monitor" {
                    bail!(
                        "Auth client '{}': role must be 'admin' or 'monitor', got '{}'",
                        client.client_id, client.role
                    );
                }
            }
        }
        match (auth.enabled, auth.nmos_require_auth) {
            (true, Some(false)) => {
                tracing::warn!(
                    "SECURITY: auth is enabled but nmos_require_auth was explicitly set to \
                     false — NMOS IS-04/IS-05/IS-08 will be reachable unauthenticated. \
                     Remove this field or set it to true to protect NMOS endpoints."
                );
            }
            (true, None) => {
                tracing::info!(
                    "NMOS IS-04/IS-05/IS-08 endpoints will require JWT Bearer auth by default \
                     (auth.enabled is true and nmos_require_auth is unset). Set \
                     nmos_require_auth: false to opt out."
                );
            }
            (false, Some(true)) => {
                tracing::warn!(
                    "nmos_require_auth is true but auth is disabled — NMOS endpoints will remain public"
                );
            }
            _ => {}
        }
    }

    // Validate device name if present
    if let Some(ref name) = config.device_name
        && name.len() > 256 {
            bail!("Device name must be at most 256 characters");
        }

    // Validate NMOS registration-client config if present
    if let Some(ref nr) = config.nmos_registration {
        validate_nmos_registration(nr)?;
    }

    // Validate upgrade config if present
    if let Some(ref up) = config.upgrades {
        validate_upgrade_config(up)?;
    }

    // Validate manager config if present
    if let Some(ref mgr) = config.manager
        && mgr.enabled {
            if mgr.urls.is_empty() {
                bail!(
                    "Manager urls[] cannot be empty when manager is enabled. \
                     Single-URL deployments should still use a one-element array."
                );
            }
            if mgr.urls.len() > 16 {
                bail!(
                    "Manager urls[] must contain at most 16 entries ({} given). \
                     Large fleets should front their cluster with a load balancer \
                     rather than enumerate every instance here.",
                    mgr.urls.len()
                );
            }
            let mut seen: HashSet<&str> = HashSet::new();
            for (i, url) in mgr.urls.iter().enumerate() {
                if url.is_empty() {
                    bail!("Manager urls[{i}] is empty");
                }
                if !url.starts_with("wss://") {
                    bail!(
                        "Manager urls[{i}] = {url:?} must start with wss:// (TLS required)"
                    );
                }
                if url.len() > 2048 {
                    bail!("Manager urls[{i}] must be at most 2048 characters");
                }
                if !seen.insert(url.as_str()) {
                    bail!("Manager urls[{i}] = {url:?} is a duplicate");
                }
            }
            if let Some(ref token) = mgr.registration_token
                && token.len() > 4096 {
                    bail!("Manager registration token must be at most 4096 characters");
                }
        }

    // ── Top-level input definitions ──────────────────────────────────
    let mut input_ids: HashSet<String> = HashSet::new();
    for def in &config.inputs {
        if !input_ids.insert(def.id.clone()) {
            bail!("Duplicate top-level input ID: {}", def.id);
        }
        validate_input_definition(def)?;
    }

    // ── Top-level output definitions ──────────────────────────────────
    let mut output_ids_set: HashSet<String> = HashSet::new();
    for output in &config.outputs {
        let oid = output.id().to_string();
        if !output_ids_set.insert(oid.clone()) {
            bail!("Duplicate top-level output ID: {}", oid);
        }
        // Determine upstream audio shape from the flow that owns this output
        // (if any). At this stage we validate outputs standalone — transcode
        // channel-map presets will be resolved against the output's own declared
        // shape when no upstream is known.
        validate_output(output)?;
    }

    // ── Flow definitions ──────────────────────────────────────────────
    let mut flow_ids: HashSet<String> = HashSet::new();
    let mut assigned_inputs: HashSet<String> = HashSet::new();
    let mut assigned_outputs: HashSet<String> = HashSet::new();
    for flow in &config.flows {
        if !flow_ids.insert(flow.id.clone()) {
            bail!("Duplicate flow ID: {}", flow.id);
        }
        validate_flow(flow)?;

        // Validate input_ids references. A flow may have multiple inputs;
        // cross-flow input assignment uniqueness is still enforced (an input
        // can only belong to one running flow at a time). Disabled flows
        // don't actually spawn input tasks, so their `input_ids` are
        // skipped here — operators stage alternative wiring on disabled
        // flows and toggle `enabled` to switch between them without
        // rewriting `input_ids`.
        let mut flow_input_ids = HashSet::new();
        let mut active_input_count = 0usize;
        for iid in &flow.input_ids {
            if !flow_input_ids.insert(iid.clone()) {
                bail!("Flow '{}': duplicate input_id reference '{}'", flow.id, iid);
            }
            if !input_ids.contains(iid) {
                bail!(
                    "Flow '{}': input_id '{}' does not reference a defined top-level input",
                    flow.id, iid
                );
            }
            if flow.enabled && !assigned_inputs.insert(iid.clone()) {
                bail!(
                    "Flow '{}': input '{}' is already assigned to another flow",
                    flow.id, iid
                );
            }
            // Count active inputs. At most one input per flow may be active.
            if let Some(def) = config.inputs.iter().find(|d| d.id == *iid)
                && def.active {
                    active_input_count += 1;
                }
        }
        // For passthrough flows only one input's bytes reach
        // `broadcast_tx` at any moment, but with the PES Switch / Node
        // Bus Matrix model the operator picks the live leg at runtime
        // via `bus_route` / `switch_active_input`; the per-input
        // `active` flag is now just an initial-state hint. The engine
        // already picks the first `active: true` input as the initial
        // active leg and runs the rest as warm-passive (no bytes on
        // `broadcast_tx` until the operator routes to them), so
        // multiple `active: true` flags are harmless. Log a warning
        // (so misconfig is visible) but don't reject the config.
        //
        // PID-bus assembly flows (`kind = spts` / `mpts`) deliberately
        // run every input concurrently — the `active` flag is unused
        // on that path — so the warning is suppressed there.
        let assembly_mode = flow
            .assembly
            .as_ref()
            .is_some_and(|a| !matches!(a.kind, crate::config::models::AssemblyKind::Passthrough));
        if !assembly_mode && active_input_count > 1 {
            tracing::warn!(
                flow_id = %flow.id,
                active_input_count,
                "Flow has {} inputs marked active in a passthrough flow; the engine will pick the first as the initial active leg — the rest stay warm-passive until routed via bus_route / switch_active_input",
                active_input_count
            );
        }

        // Validate output_ids references
        let mut flow_output_ids = HashSet::new();
        for oid in &flow.output_ids {
            if !flow_output_ids.insert(oid.clone()) {
                bail!("Flow '{}': duplicate output_id reference '{}'", flow.id, oid);
            }
            if !output_ids_set.contains(oid) {
                bail!(
                    "Flow '{}': output_id '{}' does not reference a defined top-level output",
                    flow.id, oid
                );
            }
            if flow.enabled && !assigned_outputs.insert(oid.clone()) {
                bail!(
                    "Flow '{}': output '{}' is already assigned to another flow",
                    flow.id, oid
                );
            }
        }

        // Broadcast-channel shape compatibility.
        //
        // Every input on the flow must publish the same shape onto the main
        // broadcast channel, otherwise outputs would see random format switches
        // when the active input changes. Two shapes are possible:
        //
        //   * "ts"      — MPEG-TS bytes (native TS transports, and PCM inputs
        //                 with `audio_encode` set, which mux into audio-only TS)
        //   * "pcm_rtp" — raw RTP (ST 2110-30/-31, rtp_audio, ST 2110-40)
        //
        // ST 2110-40 (ANC) is non-media and passes through regardless — it has
        // no broadcast shape of its own. We skip it in the compatibility check.
        let flow_inputs: Vec<&InputConfig> = flow
            .input_ids
            .iter()
            .filter_map(|iid| config.inputs.iter().find(|d| d.id == *iid).map(|d| &d.config))
            .filter(|c| !matches!(c, InputConfig::St2110_40(_)))
            .collect();
        if flow_inputs.len() >= 2 {
            let first_shape = flow_inputs[0].produces_ts();
            for (idx, inp) in flow_inputs.iter().enumerate().skip(1) {
                if inp.produces_ts() != first_shape {
                    bail!(
                        "Flow '{}': input #0 produces {} but input #{} produces {} — \
                         all inputs on a flow must share the same broadcast-channel shape. \
                         Add `audio_encode` to the PCM input(s) to convert them to TS, or \
                         remove `audio_encode` so the flow stays on PCM-RTP.",
                        flow.id,
                        if first_shape { "MPEG-TS" } else { "PCM-RTP" },
                        idx,
                        if inp.produces_ts() { "MPEG-TS" } else { "PCM-RTP" },
                    );
                }
            }
        }

        // If the flow broadcasts TS (either natively or because a PCM input
        // has `audio_encode` set), outputs that have no TS-decode bridge
        // cannot attach. ST 2110-30 / -31 and `rtp_audio` ARE compatible
        // — `engine::st2110_io::run_st2110_audio_output` runs a
        // `compressed_audio_input` bridge (TsDemuxer + AacDecoder +
        // TranscodeStage) when the active input carries TS audio, so the
        // wire still emits clean PCM-RTP / AES3 / 302M. Only ST 2110-40
        // (RFC 8331 ANC) lacks a TS bridge — ANC essence has no
        // equivalent in MPEG-TS today, so a TS upstream cannot feed it.
        let flow_produces_ts = flow_inputs.first().map(|c| c.produces_ts()).unwrap_or(false);
        if flow_produces_ts {
            for oid in &flow.output_ids {
                let Some(output) = config.outputs.iter().find(|o| o.id() == oid) else {
                    continue;
                };
                if output_lacks_ts_bridge(output) {
                    bail!(
                        "Flow '{}': output '{}' has no MPEG-TS → essence bridge \
                         (ST 2110-40 ANC carries RFC 8331 payload that has no \
                         TS counterpart), but this flow's inputs produce MPEG-TS \
                         (either natively or via `audio_encode` on a PCM input). \
                         Remove this output from the flow, or split it onto a \
                         separate flow whose input is native ANC.",
                        flow.id, oid
                    );
                }
            }
        }
    }

    // ── Top-level existence check for assembly references ────────────
    // With cross-flow ES routing (PES Switch Phase 2.1c Stage 3), an
    // assembled flow's slot may reference an input owned by a sibling
    // flow on the same node — so `validate_flow_assembly` no longer
    // requires the ref to be in this flow's own `input_ids`. We still
    // catch typos: every assembly ref must name an input that exists
    // somewhere in the top-level `inputs` array.
    let node_input_ids: HashSet<&str> =
        config.inputs.iter().map(|d| d.id.as_str()).collect();
    for flow in &config.flows {
        let Some(assembly) = flow.assembly.as_ref() else { continue };
        for iid in assembly.input_ids() {
            if !node_input_ids.contains(iid) {
                bail!(
                    "Flow '{}': assembly references input_id '{}' which is not defined in the top-level inputs array",
                    flow.id, iid
                );
            }
        }
    }

    // ── Upstream-aware output validation ──────────────────────────────
    // Now that we know which input feeds each output (via flows), re-validate
    // outputs that have transcode blocks with the real upstream audio shape
    // so channel-map presets resolve against the actual input channel count.
    // When a flow has multiple inputs, use the currently active one for
    // upstream shape determination.
    for flow in &config.flows {
        let active_input = flow
            .input_ids
            .iter()
            .filter_map(|iid| config.inputs.iter().find(|d| d.id == *iid))
            .find(|d| d.active);
        let upstream_audio = active_input.and_then(|d| upstream_audio_shape(&d.config));
        if upstream_audio.is_some() {
            for oid in &flow.output_ids {
                if let Some(output) = config.outputs.iter().find(|o| o.id() == oid) {
                    validate_output_with_input(output, upstream_audio)?;
                }
            }
        }
    }

    // Epoch-locked outputs need an epoch-locked flow master clock. Checked
    // here rather than in `validate_flow` / `validate_output` because it is
    // the only place both halves are visible at once — outputs are
    // top-level and validated independently of any flow.
    for flow in &config.flows {
        let outs: Vec<&OutputConfig> = flow
            .output_ids
            .iter()
            .filter_map(|oid| config.outputs.iter().find(|o| o.id() == oid))
            .collect();
        if !outs.iter().any(|o| output_has_epoch_lock(o)) {
            continue;
        }
        let ins: Vec<&InputDefinition> = flow
            .input_ids
            .iter()
            .filter_map(|iid| config.inputs.iter().find(|i| i.id == *iid))
            .collect();
        validate_flow_epoch_lock(flow, &ins, &outs)?;
    }

    // A seq-aware Hitless slot merges on each leg's upstream sequence
    // number; a leg that reaches the bus without one cannot be merged.
    for flow in &config.flows {
        if let Some(assembly) = &flow.assembly {
            validate_hitless_seq_aware_legs(assembly, &flow.id, config)?;
        }
    }

    // Validate ST 2110 flow groups (essence bundles).
    // Each group must have a unique ID and only reference defined flows; each
    // member flow's `flow_group_id` (if set) must point at this group.
    let mut seen_groups: HashSet<String> = HashSet::new();
    for group in &config.flow_groups {
        validate_flow_group(group, &flow_ids, &mut seen_groups)?;
    }
    // Cross-check: any flow with `flow_group_id` set must reference an existing
    // group, and the group must list it as a member (no orphan back-references).
    for flow in &config.flows {
        if let Some(ref gid) = flow.flow_group_id {
            let group = config.flow_groups.iter().find(|g| g.id == *gid).ok_or_else(|| {
                anyhow::anyhow!(
                    "Flow '{}' references flow_group_id '{}' which is not defined",
                    flow.id, gid
                )
            })?;
            if !group.flows.iter().any(|f| f == &flow.id) {
                bail!(
                    "Flow '{}' references flow_group_id '{}' but is not a member of that group",
                    flow.id, gid
                );
            }
        }
    }

    // Cross-component port conflict detection
    validate_port_conflicts(config)?;

    // Cross-component display-device uniqueness (KMS exclusivity).
    validate_display_uniqueness(config)?;

    // Cross-component SDI sub-device uniqueness (DeckLink open exclusivity).
    validate_sdi_uniqueness(config)?;

    Ok(())
}

/// Validates a single flow configuration (metadata only).
///
/// Performs the following checks in order:
/// 1. **Non-empty ID**: the flow `id` must not be an empty string (max 64 chars).
/// 2. **Non-empty name**: the flow `name` must not be an empty string (max 256 chars).
/// 3. **`input_id` / `output_ids` format**: validates string length constraints.
/// 4. **Metadata**: thumbnail_program_number, flow_group_id, clock_domain,
///    bandwidth_limit.
///
/// Input/output existence and assignment uniqueness are validated at the
/// config level in [`validate_config`].
///
/// # Errors
///
/// Returns an error describing the first validation failure encountered.
pub fn validate_flow(flow: &FlowConfig) -> Result<()> {
    if flow.id.is_empty() {
        bail!("Flow ID cannot be empty");
    }
    if flow.id.len() > 64 {
        bail!("Flow ID must be at most 64 characters");
    }
    if flow.name.is_empty() {
        bail!("Flow name cannot be empty");
    }
    if flow.name.len() > 256 {
        bail!("Flow name must be at most 256 characters");
    }

    // Validate thumbnail program selector
    validate_program_number(
        flow.thumbnail_program_number,
        &format!("Flow '{}' thumbnail", flow.id),
    )?;

    // Validate thumbnail capture cadence. The edge accepts any sane value in
    // 1..=60 s (the manager UI offers a curated subset); the freeze /
    // no-signal windows in `engine::thumbnail` scale with whatever lands here.
    if let Some(secs) = flow.thumbnail_interval_secs
        && !(1..=60).contains(&secs) {
            bail!(
                "Flow '{}' thumbnail_interval_secs must be between 1 and 60 (got {})",
                flow.id,
                secs
            );
        }

    // Validate optional PID-bus assembly plan (schema-only — runtime is
    // not yet implemented and `FlowRuntime::start` refuses to bring up
    // flows carrying one until Phase 4/5 lands).
    if let Some(ref assembly) = flow.assembly {
        validate_flow_assembly(assembly, &flow.input_ids, &format!("Flow '{}'", flow.id))?;
    }

    // Validate optional flow group membership and clock domain
    if let Some(ref gid) = flow.flow_group_id {
        if gid.is_empty() {
            bail!("Flow '{}': flow_group_id must not be an empty string", flow.id);
        }
        if gid.len() > 64 {
            bail!("Flow '{}': flow_group_id must be at most 64 characters", flow.id);
        }
    }
    validate_clock_domain(flow.clock_domain, &format!("Flow '{}'", flow.id))?;

    // Validate input_ids reference format (length only — existence checked in validate_config)
    for iid in &flow.input_ids {
        if iid.is_empty() {
            bail!("Flow '{}': input_ids must not contain empty strings", flow.id);
        }
        if iid.len() > 64 {
            bail!("Flow '{}': input_id '{}' must be at most 64 characters", flow.id, iid);
        }
    }

    // Validate output_ids reference format
    for oid in &flow.output_ids {
        if oid.is_empty() {
            bail!("Flow '{}': output_ids must not contain empty strings", flow.id);
        }
        if oid.len() > 64 {
            bail!("Flow '{}': output_id '{}' must be at most 64 characters", flow.id, oid);
        }
    }

    // Validate optional content-analysis configuration.
    if let Some(ref ca) = flow.content_analysis
        && let Some(hz) = ca.video_full_hz
            && !(hz.is_finite() && hz > 0.0 && hz <= 30.0) {
                bail!(
                    "Flow '{}': content_analysis.video_full_hz must be in (0.0, 30.0], got {}",
                    flow.id, hz
                );
            }

    // Validate optional recording attributes (replay server, Phase 1).
    if let Some(ref rec) = flow.recording {
        validate_recording_config(rec, &flow.id)?;
    }

    // Validate bandwidth limit if configured
    if let Some(ref bw) = flow.bandwidth_limit {
        if bw.max_bitrate_mbps <= 0.0 {
            bail!(
                "Flow '{}': bandwidth_limit max_bitrate_mbps must be positive, got {}",
                flow.id, bw.max_bitrate_mbps
            );
        }
        if bw.max_bitrate_mbps > 10_000.0 {
            bail!(
                "Flow '{}': bandwidth_limit max_bitrate_mbps must be at most 10000 (10 Gbps), got {}",
                flow.id, bw.max_bitrate_mbps
            );
        }
        if bw.grace_period_secs < 1 {
            bail!(
                "Flow '{}': bandwidth_limit grace_period_secs must be at least 1, got {}",
                flow.id, bw.grace_period_secs
            );
        }
        if bw.grace_period_secs > 60 {
            bail!(
                "Flow '{}': bandwidth_limit grace_period_secs must be at most 60, got {}",
                flow.id, bw.grace_period_secs
            );
        }
    }

    // Per-flow master-clock config sanity (timeout range; the kind enum
    // self-validates via serde). `pll_lock_timeout_s == 0` opts out of
    // the PLL→Wallclock fallback (strict-PLL mode) — allowed. Otherwise
    // accept 5..=300 s: shorter than 5 s gives legitimate sources no
    // chance to converge; longer than 300 s defeats the point of a
    // fallback timeout.
    if let Some(ref mc) = flow.master_clock
        && let Some(t) = mc.pll_lock_timeout_s
            && t != 0 && !(5..=300).contains(&t) {
                bail!(
                    "Flow '{}': master_clock.pll_lock_timeout_s = {} out of range \
                     (allowed: 0 to opt out, or 5..=300)",
                    flow.id, t
                );
            }

    // Note: input/output validation is done at the top level in validate_config()
    // since inputs and outputs are now independent top-level definitions referenced
    // by flows via input_id / output_ids.

    Ok(())
}

/// Returns true when this output has no MPEG-TS → wire-essence bridge in the
/// engine and therefore cannot attach to a TS-shape flow. Currently only
/// ST 2110-40 (RFC 8331 ancillary data) — ANC essence has no TS counterpart
/// today, so a TS input cannot feed it. ST 2110-30/-31 and `rtp_audio` HAVE
/// a TS bridge (`compressed_audio_input` path in
/// `engine::st2110_io::run_st2110_audio_output` runs TS demux + AAC/MP2/AC-3
/// decode + planar transcode + PCM repacketize) so they are allowed on
/// TS-shape flows.
fn output_lacks_ts_bridge(output: &OutputConfig) -> bool {
    matches!(output, OutputConfig::St2110_40(_))
}

/// If `input` is itself an uncompressed audio source, return its
/// `(sample_rate, bit_depth, channels)` shape so per-output transcode
/// validation can check matrices against the real upstream channel count
/// instead of the output's own placeholder.
fn upstream_audio_shape(input: &InputConfig) -> Option<(u32, u8, u8)> {
    match input {
        InputConfig::St2110_30(c) | InputConfig::St2110_31(c) => {
            Some((c.sample_rate, c.bit_depth, c.channels))
        }
        InputConfig::RtpAudio(c) => Some((c.sample_rate, c.bit_depth, c.channels)),
        _ => None,
    }
}

/// Validates a top-level input definition.
///
/// Checks that `id` and `name` are non-empty and within length limits, then
/// delegates to [`validate_input`] for protocol-specific validation.
pub fn validate_input_definition(def: &InputDefinition) -> Result<()> {
    if def.id.is_empty() {
        bail!("Input definition ID cannot be empty");
    }
    if def.id.len() > 64 {
        bail!("Input definition ID must be at most 64 characters");
    }
    if def.name.is_empty() {
        bail!("Input definition name cannot be empty");
    }
    if def.name.len() > 256 {
        bail!("Input definition name must be at most 256 characters");
    }
    if let Some(ref group) = def.group
        && group.len() > 64 {
            bail!(
                "Input '{}': group tag must be at most 64 characters",
                def.id
            );
        }
    validate_input(&def.config)?;
    validate_input_interface_bindings(&def.id, &def.config)?;
    validate_ingress_delay(&def.id, &def.config)?;
    validate_ingress_dejitter(&def.id, &def.config)?;
    Ok(())
}

/// [`validate_input_definition`], plus what only an edit that names the
/// input refuses: an RTSP input's `rtsp_url` that is `rtsps://` or that
/// url::Url cannot read ([`crate::engine::input_rtsp::RtspUrlProblem`]). A
/// URL url::Url reads but whose password it may not read as written is not
/// refused: the same text can be a port ahead of an `@` in a path or query,
/// which plays as meant, so the input warns of it when it starts
/// ([`crate::engine::input_rtsp::userinfo_may_be_misread`]). Called by
/// `POST` / `PUT /api/v1/inputs` and the WS `create_input`, `update_input`
/// and `add_input`. A whole config holding such an input is warned of
/// instead ([`repair_rtsp_inputs`]): refused at load, it stopped the node.
///
/// A bonded input whose `encryption_key` is set and that has a RIST leg is
/// refused here too ([`validate_bond_key_covers_legs`]); a whole config is
/// held to that only for the bonded inputs it adds or changes
/// ([`validate_changed_bond_legs`]).
pub fn validate_input_edit(def: &InputDefinition) -> Result<()> {
    validate_input_definition(def)?;
    if let InputConfig::Rtsp(rtsp) = &def.config
        && let Some(problem) = crate::engine::input_rtsp::RtspUrlProblem::of(&rtsp.rtsp_url)
    {
        bail!("RTSP input: {}", problem.describe());
    }
    if let InputConfig::Bonded(c) = &def.config {
        validate_bond_key_covers_legs(
            c.encryption_key.as_deref(),
            &c.paths,
            &format!("bonded input '{}'", def.id),
        )?;
    }
    Ok(())
}

/// Refuse `id` for a new input when it starts with
/// [`crate::engine::ts_es_hitless::HITLESS_INPUT_PREFIX`], the prefix of the
/// PID-bus keys Hitless slots' mergers publish onto. An input id of their
/// whole shape ([`crate::engine::ts_es_hitless::is_hitless_bus_key`]) is
/// told from a merger's key by its PID alone, and a key of that shape is
/// handed no bus channel before its first packet; reserving the prefix keeps
/// input keys out of the shape altogether. Called where an input is
/// created — `POST /api/v1/inputs`, the WS `create_input`, and the WS
/// `add_input` of one the node does not have — and not by
/// [`validate_input_definition`], which an edit of an existing input and a
/// whole config go through too: an input an earlier release accepted keeps
/// its id, and a whole config holding one is warned of instead
/// ([`repair_hitless_slots`]).
pub fn validate_new_input_id(id: &str) -> Result<()> {
    let prefix = crate::engine::ts_es_hitless::HITLESS_INPUT_PREFIX;
    if id.starts_with(prefix) {
        bail!(
            "Input ID '{id}' starts with '{prefix}', which is reserved for the PID-bus keys of \
             Hitless slots' mergers — choose another (input_id_reserved)"
        );
    }
    Ok(())
}

/// Reject `ingress_delay_ms` values outside the supported 0..=1000
/// envelope. Per-input field, only meaningful on the input variants that
/// expose it (UDP, RTP, SRT, RTMP, RTSP).
fn validate_ingress_delay(input_id: &str, cfg: &InputConfig) -> Result<()> {
    let ms = match cfg {
        InputConfig::Rtp(c) => c.ingress_delay_ms,
        InputConfig::Udp(c) => c.ingress_delay_ms,
        InputConfig::Srt(c) => c.ingress_delay_ms,
        InputConfig::Rtmp(c) => c.ingress_delay_ms,
        InputConfig::Rtsp(c) => c.ingress_delay_ms,
        _ => None,
    };
    if let Some(v) = ms
        && v > 1000 {
            bail!(
                "Input '{input_id}': ingress_delay_ms = {v} out of range (0..=1000)"
            );
        }
    Ok(())
}

/// Reject `ingress_dejitter_ms` values outside the supported 20..=2000
/// envelope. Per-input field, only exposed on the raw UDP / RTP input
/// variants (the only TS-carrying inputs without transport-level
/// de-jitter). Bound mirrors the per-output `egress_buffer_ms` servo so
/// the two de-jitter stages share one operator mental model.
fn validate_ingress_dejitter(input_id: &str, cfg: &InputConfig) -> Result<()> {
    let (ms, residence) = match cfg {
        InputConfig::Rtp(c) => (c.ingress_dejitter_ms, c.ingress_residence_ms),
        InputConfig::Udp(c) => (c.ingress_dejitter_ms, c.ingress_residence_ms),
        _ => (None, None),
    };
    if let Some(v) = ms
        && !(20..=2000).contains(&v) {
            bail!(
                "Input '{input_id}': ingress_dejitter_ms = {v} out of range (20..=2000 ms)"
            );
        }
    // The residence cap bounds how long a packet may sit in the de-jitter
    // buffer. Without a de-jitter buffer there is nothing to bound, so
    // accepting the field alone would be a silent no-op — exactly the trap
    // the move off environment variables exists to close. Refuse it
    // instead, and say which field to set.
    if let Some(v) = residence {
        let Some(setpoint) = ms else {
            bail!(
                "Input '{input_id}': ingress_residence_ms = {v} has no effect without \
                 ingress_dejitter_ms — it caps how long a packet may sit in the de-jitter \
                 buffer, and there is no buffer to cap. Set ingress_dejitter_ms too, or \
                 remove ingress_residence_ms."
            );
        };
        // The floor is what the servo needs to work in before the hard shed
        // fires; the ceiling is the absolute residence bound.
        let floor = setpoint.saturating_add(40);
        if !(floor..=5000).contains(&v) {
            bail!(
                "Input '{input_id}': ingress_residence_ms = {v} out of range \
                 ({floor}..=5000 ms). The floor is ingress_dejitter_ms + 40 ms — a cap at or \
                 below the setpoint would shed the buffer the setpoint asks the servo to hold."
            );
        }
    }
    Ok(())
}

/// Validate the node-wide `tuning` block. Bounds mirror the per-input
/// fields exactly, so an operator who sets a node default and then a
/// per-input override is told the same thing by the same numbers.
fn validate_node_tuning(tuning: &crate::config::models::NodeTuningConfig) -> Result<()> {
    if let Some(v) = tuning.ingress_dejitter_ms
        && !(20..=2000).contains(&v)
    {
        bail!("tuning.ingress_dejitter_ms = {v} out of range (20..=2000 ms)");
    }
    if let Some(v) = tuning.ingress_residence_ms {
        // Node-wide, the setpoint this is paired with may be overridden
        // per input, so the floor is checked against the node default
        // (or the built-in 60 ms) rather than any one input's value.
        let setpoint = tuning.ingress_dejitter_ms.unwrap_or(60);
        let floor = setpoint.saturating_add(40);
        if !(floor..=5000).contains(&v) {
            bail!(
                "tuning.ingress_residence_ms = {v} out of range ({floor}..=5000 ms). \
                 The floor is tuning.ingress_dejitter_ms + 40 ms (default 60 + 40)."
            );
        }
    }
    if let Some(v) = tuning.heap_trim_secs
        && v != 0
        && !(10..=3600).contains(&v)
    {
        // 0 is "off" and is deliberately outside the range: a trimmer every
        // few seconds would put a per-arena lock sweep into the media path far
        // more often than the thing it is reclaiming justifies, and one an hour
        // apart is already slower than the growth it is sized against.
        bail!("tuning.heap_trim_secs = {v} out of range (0 = off, otherwise 10..=3600 s)");
    }
    Ok(())
}

/// Validate every `interface_binding` field reachable from an `InputConfig`
/// (primary leg + optional 2022-7 redundancy leg + optional SRT-bonding
/// endpoints). Walked once per input definition so the per-variant
/// validators don't need to learn about the new field.
fn validate_input_interface_bindings(input_id: &str, cfg: &InputConfig) -> Result<()> {
    match cfg {
        InputConfig::Rtp(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (RTP)"))?;
            }
            if let Some(red) = &c.redundancy
                && let Some(b) = &red.interface_binding {
                    validate_interface_binding(b, &format!("input '{input_id}' (RTP leg 2)"))?;
                }
        }
        InputConfig::Udp(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (UDP)"))?;
            }
        }
        InputConfig::Srt(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (SRT)"))?;
            }
            if let Some(red) = &c.redundancy
                && let Some(b) = &red.interface_binding {
                    validate_interface_binding(b, &format!("input '{input_id}' (SRT leg 2)"))?;
                }
            if let Some(bonding) = &c.bonding {
                for (i, ep) in bonding.endpoints.iter().enumerate() {
                    if let Some(b) = &ep.interface_binding {
                        validate_interface_binding(
                            b,
                            &format!("input '{input_id}' (SRT bonding endpoint {i})"),
                        )?;
                    }
                }
            }
        }
        InputConfig::Rist(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (RIST)"))?;
            }
        }
        InputConfig::St2110_30(c) | InputConfig::St2110_31(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (ST 2110 audio)"))?;
            }
        }
        InputConfig::St2110_40(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (ST 2110-40)"))?;
            }
        }
        InputConfig::St2110_20(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (ST 2110-20)"))?;
            }
        }
        InputConfig::St2110_23(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (ST 2110-23)"))?;
            }
        }
        InputConfig::RtpAudio(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("input '{input_id}' (rtp_audio)"))?;
            }
        }
        // Other input types (Rtmp, Rtsp, Webrtc, Whep, MediaPlayer, Replay,
        // TestPattern, Bonded) are out of Phase 1 scope. interface_binding
        // is not present on those config structs.
        _ => {}
    }
    Ok(())
}

/// Validates the input source configuration for a flow.
///
/// For **RTP** inputs: validates the `bind_addr` as a socket address, the optional
/// `interface_addr` as an IP address, and any FEC decode parameters.
///
/// For **SRT** inputs: validates the `local_addr` as a socket address, checks SRT
/// mode-specific requirements (e.g., `remote_addr` required for caller/rendezvous),
/// validates passphrase length and AES key length, and validates the optional
/// redundancy (leg 2) configuration.
/// Pull the optional `pid_overrides` block off any input config variant
/// that carries one. Returns `None` for variants where the field doesn't
/// exist (none today, but the helper is forward-compatible).
fn input_pid_overrides(input: &InputConfig) -> Option<&crate::config::models::TsPidOverridesMap> {
    match input {
        // A mosaic synthesises its own SPTS and exposes none of these
        // ingress knobs — its per-tile handling is in the compositor.
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => None,
        InputConfig::Rtp(c) => c.pid_overrides.as_ref(),
        InputConfig::Udp(c) => c.pid_overrides.as_ref(),
        InputConfig::Srt(c) => c.pid_overrides.as_ref(),
        InputConfig::Rist(c) => c.pid_overrides.as_ref(),
        InputConfig::Rtmp(c) => c.pid_overrides.as_ref(),
        InputConfig::Rtsp(c) => c.pid_overrides.as_ref(),
        InputConfig::Webrtc(c) => c.pid_overrides.as_ref(),
        InputConfig::Whep(c) => c.pid_overrides.as_ref(),
        InputConfig::TestPattern(c) => c.pid_overrides.as_ref(),
        InputConfig::MediaPlayer(c) => c.pid_overrides.as_ref(),
        InputConfig::Replay(c) => c.pid_overrides.as_ref(),
        InputConfig::St2110_30(c) => c.pid_overrides.as_ref(),
        InputConfig::St2110_31(c) => c.pid_overrides.as_ref(),
        InputConfig::St2110_40(_) => None,
        InputConfig::St2110_20(c) => c.pid_overrides.as_ref(),
        InputConfig::St2110_23(c) => c.pid_overrides.as_ref(),
        InputConfig::RtpAudio(c) => c.pid_overrides.as_ref(),
        // Bonded reassembles upstream payloads into the broadcast channel
        // verbatim — TS layout (and PIDs) follow the source. No synthetic
        // mux to override.
        InputConfig::Bonded(_) => None,
        // MXL video synthesises TS via in-process encode; MXL audio
        // synthesises TS only when audio_encode is set. Both surface
        // pid_overrides on the config struct. MXL ANC carries no TS.
        InputConfig::MxlVideo(c) => c.pid_overrides.as_ref(),
        InputConfig::MxlAudio(c) => c.pid_overrides.as_ref(),
        InputConfig::MxlAnc(_) => None,
        InputConfig::Sdi(c) => c.pid_overrides.as_ref(),
    }
}

/// Pull the optional ingress `program_number` filter off any TS-carrying
/// input config variant. None for variants without the field.
fn input_program_number(input: &InputConfig) -> Option<u16> {
    match input {
        // A mosaic synthesises its own SPTS and exposes none of these
        // ingress knobs — its per-tile handling is in the compositor.
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => None,
        InputConfig::Rtp(c) => c.program_number,
        InputConfig::Udp(c) => c.program_number,
        InputConfig::Srt(c) => c.program_number,
        InputConfig::Rist(c) => c.program_number,
        InputConfig::Rtmp(c) => c.program_number,
        InputConfig::Rtsp(c) => c.program_number,
        InputConfig::Webrtc(c) => c.program_number,
        InputConfig::Whep(c) => c.program_number,
        InputConfig::TestPattern(c) => c.program_number,
        InputConfig::MediaPlayer(c) => c.program_number,
        InputConfig::Replay(c) => c.program_number,
        InputConfig::St2110_30(_)
        | InputConfig::St2110_31(_)
        | InputConfig::RtpAudio(_)
        | InputConfig::St2110_20(_)
        | InputConfig::St2110_23(_)
        | InputConfig::St2110_40(_)
        | InputConfig::Bonded(_)
        // MXL doesn't ingest external MPEG-TS — no program_number filter
        // is meaningful. The synthesised TS (when MxlAudio has
        // audio_encode set) always emits program 1.
        | InputConfig::MxlVideo(_)
        | InputConfig::MxlAudio(_)
        | InputConfig::MxlAnc(_)
        | InputConfig::Sdi(_) => None,
    }
}

/// Pull the optional ingress `pid_map` off any TS-carrying input config
/// variant. None for variants without the field.
fn input_pid_map(input: &InputConfig) -> Option<&std::collections::BTreeMap<u16, u16>> {
    match input {
        // A mosaic synthesises its own SPTS and exposes none of these
        // ingress knobs — its per-tile handling is in the compositor.
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => None,
        InputConfig::Rtp(c) => c.pid_map.as_ref(),
        InputConfig::Udp(c) => c.pid_map.as_ref(),
        InputConfig::Srt(c) => c.pid_map.as_ref(),
        InputConfig::Rist(c) => c.pid_map.as_ref(),
        InputConfig::Rtmp(c) => c.pid_map.as_ref(),
        InputConfig::Rtsp(c) => c.pid_map.as_ref(),
        InputConfig::Webrtc(c) => c.pid_map.as_ref(),
        InputConfig::Whep(c) => c.pid_map.as_ref(),
        InputConfig::TestPattern(c) => c.pid_map.as_ref(),
        InputConfig::MediaPlayer(c) => c.pid_map.as_ref(),
        InputConfig::Replay(c) => c.pid_map.as_ref(),
        InputConfig::St2110_30(_)
        | InputConfig::St2110_31(_)
        | InputConfig::RtpAudio(_)
        | InputConfig::St2110_20(_)
        | InputConfig::St2110_23(_)
        | InputConfig::St2110_40(_)
        | InputConfig::Bonded(_)
        | InputConfig::MxlVideo(_)
        | InputConfig::MxlAudio(_)
        | InputConfig::MxlAnc(_)
        | InputConfig::Sdi(_) => None,
    }
}

/// Pull `audio_encode` from any input that supports it.
fn input_audio_encode(input: &InputConfig) -> Option<&crate::config::models::AudioEncodeConfig> {
    match input {
        // A mosaic synthesises its own SPTS and exposes none of these
        // ingress knobs — its per-tile handling is in the compositor.
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => None,
        InputConfig::Rtp(c) => c.audio_encode.as_ref(),
        InputConfig::Udp(c) => c.audio_encode.as_ref(),
        InputConfig::Srt(c) => c.audio_encode.as_ref(),
        InputConfig::Rist(c) => c.audio_encode.as_ref(),
        InputConfig::Rtmp(c) => c.audio_encode.as_ref(),
        InputConfig::Rtsp(c) => c.audio_encode.as_ref(),
        InputConfig::Webrtc(c) => c.audio_encode.as_ref(),
        InputConfig::Whep(c) => c.audio_encode.as_ref(),
        InputConfig::TestPattern(c) => c.audio_encode.as_ref(),
        InputConfig::MediaPlayer(c) => c.audio_encode.as_ref(),
        InputConfig::Replay(c) => c.audio_encode.as_ref(),
        InputConfig::St2110_30(c) | InputConfig::St2110_31(c) => c.audio_encode.as_ref(),
        InputConfig::RtpAudio(c) => c.audio_encode.as_ref(),
        InputConfig::MxlAudio(c) => c.audio_encode.as_ref(),
        InputConfig::Sdi(c) => c.audio_encode.as_ref(),
        InputConfig::St2110_20(_)
        | InputConfig::St2110_23(_)
        | InputConfig::St2110_40(_)
        | InputConfig::Bonded(_)
        | InputConfig::MxlVideo(_)
        | InputConfig::MxlAnc(_) => None,
    }
}

/// Pull `video_encode` from any input that supports it.
fn input_video_encode(input: &InputConfig) -> Option<&crate::config::models::VideoEncodeConfig> {
    match input {
        // A mosaic synthesises its own SPTS and exposes none of these
        // ingress knobs — its per-tile handling is in the compositor.
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => None,
        InputConfig::Rtp(c) => c.video_encode.as_ref(),
        InputConfig::Udp(c) => c.video_encode.as_ref(),
        InputConfig::Srt(c) => c.video_encode.as_ref(),
        InputConfig::Rist(c) => c.video_encode.as_ref(),
        InputConfig::Rtmp(c) => c.video_encode.as_ref(),
        InputConfig::Rtsp(c) => c.video_encode.as_ref(),
        InputConfig::Webrtc(c) => c.video_encode.as_ref(),
        InputConfig::Whep(c) => c.video_encode.as_ref(),
        InputConfig::TestPattern(c) => c.video_encode.as_ref(),
        InputConfig::MediaPlayer(c) => c.video_encode.as_ref(),
        InputConfig::Replay(c) => c.video_encode.as_ref(),
        InputConfig::St2110_20(c) => Some(&c.video_encode),
        InputConfig::St2110_23(c) => Some(&c.video_encode),
        InputConfig::MxlVideo(c) => Some(&c.video_encode),
        InputConfig::Sdi(c) => Some(&c.video_encode),
        InputConfig::St2110_30(_)
        | InputConfig::St2110_31(_)
        | InputConfig::RtpAudio(_)
        | InputConfig::St2110_40(_)
        | InputConfig::Bonded(_)
        | InputConfig::MxlAudio(_)
        | InputConfig::MxlAnc(_) => None,
    }
}

/// Pull `audio_encode` from any output that supports it.
fn output_audio_encode(output: &OutputConfig) -> Option<&crate::config::models::AudioEncodeConfig> {
    match output {
        OutputConfig::Rtp(c) => c.audio_encode.as_ref(),
        OutputConfig::Udp(c) => c.audio_encode.as_ref(),
        OutputConfig::Srt(c) => c.audio_encode.as_ref(),
        OutputConfig::Rist(c) => c.audio_encode.as_ref(),
        OutputConfig::Rtmp(c) => c.audio_encode.as_ref(),
        OutputConfig::Hls(c) => c.audio_encode.as_ref(),
        OutputConfig::Cmaf(c) => c.audio_encode.as_ref(),
        OutputConfig::Webrtc(c) => c.audio_encode.as_ref(),
        OutputConfig::St2110_30(_)
        | OutputConfig::St2110_31(_)
        | OutputConfig::St2110_40(_)
        | OutputConfig::St2110_20(_)
        | OutputConfig::St2110_23(_)
        | OutputConfig::RtpAudio(_)
        | OutputConfig::Bonded(_)
        | OutputConfig::Display(_)
        | OutputConfig::Sdi(_)
        | OutputConfig::MxlVideo(_)
        | OutputConfig::MxlAudio(_)
        | OutputConfig::MxlAnc(_) => None,
    }
}

/// Pull `video_encode` from any output that supports it.
fn output_video_encode(output: &OutputConfig) -> Option<&crate::config::models::VideoEncodeConfig> {
    match output {
        OutputConfig::Rtp(c) => c.video_encode.as_ref(),
        OutputConfig::Udp(c) => c.video_encode.as_ref(),
        OutputConfig::Srt(c) => c.video_encode.as_ref(),
        OutputConfig::Rist(c) => c.video_encode.as_ref(),
        OutputConfig::Rtmp(c) => c.video_encode.as_ref(),
        OutputConfig::Hls(_) => None,
        OutputConfig::Cmaf(c) => c.video_encode.as_ref(),
        OutputConfig::Webrtc(c) => c.video_encode.as_ref(),
        OutputConfig::St2110_30(_)
        | OutputConfig::St2110_31(_)
        | OutputConfig::St2110_40(_)
        | OutputConfig::St2110_20(_)
        | OutputConfig::St2110_23(_)
        | OutputConfig::RtpAudio(_)
        | OutputConfig::Bonded(_)
        | OutputConfig::Display(_)
        | OutputConfig::Sdi(_)
        | OutputConfig::MxlVideo(_)
        | OutputConfig::MxlAudio(_)
        | OutputConfig::MxlAnc(_) => None,
    }
}

/// Reject the combination of multi-program `pid_overrides` AND
/// `audio_encode` / `video_encode` on the same input or output.
///
/// **Why:** the in-place transcode replacers (`TsAudioReplacer` /
/// `TsVideoReplacer`) currently maintain a single per-replacer codec /
/// PES / PTS / CC state and lock onto one program in the PAT. Per-program
/// codec contexts are a deeper refactor and not yet implemented, so an
/// operator who supplies overrides for 2+ programs alongside transcoding
/// would silently get only the first program transcoded (other programs'
/// override entries would be ignored). Catch this at config time so the
/// operator gets a clear error and a documented workaround: split into
/// one output per program, each with its own `program_number` filter +
/// single-program `pid_overrides` + `audio_encode` / `video_encode`.
///
/// The MPTS-passthrough rewriter (no transcode) DOES walk every program
/// and handles per-program PID overrides correctly — it's only the
/// transcoded path that's single-program today.
fn check_multi_program_transcode_combo(
    pid_overrides: Option<&crate::config::models::TsPidOverridesMap>,
    audio_encode: Option<&crate::config::models::AudioEncodeConfig>,
    video_encode: Option<&crate::config::models::VideoEncodeConfig>,
    context: &str,
) -> Result<()> {
    let po = match pid_overrides {
        Some(m) if !m.is_empty() => m,
        _ => return Ok(()),
    };
    let has_transcode = audio_encode.is_some() || video_encode.is_some();
    if !has_transcode {
        return Ok(());
    }
    let programs: Vec<u16> = po.keys().copied().collect();
    if programs.len() > 1 {
        bail!(
            "{context}: multi-program pid_overrides (programs={programs:?}) combined with audio_encode / video_encode is not supported today — the transcode replacers handle one program at a time. Workaround: split into one output per program, each with its own program_number filter + single-program pid_overrides + audio_encode/video_encode. Multi-program transcoding in a single output is tracked as a deeper refactor."
        );
    }
    Ok(())
}

/// True for inputs that always emit a single fixed program (program 1)
/// via `TsMuxer`. Used by `validate_pid_overrides` to refuse a
/// per-program map with keys other than 1 on these variants. Inputs that
/// can ingest external MPTS (RTP/UDP/SRT/RIST/Bonded) or that may play
/// MPTS files (MediaPlayer/Replay) return `false`.
fn input_is_synthetic_ts(input: &InputConfig) -> bool {
    match input {
        // Wrapped in TsMuxer, always SPTS program 1 — same as a test pattern.
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => true,
        // Wrapped in TsMuxer at ingress — always SPTS, program 1.
        InputConfig::Rtmp(_)
        | InputConfig::Rtsp(_)
        | InputConfig::Webrtc(_)
        | InputConfig::Whep(_)
        | InputConfig::TestPattern(_)
        | InputConfig::St2110_20(_)
        | InputConfig::St2110_23(_)
        // MXL video always synthesises TS (video_encode mandatory).
        | InputConfig::MxlVideo(_)
        | InputConfig::Sdi(_) => true,
        // PCM inputs become synthetic-TS only when audio_encode is set
        // (turning them into TS carriers via input_pcm_encode + TsMuxer).
        InputConfig::St2110_30(c) | InputConfig::St2110_31(c) => c.audio_encode.is_some(),
        InputConfig::RtpAudio(c) => c.audio_encode.is_some(),
        InputConfig::MxlAudio(c) => c.audio_encode.is_some(),
        // External-TS sources may carry MPTS.
        InputConfig::Rtp(_)
        | InputConfig::Udp(_)
        | InputConfig::Srt(_)
        | InputConfig::Rist(_)
        | InputConfig::MediaPlayer(_)
        | InputConfig::Replay(_)
        | InputConfig::Bonded(_) => false,
        // ANC, no MPEG-TS layer at all.
        InputConfig::St2110_40(_) => false,
        InputConfig::MxlAnc(_) => false,
    }
}

/// Pull the optional `pid_overrides` block off any output config variant
/// that carries one. HLS / CMAF emit their own segment-level mux (PIDs
/// are managed inside the segmenter, not exposed); the ST 2110-* outputs
/// emit raw essence (no MPEG-TS PIDs at all). For those variants this
/// helper returns `None` and the validator skips the check.
fn output_pid_overrides(output: &OutputConfig) -> Option<&crate::config::models::TsPidOverridesMap> {
    match output {
        OutputConfig::Rtp(c) => c.pid_overrides.as_ref(),
        OutputConfig::Udp(c) => c.pid_overrides.as_ref(),
        OutputConfig::Srt(c) => c.pid_overrides.as_ref(),
        OutputConfig::Rist(c) => c.pid_overrides.as_ref(),
        OutputConfig::Rtmp(c) => c.pid_overrides.as_ref(),
        OutputConfig::Hls(_) => None,
        OutputConfig::Cmaf(_) => None,
        OutputConfig::Webrtc(c) => c.pid_overrides.as_ref(),
        OutputConfig::St2110_30(_) => None,
        OutputConfig::St2110_31(_) => None,
        OutputConfig::St2110_40(_) => None,
        OutputConfig::St2110_20(_) => None,
        OutputConfig::St2110_23(_) => None,
        OutputConfig::RtpAudio(c) => c.pid_overrides.as_ref(),
        OutputConfig::Bonded(_) => None,
        // Local-display playout decodes audio + video into KMS / ALSA —
        // no MPEG-TS leaves the box, so PID overrides do not apply.
        OutputConfig::Display(_) => None,
        // SDI playout decodes video onto a DeckLink connector — no MPEG-TS
        // leaves the box, so PID overrides do not apply.
        OutputConfig::Sdi(_) => None,
        // MXL outputs publish raw essence onto a shared-memory bus —
        // there is no MPEG-TS layer, so PID overrides are not applicable.
        OutputConfig::MxlVideo(_)
        | OutputConfig::MxlAudio(_)
        | OutputConfig::MxlAnc(_) => None,
    }
}

fn validate_input(input: &InputConfig) -> Result<()> {
    // Universal: validate any pid_overrides block on the input. Range +
    // intra-block-collision checks; if unset, no-op.
    validate_pid_overrides(
        input_pid_overrides(input),
        "input pid_overrides",
        input_is_synthetic_ts(input),
    )?;
    validate_program_number(input_program_number(input), "input program_number")?;
    validate_pid_map(input_pid_map(input), "input pid_map")?;
    check_multi_program_transcode_combo(
        input_pid_overrides(input),
        input_audio_encode(input),
        input_video_encode(input),
        "input",
    )?;
    match input {
        InputConfig::Rtp(rtp) => {
            validate_socket_addr(&rtp.bind_addr, "RTP input bind_addr")?;
            if let Some(ref ext) = rtp.external_address {
                validate_socket_addr(ext, "RTP input external_address")?;
            }
            if let Some(ref iface) = rtp.interface_addr {
                validate_ip_addr(iface, "RTP input interface_addr")?;
            }
            if let Some(ref fec) = rtp.fec_decode {
                validate_fec(fec)?;
            }
            // Validate address family consistency
            validate_rtp_input_addr_family(rtp)?;
            validate_ssm_source(&rtp.bind_addr, rtp.source_addr.as_deref(), "RTP input")?;
            // Validate source IP allow-list
            if let Some(ref sources) = rtp.allowed_sources {
                for src in sources {
                    validate_ip_addr(src, "RTP input allowed_sources")?;
                }
            }
            // Validate payload type allow-list
            if let Some(ref pts) = rtp.allowed_payload_types {
                for &pt in pts {
                    if pt > 127 {
                        bail!("RTP input allowed_payload_types: PT must be 0-127, got {pt}");
                    }
                }
            }
            // Validate rate limit
            if let Some(rate) = rtp.max_bitrate_mbps {
                if rate <= 0.0 {
                    bail!("RTP input max_bitrate_mbps must be positive, got {rate}");
                }
                if rate > 10_000.0 {
                    bail!("RTP input max_bitrate_mbps must be at most 10000 (10 Gbps), got {rate}");
                }
            }
            // Validate 2022-7 redundancy (leg 2)
            if let Some(ref red) = rtp.redundancy {
                validate_socket_addr(&red.bind_addr, "RTP input redundancy bind_addr")?;
                if let Some(ref iface) = red.interface_addr {
                    validate_ip_addr(iface, "RTP input redundancy interface_addr")?;
                }
                // Validate leg 2 address family consistency
                let leg1: SocketAddr = rtp.bind_addr.parse()?;
                let leg2: SocketAddr = red.bind_addr.parse()?;
                if leg1.is_ipv4() != leg2.is_ipv4() {
                    bail!("RTP input redundancy: leg 1 ({}) and leg 2 ({}) must use the same address family", rtp.bind_addr, red.bind_addr);
                }
                if let Some(ref iface) = red.interface_addr {
                    let iface_ip: std::net::IpAddr = iface.parse()?;
                    if leg2.is_ipv4() != iface_ip.is_ipv4() {
                        bail!("RTP input redundancy: bind_addr and interface_addr must use the same address family");
                    }
                }
                validate_ssm_source(
                    &red.bind_addr,
                    red.source_addr.as_deref(),
                    "RTP input redundancy",
                )?;
                if let Some(ms) = red.path_differential_ms
                    && !(5..=2000).contains(&ms) {
                        bail!(
                            "RTP input redundancy: path_differential_ms must be in 5..=2000 \
                             (got {ms})"
                        );
                    }
            }
            validate_input_transcode_group_a(
                rtp.audio_encode.as_ref(),
                rtp.transcode.as_ref(),
                rtp.video_encode.as_ref(),
                "RTP input",
            )?;
        }
        InputConfig::Udp(udp) => {
            validate_socket_addr(&udp.bind_addr, "UDP input bind_addr")?;
            if let Some(ref ext) = udp.external_address {
                validate_socket_addr(ext, "UDP input external_address")?;
            }
            if let Some(ref iface) = udp.interface_addr {
                validate_ip_addr(iface, "UDP input interface_addr")?;
                // Validate address family consistency
                let bind_sa: SocketAddr = udp.bind_addr.parse().unwrap();
                let iface_ip: std::net::IpAddr = iface.parse().map_err(|_| {
                    anyhow::anyhow!("UDP input interface_addr: invalid IP address '{iface}'")
                })?;
                if bind_sa.ip().is_ipv4() != iface_ip.is_ipv4() {
                    bail!(
                        "UDP input: bind_addr '{}' and interface_addr '{}' must use the same address family",
                        udp.bind_addr, iface
                    );
                }
            }
            validate_ssm_source(&udp.bind_addr, udp.source_addr.as_deref(), "UDP input")?;
            validate_input_transcode_group_a(
                udp.audio_encode.as_ref(),
                udp.transcode.as_ref(),
                udp.video_encode.as_ref(),
                "UDP input",
            )?;
        }
        InputConfig::Srt(srt) => {
            match srt.mode {
                SrtMode::Listener | SrtMode::Rendezvous => {
                    let addr = srt.local_addr.as_deref()
                        .ok_or_else(|| anyhow::anyhow!("SRT input local_addr is required for {:?} mode", srt.mode))?;
                    validate_socket_addr(addr, "SRT input local_addr")?;
                }
                SrtMode::Caller => {
                    if let Some(ref addr) = srt.local_addr {
                        validate_socket_addr(addr, "SRT input local_addr")?;
                        reject_srt_caller_self_connect(
                            addr,
                            srt.remote_addr.as_deref(),
                            "SRT input",
                        )?;
                    }
                }
            }
            if let Some(ref ext) = srt.external_address {
                if !matches!(srt.mode, SrtMode::Listener) {
                    bail!(
                        "SRT input: external_address is only meaningful in listener mode, got {:?}",
                        srt.mode
                    );
                }
                validate_socket_addr(ext, "SRT input external_address")?;
            }
            validate_srt_common(
                &srt.mode, &srt.remote_addr,
                srt.passphrase.as_deref(), srt.aes_key_len, srt.crypto_mode.as_deref(),
                srt.max_rexmit_bw, srt.stream_id.as_deref(), srt.packet_filter.as_deref(),
                srt.max_bw, srt.overhead_bw, srt.flight_flag_size,
                srt.send_buffer_size, srt.recv_buffer_size, srt.ip_tos,
                srt.retransmit_algo.as_deref(), srt.send_drop_delay, srt.loss_max_ttl,
                srt.km_refresh_rate, srt.km_pre_announce, srt.payload_size,
                srt.mss, srt.ip_ttl,
                "SRT input",
            )?;
            if srt.redundancy.is_some() && srt.bonding.is_some() {
                bail!(
                    "SRT input: `redundancy` and `bonding` are mutually exclusive (bonding is libsrt-native SMPTE 2022-7 / primary-backup; redundancy is the app-layer fallback)"
                );
            }
            if let Some(ref red) = srt.redundancy {
                validate_srt_redundancy(red, "SRT input")?;
                if let Some(ms) = red.path_differential_ms
                    && !(5..=2000).contains(&ms) {
                        bail!(
                            "SRT input redundancy: path_differential_ms must be in 5..=2000 \
                             (got {ms})"
                        );
                    }
            }
            if let Some(ref bond) = srt.bonding {
                validate_srt_bonding(bond, &srt.mode, "SRT input")?;
            }
            if let Some(ref tm) = srt.transport_mode
                && !matches!(tm.as_str(), "ts" | "audio_302m") {
                    bail!(
                        "SRT input: transport_mode must be 'ts' or 'audio_302m', got '{}'",
                        tm
                    );
                }
            validate_input_transcode_group_a(
                srt.audio_encode.as_ref(),
                srt.transcode.as_ref(),
                srt.video_encode.as_ref(),
                "SRT input",
            )?;
        }
        InputConfig::Rist(rist) => {
            validate_rist_input(rist)?;
            validate_input_transcode_group_a(
                rist.audio_encode.as_ref(),
                rist.transcode.as_ref(),
                rist.video_encode.as_ref(),
                "RIST input",
            )?;
        }
        InputConfig::Rtmp(rtmp) => {
            validate_socket_addr(&rtmp.listen_addr, "RTMP input listen_addr")?;
            if let Some(ref ext) = rtmp.external_address {
                validate_socket_addr(ext, "RTMP input external_address")?;
            }
            if rtmp.app.is_empty() {
                bail!("RTMP input app name must not be empty");
            }
            if rtmp.app.len() > 64 {
                bail!("RTMP input app name must be at most 64 characters");
            }
            if let Some(ref key) = rtmp.stream_key
                && key.len() > 256 {
                    bail!("RTMP input stream_key must be at most 256 characters");
                }
            validate_input_transcode_group_a(
                rtmp.audio_encode.as_ref(),
                rtmp.transcode.as_ref(),
                rtmp.video_encode.as_ref(),
                "RTMP input",
            )?;
        }
        InputConfig::Rtsp(rtsp) => {
            // `rtsps://`, and a URL url::Url cannot read, pass here: this
            // is also the boot gate, and a whole config keeps such
            // an input with a Warning (`repair_rtsp_inputs`) rather than stop
            // the node. The edits that name the input refuse them
            // (`validate_input_edit`).
            if !rtsp.rtsp_url.starts_with("rtsp://") && !rtsp.rtsp_url.starts_with("rtsps://") {
                bail!("RTSP input: rtsp_url must start with rtsp://");
            }
            if rtsp.rtsp_url.len() > 2048 {
                bail!("RTSP input: rtsp_url must be at most 2048 characters");
            }
            if let Some(ref user) = rtsp.username
                && user.len() > 256 {
                    bail!("RTSP input: username must be at most 256 characters");
                }
            if let Some(ref pass) = rtsp.password
                && pass.len() > 256 {
                    bail!("RTSP input: password must be at most 256 characters");
                }
            // A whole config has it repaired first, to 300
            // (`repair_rtsp_inputs`): earlier releases read it nowhere.
            if !RTSP_TIMEOUT_SECS.contains(&rtsp.timeout_secs) {
                bail!(
                    "RTSP input: timeout_secs must be between 1 and 300 (got {})",
                    rtsp.timeout_secs
                );
            }
            validate_input_transcode_group_a(
                rtsp.audio_encode.as_ref(),
                rtsp.transcode.as_ref(),
                rtsp.video_encode.as_ref(),
                "RTSP input",
            )?;
        }
        InputConfig::Webrtc(webrtc) => {
            if let Some(ref bind) = webrtc.bind_addr
                && bind.parse::<std::net::SocketAddr>().is_err() {
                    bail!("WebRTC input: invalid bind_addr '{}'", bind);
                }
            if let Some(ref token) = webrtc.bearer_token
                && token.len() > 4096 {
                    bail!("WebRTC input: bearer_token must be at most 4096 characters");
                }
            if let Some(ref ip) = webrtc.public_ip
                && ip.parse::<std::net::IpAddr>().is_err() {
                    bail!("WebRTC input: invalid public_ip '{}'", ip);
                }
            if let Some(ref stun) = webrtc.stun_server
                && stun.len() > 2048 {
                    bail!("WebRTC input: stun_server must be at most 2048 characters");
                }
            validate_input_transcode_group_a(
                webrtc.audio_encode.as_ref(),
                webrtc.transcode.as_ref(),
                webrtc.video_encode.as_ref(),
                "WebRTC input",
            )?;
        }
        InputConfig::Whep(whep) => {
            if !whep.whep_url.starts_with("http://") && !whep.whep_url.starts_with("https://") {
                bail!("WHEP input: whep_url must start with http:// or https://");
            }
            if whep.whep_url.len() > 2048 {
                bail!("WHEP input: whep_url must be at most 2048 characters");
            }
            if let Some(ref token) = whep.bearer_token
                && token.len() > 4096 {
                    bail!("WHEP input: bearer_token must be at most 4096 characters");
                }
            if let Some(ref fp) = whep.cert_fingerprint {
                crate::util::tls::canonicalise_fingerprint(fp)
                    .map_err(|e| anyhow::anyhow!("WHEP input: cert_fingerprint: {}", e))?;
            }
            validate_input_transcode_group_a(
                whep.audio_encode.as_ref(),
                whep.transcode.as_ref(),
                whep.video_encode.as_ref(),
                "WHEP input",
            )?;
        }
        InputConfig::St2110_30(c) => validate_st2110_audio_input(c, St2110Profile::Pcm)?,
        InputConfig::St2110_31(c) => validate_st2110_audio_input(c, St2110Profile::Aes3)?,
        InputConfig::St2110_40(c) => validate_st2110_ancillary_input(c)?,
        InputConfig::St2110_20(c) => validate_st2110_video_input(c)?,
        InputConfig::St2110_23(c) => validate_st2110_23_input(c)?,
        InputConfig::RtpAudio(c) => validate_rtp_audio_input(c)?,
        InputConfig::Bonded(c) => validate_bonded_input(c)?,
        InputConfig::TestPattern(c) => validate_test_pattern_input(c)?,
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(c) => validate_mosaic_input(c)?,
        InputConfig::MediaPlayer(c) => validate_media_player_input(c)?,
        InputConfig::Replay(c) => validate_replay_input(c)?,
        InputConfig::MxlVideo(c) => validate_mxl_video_input(c)?,
        InputConfig::MxlAudio(c) => validate_mxl_audio_input(c)?,
        InputConfig::MxlAnc(c)   => validate_mxl_anc_input(c)?,
        InputConfig::Sdi(c) => validate_sdi_input(c)?,
    }
    Ok(())
}

/// Validate a [`crate::config::models::ReplayInputConfig`]. Checks that
/// `recording_id` and optional `clip_id` are sane identifiers; the actual
/// existence of the recording on disk is checked at input start so the
/// runtime can emit a clear `replay_clip_not_found` event the manager
/// surfaces, rather than blocking config save.
fn validate_replay_input(c: &crate::config::models::ReplayInputConfig) -> Result<()> {
    validate_replay_id(&c.recording_id, "replay input recording_id")?;
    if let Some(ref clip_id) = c.clip_id {
        validate_replay_id(clip_id, "replay input clip_id")?;
    }
    validate_input_transcode_group_a(
        c.audio_encode.as_ref(),
        c.transcode.as_ref(),
        c.video_encode.as_ref(),
        "Replay input",
    )?;
    Ok(())
}

/// Strict identifier validator for replay recording / clip IDs. 1–64
/// chars, ASCII alphanumerics + `_-`. Mirrors the media-filename
/// character set minus path-friendly punctuation; replay IDs are
/// internal and don't need to round-trip through file pickers.
pub(crate) fn validate_replay_id(id: &str, label: &str) -> Result<()> {
    if id.is_empty() {
        bail!("{label}: must not be empty");
    }
    if id.len() > 64 {
        bail!("{label}: must be at most 64 characters (got {})", id.len());
    }
    for ch in id.chars() {
        let ok = ch.is_ascii_alphanumeric() || ch == '_' || ch == '-';
        if !ok {
            bail!(
                "{label}: may only contain ASCII alphanumerics and '_-' (got '{ch}')"
            );
        }
    }
    Ok(())
}

/// Is this string exactly one ordinary path component — no separators, not
/// `.` or `..`, nothing the filesystem would read as more than a name?
fn is_single_path_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains(['/', '\\', '\0'])
}

/// Validate a [`crate::config::models::RecordingConfig`]. Bounds-check the
/// segment cadence, sanity-check the optional storage_id, and accept the
/// retention / size caps as advisory (the writer enforces them at runtime).
pub(crate) fn validate_recording_config(
    c: &crate::config::models::RecordingConfig,
    flow_id: &str,
) -> Result<()> {
    if c.segment_seconds < 2 || c.segment_seconds > 60 {
        bail!(
            "Flow '{flow_id}': recording.segment_seconds must be in 2..=60 (got {})",
            c.segment_seconds
        );
    }
    match c.storage_id {
        Some(ref sid) => {
            validate_replay_id(sid, &format!("Flow '{flow_id}' recording.storage_id"))?;
        }
        // With no `storage_id` the recorder files under the flow id, and a flow
        // id is bounded by length alone — it may carry `.` and `/`, because
        // `stadium.cam1` is a legitimate name. The strict replay charset cannot
        // be applied here: it would refuse, at config load, every dotted flow
        // that records today and crash-loop the node on upgrade. What is
        // refused is only what the filesystem would read as a path: the
        // directory is `replay_root().join(id)`, so `../x` escapes the root
        // and `/tmp/x` replaces it outright.
        None if !is_single_path_component(flow_id) => bail!(
            "Flow '{flow_id}': recording has no storage_id and the flow id cannot be \
             used as a directory name — set recording.storage_id explicitly"
        ),
        None => {}
    }
    if let Some(pb) = c.pre_buffer_seconds {
        if !(1..=300).contains(&pb) {
            bail!(
                "Flow '{flow_id}': recording.pre_buffer_seconds must be in 1..=300 (got {pb})"
            );
        }
        // Pre-buffer is the *floor* of retention while disarmed — a
        // pre-buffer larger than the configured retention is incoherent
        // (the writer would prune segments inside the pre-buffer window
        // on every roll). Skip the comparison when retention is
        // unlimited (0) — pre-buffer is bounded only by max_bytes /
        // free disk in that mode.
        if c.retention_seconds != 0 && pb as u64 > c.retention_seconds {
            bail!(
                "Flow '{flow_id}': recording.pre_buffer_seconds ({pb}) cannot exceed \
                 recording.retention_seconds ({})",
                c.retention_seconds
            );
        }
    }
    if let Some(fs) = c.filmstrip_seconds
        && !(1..=30).contains(&fs) {
            bail!(
                "Flow '{flow_id}': recording.filmstrip_seconds must be in 1..=30 (got {fs})"
            );
        }
    Ok(())
}

/// Most tiles one mosaic canvas may carry (MULTIVIEWER_PLAN.md §1.5).
#[cfg(feature = "multiviewer")]
pub const MAX_MOSAIC_TILES: usize = 64;

/// Validate a mosaic (multiviewer wall) input.
///
/// The geometry rules live in [`crate::engine::mosaic`] and are shared with the
/// compositor itself, so an operator is refused here for exactly the reasons
/// the renderer would refuse them at run time — rather than the two drifting
/// apart and a wall being accepted that cannot be drawn.
#[cfg(feature = "multiviewer")]
fn validate_mosaic_input(cfg: &crate::config::models::MosaicInputConfig) -> Result<()> {
    use crate::engine::mosaic::{Canvas, MosaicLayout, Tile, TileLiveness, TileRect};

    if !(1..=60).contains(&cfg.fps) {
        return Err(anyhow::anyhow!("mosaic: fps must be in 1..=60 (got {})", cfg.fps));
    }
    if !(100..=200_000).contains(&cfg.video_bitrate_kbps) {
        return Err(anyhow::anyhow!(
            "mosaic: video_bitrate_kbps must be in 100..=200000 (got {})",
            cfg.video_bitrate_kbps
        ));
    }
    // Every 4:2:0 encoder needs even dimensions; refusing here beats an opaque
    // `avcodec_open2` failure at the first frame.
    if !cfg.width.is_multiple_of(2) || !cfg.height.is_multiple_of(2) {
        return Err(anyhow::anyhow!(
            "mosaic: canvas width and height must both be even (got {}x{})",
            cfg.width,
            cfg.height
        ));
    }
    // The canvas honours this now (#129), so an unrecognised name has to be
    // refused here. It used to be length-checked only, on the reasoning that the
    // value reached nothing — which was true, and was the defect: `"banana"`
    // saved cleanly and the wall quietly encoded x264 regardless. Same list as
    // an output's `video_encode.codec`, shared rather than copied.
    if cfg.codec.len() > 64 {
        return Err(anyhow::anyhow!("mosaic: codec name is too long"));
    }
    validate_encoder_codec_name(&cfg.codec, "mosaic: codec")?;
    // Explicit backends only. Naming `h264_qsv` on a build without
    // `video-encoder-qsv` is a mistake worth catching at save time, with a
    // message naming the rebuild.
    //
    // An **auto** string is deliberately let through, unlike an output's. A
    // build with `multiviewer` and no encoder at all is a real, CI-exercised
    // configuration, and a wall must still be *storable* on it: `build_encoder`
    // refuses at flow start with the message that names the rebuild, which is
    // both later and better than refusing to save the config that would work
    // the moment the node is rebuilt.
    if !matches!(cfg.codec.as_str(), "h264_auto" | "hevc_auto" | "auto") {
        encoder_backend_feature_missing(&cfg.codec, "mosaic: codec")?;
    }
    // Tile-count ceiling, asked for by MULTIVIEWER_PLAN.md §1.5 and omitted
    // when the compositor shipped.
    //
    // Not arbitrary tidiness: every tile is an independent decode + scale task
    // with its own `watch` channel and its own tile-sized buffer, so the cost is
    // linear in tile count and paid on a node that is also carrying the live
    // feeds being watched. `MosaicLayout::validate` bounds geometry but not
    // population, so without this a config asking for ten thousand tiles is
    // accepted and spawns ten thousand tasks.
    //
    // 64 is the plan's number and comfortably above a 7x7 wall.
    if cfg.tiles.len() > MAX_MOSAIC_TILES {
        return Err(anyhow::anyhow!(
            "mosaic: at most {MAX_MOSAIC_TILES} tiles (got {})",
            cfg.tiles.len()
        ));
    }

    for tile in &cfg.tiles {
        if tile.id.is_empty() || tile.id.len() > 64 {
            return Err(anyhow::anyhow!(
                "mosaic: tile id must be 1..=64 characters (got {:?})",
                tile.id
            ));
        }
        if tile.label.len() > 64 {
            return Err(anyhow::anyhow!("mosaic: tile '{}' label is too long", tile.id));
        }
        if let Some(ref src) = tile.source_input_id
            && (src.is_empty() || src.len() > 64)
        {
            return Err(anyhow::anyhow!(
                "mosaic: tile '{}' source_input_id must be 1..=64 characters",
                tile.id
            ));
        }
    }

    // Hand the geometry to the renderer's own validator. Liveness is
    // irrelevant to a geometric check, so every tile is built assigned — the
    // shape is what is being checked, not the routing.
    let layout = MosaicLayout {
        canvas: Canvas::new(cfg.width, cfg.height),
        tiles: cfg
            .tiles
            .iter()
            .map(|t| Tile {
                id: t.id.clone(),
                rect: TileRect::new(t.x, t.y, t.width, t.height),
                z: t.z,
                source_input_id: t.source_input_id.clone(),
                liveness: TileLiveness::assigned(),
            })
            .collect(),
    };
    layout
        .validate()
        .map_err(|e| anyhow::anyhow!("mosaic: {e}"))?;

    Ok(())
}

/// Validate a synthetic test-pattern input. All fields have sensible
/// defaults; this is the sanity-bound check.
fn validate_test_pattern_input(c: &crate::config::models::TestPatternInputConfig) -> Result<()> {
    if c.width < 64 || c.width > 7680 || !c.width.is_multiple_of(2) {
        return Err(anyhow::anyhow!(
            "test-pattern: width must be an even number in 64..=7680 (got {})", c.width
        ));
    }
    if c.height < 64 || c.height > 4320 || !c.height.is_multiple_of(2) {
        return Err(anyhow::anyhow!(
            "test-pattern: height must be an even number in 64..=4320 (got {})", c.height
        ));
    }
    if c.fps < 1 || c.fps > 60 {
        return Err(anyhow::anyhow!(
            "test-pattern: fps must be in 1..=60 (got {})", c.fps
        ));
    }
    if c.video_bitrate_kbps < 100 || c.video_bitrate_kbps > 200_000 {
        return Err(anyhow::anyhow!(
            "test-pattern: video_bitrate_kbps must be in 100..=200000 (got {})",
            c.video_bitrate_kbps
        ));
    }
    if c.audio_enabled {
        if c.tone_hz < 50.0 || c.tone_hz > 8000.0 {
            return Err(anyhow::anyhow!(
                "test-pattern: tone_hz must be in 50..=8000 (got {})", c.tone_hz
            ));
        }
        if c.tone_dbfs < -60.0 || c.tone_dbfs > 0.0 {
            return Err(anyhow::anyhow!(
                "test-pattern: tone_dbfs must be in -60..=0 (got {})", c.tone_dbfs
            ));
        }
    }
    if c.av_sync_marker && !c.audio_enabled {
        return Err(anyhow::anyhow!(
            "test-pattern: av_sync_marker requires audio_enabled = true (a silent flash has no audio reference to align against)"
        ));
    }
    if let Some(id) = c.screen_id.as_ref() {
        let n = id.chars().count();
        if n > 32 {
            return Err(anyhow::anyhow!(
                "test-pattern: screen_id must be at most 32 characters (got {n})"
            ));
        }
    }
    // AAC-native channel configs only — the fdk-aac encoder maps these to
    // MODE_1 / MODE_2 / MODE_1_2_2_1 (5.1) / MODE_7_1_BACK (7.1). 7 has no
    // AAC channel mode, so it's rejected here rather than failing at open.
    if !matches!(c.audio_channels, 1 | 2 | 6 | 8) {
        return Err(anyhow::anyhow!(
            "test-pattern: audio_channels must be one of 1, 2, 6, 8 (got {})",
            c.audio_channels
        ));
    }
    // Datagram packetization: how many 188-byte TS packets ride in each
    // emitted RtpPacket. 7 × 188 = 1316 B is the default (SRT payload size,
    // internet-safe MTU); 348 × 188 = 65 424 B is the largest that fits a
    // single UDP datagram (65 507 B max payload).
    if c.ts_packets_per_datagram < 1 || c.ts_packets_per_datagram > 348 {
        return Err(anyhow::anyhow!(
            "test-pattern: ts_packets_per_datagram must be in 1..=348 (each unit is one 188-byte TS packet; 7 × 188 = 1316 B is the default/SRT size, 348 × 188 = 65424 B is the max that fits a single UDP datagram; got {})",
            c.ts_packets_per_datagram
        ));
    }
    validate_input_transcode_group_a(
        c.audio_encode.as_ref(),
        c.transcode.as_ref(),
        c.video_encode.as_ref(),
        "Test-pattern input",
    )?;
    Ok(())
}

/// Validate a media-player input. Each source's `name` must be a valid
/// media-library filename (no path components, no traversal, length cap),
/// and the kind-specific bounds are sanity-checked. The actual file
/// existence check is deferred to input start so the runtime can emit a
/// clear error the manager surfaces, rather than blocking config save.
fn validate_media_player_input(c: &crate::config::models::MediaPlayerInputConfig) -> Result<()> {
    use crate::config::models::MediaPlayerSource;
    if c.sources.is_empty() {
        bail!("media-player input: at least one source is required");
    }
    if c.sources.len() > 256 {
        bail!(
            "media-player input: at most 256 sources per playlist (got {})",
            c.sources.len()
        );
    }
    for (i, src) in c.sources.iter().enumerate() {
        match src {
            MediaPlayerSource::Ts { name, .. }
            | MediaPlayerSource::Mp4 { name }
            | MediaPlayerSource::Image { name, .. } => {
                validate_media_filename(name, &format!("media-player input sources[{i}].name"))?;
            }
        }
        if let MediaPlayerSource::Ts { program_number: Some(n), .. } = src
            && *n == 0 {
                bail!(
                    "media-player input sources[{i}]: program_number must be > 0 (program 0 is reserved for the NIT)"
                );
            }
        if let MediaPlayerSource::Image { fps, bitrate_kbps, duration_secs, .. } = src {
            if *fps == 0 || *fps > 60 {
                bail!(
                    "media-player input sources[{i}]: image fps must be in 1..=60 (got {})",
                    fps
                );
            }
            if *bitrate_kbps < 50 || *bitrate_kbps > 50_000 {
                bail!(
                    "media-player input sources[{i}]: image bitrate_kbps must be in 50..=50000 (got {})",
                    bitrate_kbps
                );
            }
            if let Some(d) = duration_secs
                && (*d == 0 || *d > 86_400) {
                    bail!(
                        "media-player input sources[{i}]: image duration_secs must be in 1..=86400 (got {})",
                        d
                    );
                }
        }
    }
    validate_input_transcode_group_a(
        c.audio_encode.as_ref(),
        c.transcode.as_ref(),
        c.video_encode.as_ref(),
        "Media-player input",
    )?;
    if let Some(bps) = c.paced_bitrate_bps
        && !(100_000..=200_000_000).contains(&bps) {
            bail!(
                "media-player input: paced_bitrate_bps must be in 100000..=200000000 (got {bps})"
            );
        }
    // Datagram packetization: how many 188-byte TS packets ride in each
    // published RtpPacket. 7 × 188 = 1316 B is the default (SRT payload size,
    // internet-safe MTU); 348 × 188 = 65 424 B is the largest that fits a
    // single UDP datagram (65 507 B max payload).
    if c.ts_packets_per_datagram < 1 || c.ts_packets_per_datagram > 348 {
        bail!(
            "media-player input: ts_packets_per_datagram must be in 1..=348 (each unit is one 188-byte TS packet; 7 × 188 = 1316 B is the default/SRT size, 348 × 188 = 65424 B is the max that fits a single UDP datagram; got {})",
            c.ts_packets_per_datagram
        );
    }
    Ok(())
}

/// Strict filename validator for media-library entries. Rejects path
/// separators, parent-directory traversal, leading dots, control chars,
/// and over-length names. The character set is intentionally narrow —
/// alphanumeric plus `._- ` — so cross-platform pickers and shells never
/// have to escape anything.
pub(crate) fn validate_media_filename(name: &str, label: &str) -> Result<()> {
    if name.is_empty() {
        bail!("{label}: filename must not be empty");
    }
    if name.len() > 255 {
        bail!("{label}: filename must be at most 255 characters (got {})", name.len());
    }
    if name.starts_with('.') {
        bail!("{label}: filename must not start with '.'");
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        bail!("{label}: filename must not contain path separators");
    }
    if name == "." || name == ".." || name.contains("..") {
        bail!("{label}: filename must not contain '..'");
    }
    for ch in name.chars() {
        let ok = ch.is_ascii_alphanumeric()
            || ch == '.'
            || ch == '_'
            || ch == '-'
            || ch == ' ';
        if !ok {
            bail!(
                "{label}: filename may only contain ASCII alphanumerics and '._- ' (got '{ch}')"
            );
        }
    }
    Ok(())
}

/// Validate a bonded input config. Checks path IDs unique, path
/// count ≥ 1, role semantics consistent with receiver side, and
/// that each path has the addresses required for its role.
fn validate_bonded_input(c: &crate::config::models::BondedInputConfig) -> Result<()> {
    if c.paths.is_empty() {
        return Err(anyhow::anyhow!("bonded input: at least one path required"));
    }
    let mut ids = std::collections::HashSet::new();
    for p in &c.paths {
        if !ids.insert(p.id) {
            return Err(anyhow::anyhow!(
                "bonded input: duplicate path id {}",
                p.id
            ));
        }
        validate_bond_path_transport(&p.transport, /* sender_mode */ false, &p.name)?;
        validate_bond_path_common(p, "bonded input")?;
        // Fail-closed: a relayed leg must carry exactly one encryption layer.
        // `is_some()` mirrors the runtime conditional-AEAD decision in
        // `engine::input_bonded::prepare_relay_leg`.
        validate_relay_leg_encryption(
            c.encryption_key.is_some(),
            &p.transport,
            "bonded input",
            &p.name,
        )?;
    }
    if let Some(ms) = c.hold_ms
        && !(10..=30_000).contains(&ms) {
            return Err(anyhow::anyhow!(
                "bonded input hold_ms must be in [10, 30000], got {ms}"
            ));
        }
    if let Some(ms) = c.hold_max_ms {
        if !(10..=30_000).contains(&ms) {
            return Err(anyhow::anyhow!(
                "bonded input hold_max_ms must be in [10, 30000], got {ms}"
            ));
        }
        let floor = c.hold_ms.unwrap_or(500);
        if ms < floor {
            return Err(anyhow::anyhow!(
                "bonded input hold_max_ms ({ms}) must be >= hold_ms ({floor})"
            ));
        }
    }
    if let Some(ms) = c.max_bonding_latency_ms {
        if !(50..=5000).contains(&ms) {
            return Err(anyhow::anyhow!(
                "bonded input max_bonding_latency_ms must be in [50, 5000], got {ms}"
            ));
        }
        // The budget is the equalization ceiling; it must sit above the jitter
        // floor (hold_ms) or alignment would clamp below the floor and the
        // adaptive servo's relationship breaks.
        let floor = c.hold_ms.unwrap_or(500);
        if ms < floor {
            return Err(anyhow::anyhow!(
                "bonded input max_bonding_latency_ms ({ms}) must be >= hold_ms ({floor})"
            ));
        }
    }
    if let Some(ms) = c.ingress_dejitter_ms
        && ms != 0 && !(20..=2000).contains(&ms) {
            return Err(anyhow::anyhow!(
                "bonded input ingress_dejitter_ms must be 0 or in [20, 2000], got {ms}"
            ));
        }
    validate_bond_encryption_key(&c.encryption_key, "bonded input")?;
    validate_bond_fec(&c.fec, "bonded input")?;
    validate_bond_fec_exclusive(&c.fec, &c.paths, "bonded input")?;
    Ok(())
}

/// True when `a` and `b` share the same subnet at `prefix` length.
fn same_subnet(a: std::net::IpAddr, b: std::net::IpAddr, prefix: u8) -> bool {
    match (a, b) {
        (std::net::IpAddr::V4(a), std::net::IpAddr::V4(b)) => {
            if prefix == 0 {
                return true;
            }
            if prefix > 32 {
                return false;
            }
            let mask = if prefix == 32 {
                u32::MAX
            } else {
                !(u32::MAX >> prefix)
            };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (std::net::IpAddr::V6(a), std::net::IpAddr::V6(b)) => {
            if prefix == 0 {
                return true;
            }
            if prefix > 128 {
                return false;
            }
            let mask = if prefix == 128 {
                u128::MAX
            } else {
                !(u128::MAX >> prefix)
            };
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
}

/// Shared path-transport validation for bonded input/output.
fn validate_bond_path_transport(
    t: &crate::config::models::BondPathTransportConfig,
    sender_mode: bool,
    path_name: &str,
) -> Result<()> {
    use crate::config::models::{BondPathTransportConfig, BondRistRole};
    match t {
        BondPathTransportConfig::Relay {
            tunnel_id,
            relay_addrs,
            tunnel_bind_secret,
            tunnel_encryption_key,
            interface,
            source,
            gateway,
        } => {
            // Carrier tunnel id must be a valid UUID — the relay pairs the
            // ingress + egress halves by it (the manager FK stamps both ends).
            uuid::Uuid::parse_str(tunnel_id.trim()).map_err(|e| {
                anyhow::anyhow!(
                    "bonded relay path '{path_name}': invalid tunnel_id '{tunnel_id}': {e}"
                )
            })?;
            if relay_addrs.is_empty() {
                return Err(anyhow::anyhow!(
                    "bonded relay path '{path_name}': at least one relay address required"
                ));
            }
            let mut seen = std::collections::HashSet::new();
            for (idx, addr) in relay_addrs.iter().enumerate() {
                validate_dialable_host_port(
                    addr,
                    &format!("bonded relay path '{path_name}' relay_addrs[{idx}]"),
                )?;
                if !seen.insert(addr.as_str()) {
                    return Err(anyhow::anyhow!(
                        "bonded relay path '{path_name}': duplicate relay address '{addr}'"
                    ));
                }
            }
            // Optional 64-hex secrets/keys. The bond-vs-tunnel single-layer
            // invariant is cross-checked against the bond's encryption_key in
            // `validate_relay_leg_encryption` (it needs both sides of the
            // choice); here we only check structural form.
            if let Some(secret) = tunnel_bind_secret {
                let s = secret.trim();
                if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(anyhow::anyhow!(
                        "bonded relay path '{path_name}': tunnel_bind_secret must be 64 hex chars (32 bytes)"
                    ));
                }
            }
            if let Some(key) = tunnel_encryption_key {
                let k = key.trim();
                if k.len() != 64 || !k.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(anyhow::anyhow!(
                        "bonded relay path '{path_name}': tunnel_encryption_key must be 64 hex chars (32 bytes)"
                    ));
                }
            }
            if let Some(iface) = interface {
                if iface.is_empty() || iface.len() > 15 {
                    return Err(anyhow::anyhow!(
                        "bonded relay path '{path_name}' interface name must be 1..=15 chars"
                    ));
                }
                if iface.contains('\0') {
                    return Err(anyhow::anyhow!(
                        "bonded relay path '{path_name}' interface must not contain NUL"
                    ));
                }
            }
            // Gateway mode is valid on BOTH sides — both ends of a relay leg
            // dial OUT to the relay, so each can pin its own egress uplink (a
            // plain UDP leg restricts gateway to the sender). Requires
            // source + interface, same family, gateway inside the source subnet.
            let _ = sender_mode;
            if let Some(gw) = gateway {
                let gw_ip: std::net::IpAddr = gw.parse().map_err(|_| {
                    anyhow::anyhow!("bonded relay path '{path_name}': invalid gateway IP '{gw}'")
                })?;
                let src = source.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "bonded relay path '{path_name}': `gateway` mode requires `source` \
                         (the box's address in the gateway's subnet, e.g. 192.168.10.2/24)"
                    )
                })?;
                let src_net = crate::engine::bond_routing::SourceNet::parse(src)
                    .map_err(|e| anyhow::anyhow!("bonded relay path '{path_name}': {e}"))?;
                if src_net.addr.is_ipv4() != gw_ip.is_ipv4() {
                    return Err(anyhow::anyhow!(
                        "bonded relay path '{path_name}': gateway and source must be the same IP family"
                    ));
                }
                if !same_subnet(src_net.addr, gw_ip, src_net.prefix) {
                    return Err(anyhow::anyhow!(
                        "bonded relay path '{path_name}': gateway {gw} is not inside the source \
                         subnet {src}/{} — it would be unreachable",
                        src_net.prefix
                    ));
                }
                if interface.is_none() {
                    return Err(anyhow::anyhow!(
                        "bonded relay path '{path_name}': `gateway` mode requires `interface` \
                         (the NIC the relay is reachable on)"
                    ));
                }
            } else if source.is_some() {
                return Err(anyhow::anyhow!(
                    "bonded relay path '{path_name}': `source` is only meaningful with `gateway`"
                ));
            }
        }
        BondPathTransportConfig::Udp {
            bind,
            remote,
            interface,
            gateway,
            source,
        } => {
            if let Some(r) = remote {
                // Dial-out destination: accept an IP literal OR a DNS
                // hostname (resolved at dial time by parse_sockaddr). A
                // strict SocketAddr parse here would reject `host:port`.
                validate_dialable_host_port(r, "bonded UDP path remote")?;
            }
            if let Some(iface) = interface {
                // IFNAMSIZ is 16 on Linux (15 chars + NUL). Keep this
                // the portable limit so configs validate the same on
                // every platform.
                if iface.is_empty() || iface.len() > 15 {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}' interface name must be 1..=15 chars"
                    ));
                }
                if iface.contains('\0') {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}' interface must not contain NUL"
                    ));
                }
            }

            // ── Gateway mode (sender side only) ──────────────────────
            if let Some(gw) = gateway {
                if !sender_mode {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}': `gateway` is only valid on a bonded \
                         output (sender) — the receiver's return path uses the host default route"
                    ));
                }
                let gw_ip: std::net::IpAddr = gw.parse().map_err(|_| {
                    anyhow::anyhow!("bonded UDP path '{path_name}': invalid gateway IP '{gw}'")
                })?;
                let src = source.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "bonded UDP path '{path_name}': `gateway` mode requires `source` \
                         (the box's address in the gateway's subnet, e.g. 192.168.10.2/24)"
                    )
                })?;
                let src_net = crate::engine::bond_routing::SourceNet::parse(src)
                    .map_err(|e| anyhow::anyhow!("bonded UDP path '{path_name}': {e}"))?;
                if src_net.addr.is_ipv4() != gw_ip.is_ipv4() {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}': gateway and source must be the same IP family"
                    ));
                }
                if !same_subnet(src_net.addr, gw_ip, src_net.prefix) {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}': gateway {gw} is not inside the source \
                         subnet {src}/{} — it would be unreachable",
                        src_net.prefix
                    ));
                }
                if interface.is_none() {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}': `gateway` mode requires `interface` \
                         (the NIC the routers are reachable on)"
                    ));
                }
                // `bind` is derived from `source` in gateway mode.
            } else {
                // ── Interface / plain mode ──────────────────────────
                if source.is_some() {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}': `source` is only meaningful with `gateway`"
                    ));
                }
                if let Some(b) = bind {
                    validate_socket_addr(b, "bonded UDP path bind")?;
                }
                if sender_mode && remote.is_none() && bind.is_none() {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}' (sender) requires at least remote or bind"
                    ));
                }
                if !sender_mode && bind.is_none() {
                    return Err(anyhow::anyhow!(
                        "bonded UDP path '{path_name}' (receiver) requires bind"
                    ));
                }
            }
        }
        BondPathTransportConfig::Rist {
            role,
            remote,
            local_bind,
            buffer_ms,
        } => {
            let expected_role = if sender_mode {
                BondRistRole::Sender
            } else {
                BondRistRole::Receiver
            };
            if *role != expected_role {
                return Err(anyhow::anyhow!(
                    "bonded RIST path '{path_name}' role mismatch: side is {} but role is {}",
                    if sender_mode { "output/sender" } else { "input/receiver" },
                    match role {
                        BondRistRole::Sender => "sender",
                        BondRistRole::Receiver => "receiver",
                    }
                ));
            }
            match role {
                BondRistRole::Sender => {
                    let r = remote.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("bonded RIST path '{path_name}' sender role requires remote")
                    })?;
                    // Dial-out destination: accept an IP literal OR a DNS
                    // hostname (resolved at dial time). See UDP remote above.
                    validate_dialable_host_port(r, "bonded RIST path remote")?;
                }
                BondRistRole::Receiver => {
                    let b = local_bind.as_ref().ok_or_else(|| {
                        anyhow::anyhow!(
                            "bonded RIST path '{path_name}' receiver role requires local_bind"
                        )
                    })?;
                    validate_socket_addr(b, "bonded RIST path local_bind")?;
                }
            }
            if let Some(ms) = buffer_ms
                && !(50..=30_000).contains(ms) {
                    return Err(anyhow::anyhow!(
                        "bonded RIST path '{path_name}' buffer_ms must be in [50, 30000]"
                    ));
                }
        }
        BondPathTransportConfig::Quic {
            role,
            addr,
            server_name,
            tls,
            bind,
            interface,
        } => {
            // `role` is auto-derived from the side (output → client, input →
            // server) and overridden at build time, so we don't reject a
            // mismatching or absent role; the side is authoritative. The
            // client-only checks below key off `sender_mode`, not the field.
            let _ = role;
            // QUIC `addr` is the client dial-out on the sender (output) side but
            // the server *bind* on the receiver (input) side. Only the dial-out
            // may be a DNS hostname; the bind must still allow the unspecified
            // all-interfaces address (0.0.0.0 / [::]) that
            // validate_dialable_host_port rejects.
            if sender_mode {
                validate_dialable_host_port(addr, "bonded QUIC path addr")?;
            } else {
                validate_socket_addr(addr, "bonded QUIC path addr")?;
            }
            if sender_mode && server_name.is_empty() {
                return Err(anyhow::anyhow!(
                    "bonded QUIC client (output) path '{path_name}' requires server_name"
                ));
            }
            // Per-leg source bind is client-only (the server binds `addr`).
            if let Some(b) = bind {
                if !sender_mode {
                    return Err(anyhow::anyhow!(
                        "bonded QUIC path '{path_name}': `bind` is client-only — only a bonded \
                         output (sender/client) leg pins a source bind (the server binds `addr`)"
                    ));
                }
                validate_socket_addr(b, "bonded QUIC path bind")?;
            }
            if let Some(iface) = interface
                && (iface.is_empty() || iface.len() > 64) {
                    return Err(anyhow::anyhow!(
                        "bonded QUIC path '{path_name}': interface name must be 1..=64 chars"
                    ));
                }
            validate_bond_tls(tls, path_name)?;
        }
    }
    Ok(())
}

/// Extract the local UDP port a bonded leg binds, so the port-conflict
/// check can spot a bonded path colliding with other services (e.g. a
/// co-located egress tunnel). Returns `None` only for legs that don't pin
/// a port (the ephemeral cases — `register` itself also skips `:0`).
///
/// Every leg type binds a real OS socket on the side it's used: UDP binds
/// `bind` (sender-side optional/ephemeral), RIST binds `local_bind` on both
/// the sender (optional source) and receiver (required) side, and QUIC binds
/// its source `bind` as a client (sender) or `addr` as a server (receiver).
/// All of those are registered when pinned — a pinned sender-side source port
/// that collides is otherwise only discovered at runtime as a bind failure.
///
/// `sender_mode` is the leg's side (true on a bonded output). It is
/// authoritative for QUIC because the QUIC `role` field is auto-derived
/// from the side now — a receiver-side (input) QUIC leg is the server and
/// binds `addr`, regardless of any value the field still carries.
fn bond_path_bind_addr(
    t: &crate::config::models::BondPathTransportConfig,
    sender_mode: bool,
) -> Option<String> {
    use crate::config::models::BondPathTransportConfig;
    match t {
        BondPathTransportConfig::Udp { bind, .. } => bind.clone(),
        // A relay leg's bridge binds an ephemeral (or source-pinned, port 0)
        // socket to DIAL the relay — there is no fixed local listen port that
        // could collide with another managed entity, so nothing to register.
        BondPathTransportConfig::Relay { .. } => None,
        // RIST binds `local_bind` on both sides (required receiver, optional
        // sender source). Register whichever is pinned.
        BondPathTransportConfig::Rist { local_bind, .. } => local_bind.clone(),
        // QUIC server (receiver) binds `addr`; QUIC client (sender) binds its
        // optional source `bind` (usually ephemeral, occasionally pinned).
        BondPathTransportConfig::Quic { addr, bind, .. } => {
            if sender_mode {
                bind.clone()
            } else {
                Some(addr.clone())
            }
        }
    }
}

fn validate_bond_tls(
    tls: &crate::config::models::BondQuicTls,
    path_name: &str,
) -> Result<()> {
    use crate::config::models::BondQuicTls;
    match tls {
        BondQuicTls::SelfSigned => Ok(()),
        BondQuicTls::Pem {
            cert_chain_path,
            private_key_path,
            ..
        } => {
            if cert_chain_path.is_empty() {
                return Err(anyhow::anyhow!(
                    "bonded QUIC path '{path_name}' TLS pem requires cert_chain_path"
                ));
            }
            if private_key_path.is_empty() {
                return Err(anyhow::anyhow!(
                    "bonded QUIC path '{path_name}' TLS pem requires private_key_path"
                ));
            }
            Ok(())
        }
    }
}

/// SMPTE ST 2110 audio profile selector — controls per-format validation
/// rules (e.g., -31 only permits 24-bit AES3 sub-frames).
#[derive(Debug, Clone, Copy)]
enum St2110Profile {
    /// ST 2110-30 — linear PCM, 16 or 24 bit
    Pcm,
    /// ST 2110-31 — AES3 transparent, always 24 bit
    Aes3,
}

impl St2110Profile {
    fn label(self) -> &'static str {
        match self {
            St2110Profile::Pcm => "ST 2110-30",
            St2110Profile::Aes3 => "ST 2110-31",
        }
    }
}

fn validate_st2110_audio_input(c: &St2110AudioInputConfig, profile: St2110Profile) -> Result<()> {
    let label = profile.label();
    validate_socket_addr(&c.bind_addr, &format!("{label} input bind_addr"))?;
    if let Some(ref iface) = c.interface_addr {
        validate_ip_addr(iface, &format!("{label} input interface_addr"))?;
    }
    validate_ssm_source(&c.bind_addr, c.source_addr.as_deref(), &format!("{label} input"))?;
    validate_st2110_audio_params(profile, c.sample_rate, c.bit_depth, c.channels, c.packet_time_us, &format!("{label} input"))?;
    validate_rtp_payload_type(c.payload_type, &format!("{label} input"))?;
    validate_clock_domain(c.clock_domain, &format!("{label} input"))?;
    if let Some(ref sources) = c.allowed_sources {
        for s in sources {
            validate_ip_addr(s, &format!("{label} input allowed_sources"))?;
        }
    }
    if let Some(rate) = c.max_bitrate_mbps {
        if rate <= 0.0 {
            bail!("{label} input max_bitrate_mbps must be positive, got {rate}");
        }
        if rate > 10_000.0 {
            bail!("{label} input max_bitrate_mbps must be at most 10000 (10 Gbps), got {rate}");
        }
    }
    if let Some(ref red) = c.redundancy {
        validate_red_blue_bind(red, &c.bind_addr, &format!("{label} input redundancy"))?;
    }

    // Transcode / audio_encode on PCM inputs.
    //
    // ST 2110-31 (AES3-transparent): both are rejected. The payload carries
    // SMPTE 337M sub-frames (possibly Dolby E); running it through a linear
    // PCM transcoder or decoder would silently destroy metadata. This matches
    // the existing output-side exclusion.
    //
    // ST 2110-30 (linear PCM): the input-shape is known at config time, so
    // `transcode` uses the eager validator. `audio_encode` is valid but changes
    // the flow's broadcast-channel shape (PCM-RTP → audio-only TS) — the
    // flow-level check in `validate_config` rejects incompatible outputs on
    // the same flow.
    match profile {
        St2110Profile::Aes3 => {
            if c.transcode.is_some() {
                bail!(
                    "{label} input: transcode is not supported on AES3-transparent inputs — \
                     the payload carries SMPTE 337M sub-frames that a linear-PCM transcoder \
                     would corrupt",
                );
            }
            // ST 2110-31 only accepts `audio_encode.codec = "s302m"`, which
            // re-packetises AES3 bytes into a SMPTE 302M private PES with
            // no decode step (bit-for-bit preservation of 337M sub-frames).
            if let Some(ref ae) = c.audio_encode {
                reject_ts_signalling(
                    ae,
                    &format!("{label} input"),
                    "an AES3 input's MPEG-TS is built by the shared muxer (SMPTE 302M, \
                     not AC-3)",
                )?;
                validate_audio_encode(
                    ae,
                    AES3_INPUT_AUDIO_CODECS,
                    &format!("{label} input"),
                )?;
            }
        }
        St2110Profile::Pcm => {
            if let Some(ref tj) = c.transcode {
                validate_transcode_block(
                    tj,
                    c.sample_rate,
                    c.bit_depth,
                    c.channels,
                    &format!("{label} input transcode"),
                )?;
            }
            if let Some(ref ae) = c.audio_encode {
                validate_audio_encode(
                    ae,
                    PCM_INPUT_AUDIO_CODECS,
                    &format!("{label} input"),
                )?;
                reject_ts_signalling(
                    ae,
                    &format!("{label} input"),
                    "a PCM input's MPEG-TS is built by the shared muxer",
                )?;
            }
        }
    }

    Ok(())
}

fn validate_st2110_audio_output(
    c: &St2110AudioOutputConfig,
    profile: St2110Profile,
    upstream_audio: Option<(u32, u8, u8)>,
) -> Result<()> {
    let label = profile.label();
    validate_id(&c.id, &format!("{label} output"))?;
    validate_name(&c.name, &format!("{label} output"))?;
    validate_socket_addr(&c.dest_addr, &format!("{label} output dest_addr"))?;
    if let Some(ref bind) = c.bind_addr {
        validate_socket_addr(bind, &format!("{label} output bind_addr"))?;
    }
    if let Some(ref iface) = c.interface_addr {
        validate_ip_addr(iface, &format!("{label} output interface_addr"))?;
    }
    validate_st2110_audio_params(profile, c.sample_rate, c.bit_depth, c.channels, c.packet_time_us, &format!("{label} output '{}'", c.id))?;
    validate_rtp_payload_type(c.payload_type, &format!("{label} output '{}'", c.id))?;
    validate_clock_domain(c.clock_domain, &format!("{label} output '{}'", c.id))?;
    if c.dscp > 63 {
        bail!("{label} output '{}': DSCP must be 0-63, got {}", c.id, c.dscp);
    }
    if let Some(ref red) = c.redundancy {
        validate_red_blue_bind(red, &c.dest_addr, &format!("{label} output '{}' redundancy", c.id))?;
    }
    if let Some(ref tj) = c.transcode {
        // When the parent flow's upstream audio shape is known, validate
        // channel-map presets against the *real* upstream channel count.
        // When the upstream isn't known (standalone output validation, or
        // upstream is non-audio like RTMP/RTSP feeding the audio_decode
        // bridge), fall back to the deferred validator: range checks only,
        // skip the input-shape-dependent preset/matrix checks. Those run
        // again at flow-resolution time when the upstream is bound.
        if let Some((in_sr, in_bd, in_ch)) = upstream_audio {
            validate_transcode_block(
                tj,
                in_sr,
                in_bd,
                in_ch,
                &format!("{label} output '{}' transcode", c.id),
            )?;
        } else {
            validate_transcode_block_deferred(
                tj,
                &format!("{label} output '{}' transcode", c.id),
            )?;
        }
    }
    if let Some(idx) = c.audio_track_index
        && idx > 15 {
            bail!(
                "{label} output '{}': audio_track_index must be 0-15, got {}",
                c.id,
                idx
            );
        }
    Ok(())
}

/// Validate a JSON `transcode` block. Range checks for every field plus the
/// preset/matrix consistency rules. Used by audio output validators.
pub(crate) fn validate_transcode_block(
    tj: &crate::engine::audio_transcode::TranscodeJson,
    in_sample_rate: u32,
    in_bit_depth: u8,
    in_channels: u8,
    context: &str,
) -> Result<()> {
    if let Some(sr) = tj.sample_rate
        && !matches!(sr, 32_000 | 44_100 | 48_000 | 88_200 | 96_000) {
            bail!(
                "{context}.sample_rate must be one of 32000, 44100, 48000, 88200, 96000, got {sr}"
            );
        }
    if let Some(bd) = tj.bit_depth
        && !matches!(bd, 16 | 20 | 24) {
            bail!("{context}.bit_depth must be 16, 20, or 24, got {bd}");
        }
    if let Some(ch) = tj.channels
        && (ch == 0 || ch > 16) {
            bail!("{context}.channels must be 1..=16, got {ch}");
        }
    if let Some(pt) = tj.packet_time_us
        && !matches!(pt, 125 | 250 | 333 | 500 | 1_000 | 4_000) {
            bail!(
                "{context}.packet_time_us must be one of 125, 250, 333, 500, 1000, 4000, got {pt}"
            );
        }
    if let Some(pt) = tj.payload_type
        && !(96..=127).contains(&pt) {
            bail!("{context}.payload_type must be in dynamic range 96-127, got {pt}");
        }
    {
        let sources = [
            tj.channel_map.is_some(),
            tj.channel_map_with_gain.is_some(),
            tj.channel_map_preset.is_some(),
        ];
        if sources.iter().filter(|&&v| v).count() > 1 {
            bail!(
                "{context}: channel_map, channel_map_with_gain, and channel_map_preset \
                 are mutually exclusive — specify at most one"
            );
        }
    }
    // Validate channel_map_with_gain entries.
    if let Some(ref map) = tj.channel_map_with_gain {
        if let Some(ch) = tj.channels
            && map.len() != ch as usize {
                bail!(
                    "{context}: channel_map_with_gain has {} rows but channels is {}",
                    map.len(),
                    ch
                );
            }
        for (row_idx, row) in map.iter().enumerate() {
            for (col_idx, pair) in row.iter().enumerate() {
                let ch_idx = pair[0];
                let gain = pair[1];
                if ch_idx < 0.0 || ch_idx != ch_idx.floor() {
                    bail!(
                        "{context}: channel_map_with_gain[{row_idx}][{col_idx}][0] must be \
                         a non-negative integer channel index, got {ch_idx}"
                    );
                }
                if ch_idx as u8 >= in_channels {
                    bail!(
                        "{context}: channel_map_with_gain[{row_idx}][{col_idx}] references \
                         input channel {} but input has only {in_channels} channels",
                        ch_idx as u8
                    );
                }
                if gain < 0.0 {
                    bail!(
                        "{context}: channel_map_with_gain[{row_idx}][{col_idx}][1] gain must \
                         be non-negative, got {gain}"
                    );
                }
                if gain > 10.0 {
                    bail!(
                        "{context}: channel_map_with_gain[{row_idx}][{col_idx}][1] gain must \
                         be at most 10.0 (+20 dB), got {gain}"
                    );
                }
            }
        }
    }
    // Structural cross-checks via the resolver — this catches matrix-shape /
    // out-of-bounds / unknown-preset errors with one consistent code path.
    let in_bd = match in_bit_depth {
        16 => crate::engine::audio_transcode::BitDepth::L16,
        20 => crate::engine::audio_transcode::BitDepth::L20,
        24 => crate::engine::audio_transcode::BitDepth::L24,
        other => bail!("{context}: input bit_depth {other} not supported"),
    };
    crate::engine::audio_transcode::resolve_transcode(
        tj,
        crate::engine::audio_transcode::InputFormat {
            sample_rate: in_sample_rate,
            bit_depth: in_bd,
            channels: in_channels,
        },
    )
    .map_err(|e| anyhow::anyhow!("{context}: {e}"))?;
    Ok(())
}

/// Validate a JSON `transcode` block without knowing the upstream input
/// format. Used on TS / RTMP / HLS / WebRTC outputs where the audio arrives
/// AAC-encoded inside the transport stream — the actual input rate and
/// channel count are reported by the decoder at runtime, so input-relative
/// checks (preset channel-count match, matrix index range) are deferred.
/// All range, enum, and mutual-exclusion checks still run here.
pub(crate) fn validate_transcode_block_deferred(
    tj: &crate::engine::audio_transcode::TranscodeJson,
    context: &str,
) -> Result<()> {
    if let Some(sr) = tj.sample_rate
        && !matches!(sr, 32_000 | 44_100 | 48_000 | 88_200 | 96_000) {
            bail!(
                "{context}.sample_rate must be one of 32000, 44100, 48000, 88200, 96000, got {sr}"
            );
        }
    if let Some(bd) = tj.bit_depth
        && !matches!(bd, 16 | 20 | 24) {
            bail!("{context}.bit_depth must be 16, 20, or 24, got {bd}");
        }
    if let Some(ch) = tj.channels
        && (ch == 0 || ch > 16) {
            bail!("{context}.channels must be 1..=16, got {ch}");
        }
    if let Some(pt) = tj.packet_time_us
        && !matches!(pt, 125 | 250 | 333 | 500 | 1_000 | 4_000) {
            bail!(
                "{context}.packet_time_us must be one of 125, 250, 333, 500, 1000, 4000, got {pt}"
            );
        }
    if let Some(pt) = tj.payload_type
        && !(96..=127).contains(&pt) {
            bail!("{context}.payload_type must be in dynamic range 96-127, got {pt}");
        }
    let sources = [
        tj.channel_map.is_some(),
        tj.channel_map_with_gain.is_some(),
        tj.channel_map_preset.is_some(),
    ];
    if sources.iter().filter(|&&v| v).count() > 1 {
        bail!(
            "{context}: channel_map, channel_map_with_gain, and channel_map_preset \
             are mutually exclusive — specify at most one"
        );
    }
    if let Some(ref map) = tj.channel_map
        && let Some(ch) = tj.channels
            && map.len() != ch as usize {
                bail!(
                    "{context}: channel_map has {} rows but channels is {}",
                    map.len(),
                    ch
                );
            }
    if let Some(ref map) = tj.channel_map_with_gain {
        if let Some(ch) = tj.channels
            && map.len() != ch as usize {
                bail!(
                    "{context}: channel_map_with_gain has {} rows but channels is {}",
                    map.len(),
                    ch
                );
            }
        for (row_idx, row) in map.iter().enumerate() {
            for (col_idx, pair) in row.iter().enumerate() {
                let ch_idx = pair[0];
                let gain = pair[1];
                if ch_idx < 0.0 || ch_idx != ch_idx.floor() {
                    bail!(
                        "{context}: channel_map_with_gain[{row_idx}][{col_idx}][0] must be \
                         a non-negative integer channel index, got {ch_idx}"
                    );
                }
                if gain < 0.0 {
                    bail!(
                        "{context}: channel_map_with_gain[{row_idx}][{col_idx}][1] gain must \
                         be non-negative, got {gain}"
                    );
                }
                if gain > 10.0 {
                    bail!(
                        "{context}: channel_map_with_gain[{row_idx}][{col_idx}][1] gain must \
                         be at most 10.0 (+20 dB), got {gain}"
                    );
                }
            }
        }
    }
    // Preset name validity against actual input channel count is deferred to
    // runtime (the preset → matrix resolver checks it there).
    Ok(())
}

fn validate_st2110_ancillary_input(c: &St2110AncillaryInputConfig) -> Result<()> {
    validate_socket_addr(&c.bind_addr, "ST 2110-40 input bind_addr")?;
    if let Some(ref iface) = c.interface_addr {
        validate_ip_addr(iface, "ST 2110-40 input interface_addr")?;
    }
    validate_ssm_source(&c.bind_addr, c.source_addr.as_deref(), "ST 2110-40 input")?;
    validate_rtp_payload_type(c.payload_type, "ST 2110-40 input")?;
    validate_clock_domain(c.clock_domain, "ST 2110-40 input")?;
    if let Some(ref sources) = c.allowed_sources {
        for s in sources {
            validate_ip_addr(s, "ST 2110-40 input allowed_sources")?;
        }
    }
    if let Some(ref red) = c.redundancy {
        validate_red_blue_bind(red, &c.bind_addr, "ST 2110-40 input redundancy")?;
    }
    Ok(())
}

fn validate_st2110_ancillary_output(c: &St2110AncillaryOutputConfig) -> Result<()> {
    validate_id(&c.id, "ST 2110-40 output")?;
    validate_name(&c.name, "ST 2110-40 output")?;
    validate_socket_addr(&c.dest_addr, "ST 2110-40 output dest_addr")?;
    if let Some(ref bind) = c.bind_addr {
        validate_socket_addr(bind, "ST 2110-40 output bind_addr")?;
    }
    if let Some(ref iface) = c.interface_addr {
        validate_ip_addr(iface, "ST 2110-40 output interface_addr")?;
    }
    validate_rtp_payload_type(c.payload_type, &format!("ST 2110-40 output '{}'", c.id))?;
    validate_clock_domain(c.clock_domain, &format!("ST 2110-40 output '{}'", c.id))?;
    if c.dscp > 63 {
        bail!("ST 2110-40 output '{}': DSCP must be 0-63, got {}", c.id, c.dscp);
    }
    if let Some(ref red) = c.redundancy {
        validate_red_blue_bind(red, &c.dest_addr, &format!("ST 2110-40 output '{}' redundancy", c.id))?;
    }
    Ok(())
}

/// Validate `cbr_pad_to_kbps` against the declared encoder bitrates. The
/// padder is meant to inflate the natural transcoded rate up to a stable
/// CBR target, so the target must:
///   - sit within the [MIN, MAX] range exposed by `engine::ts_null_padder`;
///   - exceed the sum of declared `audio_encode.bitrate_kbps` and
///     `video_encode.bitrate_kbps` by at least 5 % so there's actual
///     headroom to inject NULLs (a target equal to or below the encoder
///     budget would never trigger any padding).
fn validate_cbr_pad_to_kbps(
    cbr: Option<u32>,
    audio_kbps: Option<u32>,
    video_kbps: Option<u32>,
    ctx: &str,
) -> Result<()> {
    let Some(target) = cbr else { return Ok(()) };
    use crate::engine::ts_null_padder::{MAX_TARGET_KBPS, MIN_TARGET_KBPS};
    if !(MIN_TARGET_KBPS..=MAX_TARGET_KBPS).contains(&target) {
        bail!(
            "{ctx}: cbr_pad_to_kbps must be {MIN_TARGET_KBPS}..={MAX_TARGET_KBPS}, got {target}"
        );
    }
    let declared = audio_kbps.unwrap_or(0).saturating_add(video_kbps.unwrap_or(0));
    if declared > 0 {
        // 5 % headroom: target must be ≥ declared × 1.05 (rounded up).
        let min_target = declared.saturating_add((declared / 20).max(1));
        if target < min_target {
            bail!(
                "{ctx}: cbr_pad_to_kbps={target} is too close to the declared encoder \
                 budget ({declared} kbps audio+video); needs ≥ {min_target} (5 % headroom) \
                 to leave room for NULL packets"
            );
        }
    }
    Ok(())
}

fn validate_video_dims(width: u32, height: u32, fps_num: u32, fps_den: u32, ctx: &str) -> Result<()> {
    if !(64..=8192).contains(&width) || !width.is_multiple_of(2) {
        bail!("{ctx}: width must be 64..=8192 and even, got {width}");
    }
    if !(64..=8192).contains(&height) || !height.is_multiple_of(2) {
        bail!("{ctx}: height must be 64..=8192 and even, got {height}");
    }
    if fps_den == 0 {
        bail!("{ctx}: frame_rate_den must be > 0");
    }
    let fps = fps_num as f64 / fps_den as f64;
    if !(1.0..=240.0).contains(&fps) {
        bail!("{ctx}: frame_rate must be between 1 and 240 fps, got {fps:.3}");
    }
    Ok(())
}

fn validate_payload_budget(n: usize, ctx: &str) -> Result<()> {
    if !(512..=8952).contains(&n) {
        bail!("{ctx}: payload_budget must be 512..=8952, got {n}");
    }
    Ok(())
}

fn validate_st2110_video_input(c: &St2110VideoInputConfig) -> Result<()> {
    const LABEL: &str = "ST 2110-20 input";
    validate_socket_addr(&c.bind_addr, &format!("{LABEL} bind_addr"))?;
    if let Some(ref iface) = c.interface_addr {
        validate_ip_addr(iface, &format!("{LABEL} interface_addr"))?;
    }
    validate_ssm_source(&c.bind_addr, c.source_addr.as_deref(), LABEL)?;
    validate_video_dims(c.width, c.height, c.frame_rate_num, c.frame_rate_den, LABEL)?;
    validate_rtp_payload_type(c.payload_type, LABEL)?;
    validate_clock_domain(c.clock_domain, LABEL)?;
    if let Some(ref sources) = c.allowed_sources {
        for s in sources {
            validate_ip_addr(s, &format!("{LABEL} allowed_sources"))?;
        }
        // The -20 ingest path (recvmmsg dedicated thread; see
        // engine::st2110::redblue) does not capture sender addresses
        // and has never enforced this list — unlike the -30/-31/-40
        // audio/data inputs which do. Warn loudly rather than reject:
        // rejecting would break configs that have carried the field
        // harmlessly. Tracked for enforcement via msg_name plumbing.
        if !sources.is_empty() {
            tracing::warn!(
                "SECURITY: {LABEL}: allowed_sources is configured but NOT yet \
                 enforced on ST 2110-20 video inputs — the ingress source \
                 allow-list currently applies to ST 2110-30/-31/-40 and \
                 RTP/rtp_audio inputs only. Use kernel-level SSM \
                 (source_addr) for source pinning on -20 in the meantime."
            );
        }
    }
    if let Some(rate) = c.max_bitrate_mbps
        && (rate <= 0.0 || rate > 100_000.0) {
            bail!("{LABEL}: max_bitrate_mbps must be > 0 and <= 100000, got {rate}");
        }
    if let Some(ref red) = c.redundancy {
        validate_red_blue_bind(red, &c.bind_addr, &format!("{LABEL} redundancy"))?;
    }
    validate_video_encode(&c.video_encode, LABEL)?;
    refuse_interlaced_raw_ingest(&c.video_encode, LABEL)?;
    Ok(())
}

fn validate_st2110_video_output(c: &St2110VideoOutputConfig) -> Result<()> {
    let label = format!("ST 2110-20 output '{}'", c.id);
    validate_id(&c.id, "ST 2110-20 output")?;
    validate_name(&c.name, "ST 2110-20 output")?;
    validate_socket_addr(&c.dest_addr, &format!("{label} dest_addr"))?;
    if let Some(ref bind) = c.bind_addr {
        validate_socket_addr(bind, &format!("{label} bind_addr"))?;
    }
    if let Some(ref iface) = c.interface_addr {
        validate_ip_addr(iface, &format!("{label} interface_addr"))?;
    }
    validate_video_dims(c.width, c.height, c.frame_rate_num, c.frame_rate_den, &label)?;
    validate_rtp_payload_type(c.payload_type, &label)?;
    validate_clock_domain(c.clock_domain, &label)?;
    if c.dscp > 63 {
        bail!("{label}: DSCP must be 0-63, got {}", c.dscp);
    }
    if let Some(ref red) = c.redundancy {
        validate_red_blue_bind(red, &c.dest_addr, &format!("{label} redundancy"))?;
    }
    validate_payload_budget(c.payload_budget, &label)?;
    #[allow(deprecated)]
    if let Some(ref wp) = c.wire_pacing {
        validate_wire_pacing(wp, &label)?;
    }
    Ok(())
}

/// Validate a `WirePacingConfig`. Currently only checks that the
/// profile is a known variant (serde already enforces this) — kept as a
/// dedicated function so future fields (e.g. operator-supplied
/// `qdisc_assumed`, `clock_id_override`) have a single home.
fn validate_wire_pacing(wp: &WirePacingConfig, label: &str) -> Result<()> {
    match wp {
        WirePacingConfig::TxTime { profile: _ } => {
            // No structural fields to validate at present; the
            // capability gate (`wire_pacing_txtime` in
            // `HealthPayload.capabilities`) is what determines whether
            // the host can actually serve this config. Host probe runs
            // at startup in `engine::hardware_probe`.
            let _ = label;
            Ok(())
        }
    }
}

fn validate_st2110_23_input(c: &St2110_23InputConfig) -> Result<()> {
    const LABEL: &str = "ST 2110-23 input";
    if !(2..=16).contains(&c.sub_streams.len()) {
        bail!("{LABEL}: sub_streams must have 2..=16 entries, got {}", c.sub_streams.len());
    }
    for (i, s) in c.sub_streams.iter().enumerate() {
        validate_socket_addr(&s.bind_addr, &format!("{LABEL} sub_streams[{i}] bind_addr"))?;
        if let Some(ref iface) = s.interface_addr {
            validate_ip_addr(iface, &format!("{LABEL} sub_streams[{i}] interface_addr"))?;
        }
        validate_ssm_source(
            &s.bind_addr,
            s.source_addr.as_deref(),
            &format!("{LABEL} sub_streams[{i}]"),
        )?;
        validate_rtp_payload_type(s.payload_type, &format!("{LABEL} sub_streams[{i}]"))?;
        if let Some(ref red) = s.redundancy {
            validate_red_blue_bind(red, &s.bind_addr, &format!("{LABEL} sub_streams[{i}] redundancy"))?;
        }
    }
    validate_video_dims(c.width, c.height, c.frame_rate_num, c.frame_rate_den, LABEL)?;
    validate_clock_domain(c.clock_domain, LABEL)?;
    validate_video_encode(&c.video_encode, LABEL)?;
    refuse_interlaced_raw_ingest(&c.video_encode, LABEL)?;
    Ok(())
}

fn validate_st2110_23_output(c: &St2110_23OutputConfig) -> Result<()> {
    let label = format!("ST 2110-23 output '{}'", c.id);
    validate_id(&c.id, "ST 2110-23 output")?;
    validate_name(&c.name, "ST 2110-23 output")?;
    if !(2..=16).contains(&c.sub_streams.len()) {
        bail!("{label}: sub_streams must have 2..=16 entries, got {}", c.sub_streams.len());
    }
    for (i, s) in c.sub_streams.iter().enumerate() {
        validate_socket_addr(&s.dest_addr, &format!("{label} sub_streams[{i}] dest_addr"))?;
        if let Some(ref bind) = s.bind_addr {
            validate_socket_addr(bind, &format!("{label} sub_streams[{i}] bind_addr"))?;
        }
        if let Some(ref iface) = s.interface_addr {
            validate_ip_addr(iface, &format!("{label} sub_streams[{i}] interface_addr"))?;
        }
        validate_rtp_payload_type(s.payload_type, &format!("{label} sub_streams[{i}]"))?;
        if let Some(ref red) = s.redundancy {
            validate_red_blue_bind(red, &s.dest_addr, &format!("{label} sub_streams[{i}] redundancy"))?;
        }
    }
    validate_video_dims(c.width, c.height, c.frame_rate_num, c.frame_rate_den, &label)?;
    validate_clock_domain(c.clock_domain, &label)?;
    if c.dscp > 63 {
        bail!("{label}: DSCP must be 0-63, got {}", c.dscp);
    }
    validate_payload_budget(c.payload_budget, &label)?;
    #[allow(deprecated)]
    if let Some(ref wp) = c.wire_pacing {
        validate_wire_pacing(wp, &label)?;
    }
    Ok(())
}

/// Validate a generic `rtp_audio` input. Same shape as ST 2110-30 but with
/// a relaxed sample rate set (32k / 44.1k / 48k / 88.2k / 96k) and no
/// PTP / clock_domain requirement.
fn validate_rtp_audio_input(c: &RtpAudioInputConfig) -> Result<()> {
    validate_socket_addr(&c.bind_addr, "rtp_audio input bind_addr")?;
    if let Some(ref iface) = c.interface_addr {
        validate_ip_addr(iface, "rtp_audio input interface_addr")?;
    }
    validate_ssm_source(&c.bind_addr, c.source_addr.as_deref(), "rtp_audio input")?;
    validate_rtp_audio_params(
        c.sample_rate,
        c.bit_depth,
        c.channels,
        c.packet_time_us,
        "rtp_audio input",
    )?;
    validate_rtp_payload_type(c.payload_type, "rtp_audio input")?;
    if let Some(ref sources) = c.allowed_sources {
        for s in sources {
            validate_ip_addr(s, "rtp_audio input allowed_sources")?;
        }
    }
    if let Some(ref red) = c.redundancy {
        validate_red_blue_bind(red, &c.bind_addr, "rtp_audio input redundancy")?;
    }
    if let Some(ref tj) = c.transcode {
        validate_transcode_block(
            tj,
            c.sample_rate,
            c.bit_depth,
            c.channels,
            "rtp_audio input transcode",
        )?;
    }
    if let Some(ref ae) = c.audio_encode {
        validate_audio_encode(ae, PCM_INPUT_AUDIO_CODECS, "rtp_audio input")?;
        reject_ts_signalling(
            ae,
            "rtp_audio input",
            "a PCM input's MPEG-TS is built by the shared muxer",
        )?;
    }
    Ok(())
}

fn validate_rtp_audio_output(
    c: &RtpAudioOutputConfig,
    upstream_audio: Option<(u32, u8, u8)>,
) -> Result<()> {
    validate_id(&c.id, "rtp_audio output")?;
    validate_name(&c.name, "rtp_audio output")?;
    validate_socket_addr(&c.dest_addr, &format!("rtp_audio output '{}' dest_addr", c.id))?;
    if let Some(ref bind) = c.bind_addr {
        validate_socket_addr(bind, &format!("rtp_audio output '{}' bind_addr", c.id))?;
    }
    if let Some(ref iface) = c.interface_addr {
        validate_ip_addr(iface, &format!("rtp_audio output '{}' interface_addr", c.id))?;
    }
    validate_rtp_audio_params(
        c.sample_rate,
        c.bit_depth,
        c.channels,
        c.packet_time_us,
        &format!("rtp_audio output '{}'", c.id),
    )?;
    validate_rtp_payload_type(c.payload_type, &format!("rtp_audio output '{}'", c.id))?;
    if c.dscp > 63 {
        bail!("rtp_audio output '{}': DSCP must be 0-63, got {}", c.id, c.dscp);
    }
    if let Some(ref red) = c.redundancy {
        validate_red_blue_bind(red, &c.dest_addr, &format!("rtp_audio output '{}' redundancy", c.id))?;
    }
    if let Some(ref tj) = c.transcode {
        // See st2110_audio_output: when the upstream input is known via the
        // flow context, validate the matrix shape against the *real* input
        // channel count. Otherwise defer the input-shape-dependent checks
        // until flow resolution — falling back to the output's own channel
        // count silently rejects valid configs (e.g. stereo→mono presets).
        if let Some((in_sr, in_bd, in_ch)) = upstream_audio {
            validate_transcode_block(
                tj,
                in_sr,
                in_bd,
                in_ch,
                &format!("rtp_audio output '{}' transcode", c.id),
            )?;
        } else {
            validate_transcode_block_deferred(
                tj,
                &format!("rtp_audio output '{}' transcode", c.id),
            )?;
        }
    }
    if let Some(idx) = c.audio_track_index
        && idx > 15 {
            bail!(
                "rtp_audio output '{}': audio_track_index must be 0-15, got {}",
                c.id,
                idx
            );
        }
    if let Some(ref tm) = c.transport_mode
        && !matches!(tm.as_str(), "rtp" | "audio_302m") {
            bail!(
                "rtp_audio output '{}': transport_mode must be 'rtp' or 'audio_302m', got '{}'",
                c.id,
                tm
            );
        }
    Ok(())
}

/// Relaxed audio parameter validator for `rtp_audio`. Permits the wider sample
/// rate set used by RFC 3551 (32 k, 44.1 k, 48 k, 88.2 k, 96 k) and the same
/// channel/packet-time/bit-depth set as ST 2110-30.
fn validate_rtp_audio_params(
    sample_rate: u32,
    bit_depth: u8,
    channels: u8,
    packet_time_us: u32,
    context: &str,
) -> Result<()> {
    if !matches!(sample_rate, 32_000 | 44_100 | 48_000 | 88_200 | 96_000) {
        bail!(
            "{context}: sample_rate must be one of 32000, 44100, 48000, 88200, 96000, got {sample_rate}"
        );
    }
    if bit_depth != 16 && bit_depth != 24 {
        bail!("{context}: bit_depth must be 16 or 24, got {bit_depth}");
    }
    if channels == 0 || channels > 16 {
        bail!("{context}: channels must be 1..=16, got {channels}");
    }
    if !matches!(packet_time_us, 125 | 250 | 333 | 500 | 1_000 | 4_000 | 20_000) {
        bail!(
            "{context}: packet_time_us must be one of 125, 250, 333, 500, 1000, 4000, 20000, got {packet_time_us}"
        );
    }
    Ok(())
}

/// Validates the second-leg bind for SMPTE 2022-7 (Red/Blue) operation.
///
/// Ensures the leg-2 address is a valid socket address, the optional interface
/// is a valid IP, the address family matches the primary leg, and (when both
/// are unicast) the IP differs from the primary so the two legs do not collapse
/// onto the same NIC by accident.
fn validate_red_blue_bind(red: &RedBlueBindConfig, primary_addr: &str, context: &str) -> Result<()> {
    validate_socket_addr(&red.addr, &format!("{context} addr"))?;
    if let Some(ref iface) = red.interface_addr {
        validate_ip_addr(iface, &format!("{context} interface_addr"))?;
    }
    let leg1: SocketAddr = primary_addr.parse()
        .map_err(|e| anyhow::anyhow!("{context}: primary addr '{primary_addr}' is not parseable: {e}"))?;
    let leg2: SocketAddr = red.addr.parse()
        .map_err(|e| anyhow::anyhow!("{context}: leg 2 addr '{}' is not parseable: {e}", red.addr))?;
    if leg1.is_ipv4() != leg2.is_ipv4() {
        bail!(
            "{context}: leg 1 ({primary_addr}) and leg 2 ({}) must use the same address family",
            red.addr
        );
    }
    if let Some(ref iface) = red.interface_addr {
        let iface_ip: std::net::IpAddr = iface.parse()
            .map_err(|_| anyhow::anyhow!("{context} interface_addr: invalid IP '{iface}'"))?;
        if leg2.is_ipv4() != iface_ip.is_ipv4() {
            bail!("{context}: leg 2 addr and interface_addr must use the same address family");
        }
    }
    validate_ssm_source(&red.addr, red.source_addr.as_deref(), context)?;
    // Both legs unicast and bound to the same IP defeats the purpose of 2022-7.
    let leg1_ip = leg1.ip();
    let leg2_ip = leg2.ip();
    if !leg1_ip.is_unspecified() && !leg2_ip.is_unspecified() && !leg1_ip.is_multicast()
        && !leg2_ip.is_multicast() && leg1_ip == leg2_ip
    {
        bail!(
            "{context}: leg 1 and leg 2 must use distinct IPs for SMPTE 2022-7 \
             (got {leg1_ip} for both)"
        );
    }
    Ok(())
}

fn validate_st2110_audio_params(
    profile: St2110Profile,
    sample_rate: u32,
    bit_depth: u8,
    channels: u8,
    packet_time_us: u32,
    context: &str,
) -> Result<()> {
    // ST 2110-30 supports 48 and 96 kHz; ST 2110-31 only 48 kHz in practice but
    // the wire format permits 96 kHz so accept both.
    if sample_rate != 48_000 && sample_rate != 96_000 {
        bail!("{context}: sample_rate must be 48000 or 96000, got {sample_rate}");
    }
    match profile {
        St2110Profile::Pcm => {
            if bit_depth != 16 && bit_depth != 24 {
                bail!("{context}: ST 2110-30 bit_depth must be 16 or 24, got {bit_depth}");
            }
        }
        St2110Profile::Aes3 => {
            if bit_depth != 24 {
                bail!("{context}: ST 2110-31 bit_depth must be 24 (AES3 sub-frame), got {bit_depth}");
            }
        }
    }
    if !matches!(channels, 1 | 2 | 4 | 8 | 16) {
        bail!("{context}: channels must be 1, 2, 4, 8, or 16, got {channels}");
    }
    // ST 2110-30 PM (Standard) and AM (high frame) profile packet times.
    if !matches!(packet_time_us, 125 | 250 | 333 | 500 | 1_000 | 4_000) {
        bail!(
            "{context}: packet_time_us must be 125, 250, 333, 500, 1000, or 4000, got {packet_time_us}"
        );
    }
    Ok(())
}

fn validate_rtp_payload_type(pt: u8, context: &str) -> Result<()> {
    if !(96..=127).contains(&pt) {
        bail!("{context}: payload_type must be in dynamic range 96-127, got {pt}");
    }
    Ok(())
}

fn validate_clock_domain(domain: Option<u8>, context: &str) -> Result<()> {
    if let Some(d) = domain
        && d > 127 {
            bail!("{context}: clock_domain must be 0-127 (IEEE 1588), got {d}");
        }
    Ok(())
}

/// Validates a single SMPTE ST 2110 flow group definition.
///
/// Checks ID/name length, clock domain, that there is at least one member, and
/// that every member references a real flow ID.
fn validate_flow_group(
    g: &FlowGroupConfig,
    flow_ids: &HashSet<String>,
    seen_groups: &mut HashSet<String>,
) -> Result<()> {
    validate_id(&g.id, "Flow group")?;
    validate_name(&g.name, "Flow group")?;
    validate_clock_domain(g.clock_domain, &format!("Flow group '{}'", g.id))?;
    if !seen_groups.insert(g.id.clone()) {
        bail!("Duplicate flow group ID: {}", g.id);
    }
    if g.flows.is_empty() {
        bail!("Flow group '{}' must reference at least one flow", g.id);
    }
    let mut seen_members = HashSet::new();
    for fid in &g.flows {
        if fid.len() > 64 {
            bail!("Flow group '{}': member flow ID '{}' is too long (max 64)", g.id, fid);
        }
        if !seen_members.insert(fid.clone()) {
            bail!("Flow group '{}': duplicate member flow ID '{}'", g.id, fid);
        }
        if !flow_ids.contains(fid) {
            bail!(
                "Flow group '{}': member flow ID '{}' does not reference a defined flow",
                g.id, fid
            );
        }
    }
    Ok(())
}

fn validate_id(id: &str, context: &str) -> Result<()> {
    if id.is_empty() {
        bail!("{context} ID cannot be empty");
    }
    if id.len() > 64 {
        bail!("{context} ID must be at most 64 characters");
    }
    Ok(())
}

fn validate_name(name: &str, context: &str) -> Result<()> {
    if name.is_empty() {
        bail!("{context} name cannot be empty");
    }
    if name.len() > 256 {
        bail!("{context} name must be at most 256 characters");
    }
    Ok(())
}

/// Validate the optional `cellular_uplinks` list (read-only RutOS telemetry).
/// Bounds every operator-supplied string and rejects duplicate interfaces.
/// Validate the optional `starlink_uplinks` list (read-only dish telemetry).
/// Bounds the interface + address strings and rejects duplicate interfaces.
/// There is no credential to validate — the dish gRPC is unauthenticated.
fn validate_starlink_uplinks(
    uplinks: &[crate::config::models::StarlinkUplinkConfig],
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    // Track which source_addresses are bound to each dish address, so a
    // multi-dish config that would collide (two dishes at the same address with
    // no — or duplicate — source binding) is rejected at config time.
    let mut by_address: std::collections::HashMap<String, Vec<Option<String>>> =
        std::collections::HashMap::new();
    for u in uplinks {
        let ctx = format!("starlink_uplink '{}'", u.interface);
        if u.interface.trim().is_empty() {
            bail!("starlink_uplink: interface cannot be empty");
        }
        if u.interface.len() > 64 {
            bail!("{ctx}: interface must be at most 64 characters");
        }
        if !seen.insert(u.interface.as_str()) {
            bail!("starlink_uplink: duplicate interface '{}'", u.interface);
        }
        // address — a bare host or host:port (no scheme/path), DNS-style bounds.
        let addr = u.address.trim();
        if addr.is_empty() {
            bail!("{ctx}: address cannot be empty");
        }
        if addr.len() > 253 {
            bail!("{ctx}: address must be at most 253 characters");
        }
        if addr.contains("://") || addr.contains('/') {
            bail!("{ctx}: address must be a bare host or host:port (no scheme or path)");
        }
        // source_address (optional) — must be a valid IP when set (it is bound
        // via local_address, so a hostname is not valid here).
        let src = u
            .source_address
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(s) = src
            && s.parse::<std::net::IpAddr>().is_err() {
                bail!("{ctx}: source_address must be a valid IP address, got '{s}'");
            }
        // gateway (optional) — must be a valid IP when set (the edge programs
        // the dish-subnet route via it).
        if let Some(g) = u
            .gateway
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && g.parse::<std::net::IpAddr>().is_err() {
                bail!("{ctx}: gateway must be a valid IP address, got '{g}'");
            }
        by_address
            .entry(addr.to_string())
            .or_default()
            .push(src.map(str::to_string));
    }
    // Collision rule: when >1 dish shares the same address (the common case —
    // every Starlink dish uses the same management IP), each MUST carry a
    // distinct source_address so a per-leg policy route can disambiguate egress.
    for (addr, srcs) in &by_address {
        if srcs.len() < 2 {
            continue;
        }
        let mut distinct = std::collections::HashSet::new();
        for s in srcs {
            match s {
                None => bail!(
                    "starlink_uplink: {} dishes share address '{addr}' — every Starlink dish \
                     uses the same management IP, so each needs a distinct source_address (the \
                     leg's source IP) plus a per-leg policy route to disambiguate egress",
                    srcs.len()
                ),
                Some(ip) => {
                    if !distinct.insert(ip) {
                        bail!(
                            "starlink_uplink: duplicate source_address '{ip}' for address '{addr}'"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validate the optional `bond_uplinks` list (shared-leg capacity broker).
/// Each entry is an optional hard policy cap on one physical NIC — a ceiling the
/// broker's auto-discovered capacity never probes past (for metered / rate-limited
/// links). `pub(crate)` so the `set_bond_uplinks` WS command can revalidate before
/// persisting.
pub(crate) fn validate_bond_uplinks(
    uplinks: &[crate::config::models::BondUplinkConfig],
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for (i, u) in uplinks.iter().enumerate() {
        let iface = u.interface.trim();
        if iface.is_empty() {
            bail!("bond_uplinks[{i}]: interface cannot be empty");
        }
        if iface.len() > 64 {
            bail!("bond_uplinks[{i}]: interface must be at most 64 characters");
        }
        if !seen.insert(iface) {
            bail!("bond_uplinks[{i}]: duplicate interface '{iface}'");
        }
        // Sane physical-uplink range: 100 kbps .. 400 Gbps.
        if u.capacity_bps < 100_000 || u.capacity_bps > 400_000_000_000 {
            bail!(
                "bond_uplinks[{i}] ('{iface}'): capacity_bps must be in [100_000, 400_000_000_000], got {}",
                u.capacity_bps
            );
        }
        if let Some(mv) = u.min_viable_bps
            && (mv == 0 || mv > u.capacity_bps) {
                bail!(
                    "bond_uplinks[{i}] ('{iface}'): min_viable_bps must be in (0, capacity_bps={}], got {mv}",
                    u.capacity_bps
                );
            }
        if let Some(da) = u.demand_active_bps
            && (da == 0 || da > u.capacity_bps) {
                bail!(
                    "bond_uplinks[{i}] ('{iface}'): demand_active_bps must be in (0, capacity_bps={}], got {da}",
                    u.capacity_bps
                );
            }
    }
    Ok(())
}

fn validate_cellular_uplinks(uplinks: &[crate::config::models::CellularUplinkConfig]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for u in uplinks {
        let ctx = format!("cellular_uplink '{}'", u.interface);
        // Interface name — kernel netdev, ≤ 64 chars, non-empty.
        if u.interface.trim().is_empty() {
            bail!("cellular_uplink: interface cannot be empty");
        }
        if u.interface.len() > 64 {
            bail!("{ctx}: interface must be at most 64 characters");
        }
        if !seen.insert(u.interface.as_str()) {
            bail!("cellular_uplink: duplicate interface '{}'", u.interface);
        }
        // kind — bounded; only "rutos" is read today (others are inert here).
        if u.kind.len() > 32 {
            bail!("{ctx}: kind must be at most 32 characters");
        }
        // scheme / api enums.
        if !u.scheme.eq_ignore_ascii_case("http") && !u.scheme.eq_ignore_ascii_case("https") {
            bail!("{ctx}: scheme must be \"http\" or \"https\", got \"{}\"", u.scheme);
        }
        if !u.api.eq_ignore_ascii_case("ubus") && !u.api.eq_ignore_ascii_case("rest") {
            bail!("{ctx}: api must be \"ubus\" or \"rest\", got \"{}\"", u.api);
        }
        // address — a bare host or IP (no scheme/port), DNS-style bounds.
        let addr = u.address.trim();
        if addr.is_empty() {
            bail!("{ctx}: address cannot be empty");
        }
        if addr.len() > 253 {
            bail!("{ctx}: address must be at most 253 characters");
        }
        if addr.contains("://") || addr.contains('/') {
            bail!("{ctx}: address must be a bare host or IP (no scheme or path)");
        }
        if let Some(ref user) = u.username
            && user.len() > 64 {
                bail!("{ctx}: username must be at most 64 characters");
            }
        if let Some(ref pass) = u.password
            && pass.len() > 256 {
                bail!("{ctx}: password must be at most 256 characters");
            }
        // cert_fingerprint — SHA-256 hex (32 bytes), optional `:` separators.
        if let Some(ref fp) = u.cert_fingerprint {
            let hex: String = fp.chars().filter(|c| !c.is_whitespace() && *c != ':').collect();
            if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!(
                    "{ctx}: cert_fingerprint must be a SHA-256 hex string (64 hex chars, optional ':' separators)"
                );
            }
        }
    }
    Ok(())
}

/// Validate the optional per-flow `assembly` block. The schema captures
/// the PID-bus plan; the runtime that consumes it lands in later phases.
/// Rules enforced here:
///
/// - `kind = Spts`: exactly one program.
/// - `kind = Mpts`: one or more programs with distinct `program_number`s
///   and distinct `pmt_pid`s.
/// - `kind = Passthrough`: `programs` must be empty and `pcr_source` must
///   be absent — passthrough is a runtime hint, not a muxer plan.
/// - Every referenced `input_id` must appear in `flow.input_ids`.
/// - PIDs (`pmt_pid`, `out_pid`) must be in 0x0010..=0x1FFE.
/// - `out_pid`s are unique **mux-wide** (PIDs are global per MPEG-TS
///   mux, so cross-program duplicates corrupt the output just as
///   within-program ones do) and no `out_pid` equals *any* program's
///   `pmt_pid` — not just its own program's.
/// - `program_number > 0` (NIT is reserved).
/// - `service_name` length capped at 128 chars (DVB 64-byte limit
///   leaves headroom for UTF-8).
/// - `SlotSource::Hitless` cannot nest another `Hitless`.
/// - When `kind != Passthrough`, `pcr_source` is required and its
///   `input_id` must also be on the flow.
///
/// Hot-swap callers (WS `update_flow_assembly` + REST
/// `PUT /api/v1/flows/{id}/assembly`) go through
/// [`validate_assembly_for_hotswap`] — without it, the schema rules above
/// (PID range, duplicate `out_pid`, `out_pid`-vs-`pmt_pid` collisions,
/// spts-exactly-one-program, pcr_source resolution) only ran on config
/// load / create_flow / update_flow, so the path operators actually use
/// could install a corrupt-mux plan unchecked.
pub(crate) fn validate_assembly_for_hotswap(
    assembly: &crate::config::models::FlowAssembly,
    context: &str,
) -> Result<()> {
    // Cross-flow ES refs are legal (PES Switch Phase 2.1c lifted the
    // membership check) — the input-ids arg is ignored inside.
    validate_flow_assembly(assembly, &[], context)
}

/// What a route that writes an assembly refuses of it beyond the schema config
/// load holds it to ([`validate_flow_assembly`]): a shape the engine refuses at
/// the flow's start or plan swap, with a Critical event and the flow off air.
/// `code` is the engine's `error_code` for it, which the WS routes carry on
/// `command_ack.error_code`, and `message` ends with it in brackets, so a REST
/// 400 names it too. The bilbycast-manager's `device_edge::validation`
/// (`assembly_refusal`) refuses the same shapes, in the same order, word for
/// word; both repos' tests pin the text.
///
/// Judged in this order, the first found answering:
///
/// - A PAT or PMT that would not fit the one TS packet the assembler sends
///   each in ([`PsiTooLarge`](crate::engine::ts_assembler::PsiTooLarge),
///   `pid_bus_psi_too_large`).
/// - Then each program in turn, its slots in order:
///   - a Hitless slot with an essence leg, primary then backup
///     (`pid_bus_hitless_leg_not_pid`): `build_assembly_plan` takes only a
///     PID leg;
///   - a Switch slot with two or more legs on one input
///     (`pid_bus_switch_legs_share_input`): a Take names an input, not a
///     leg, so it cannot say which of them the slot is to carry. A slot the
///     flow holds already with the same legs, on the same program and
///     `out_pid`, is not judged for it ([`over`](Self::over)): the engine
///     starts a flow holding one, and an edit that leaves the slot as it is
///     does not bring it;
///
///   and after its slots, the program's PCR source, its own or the
///   assembly's, naming an input that no slot of the program reads but as a
///   leg of a Hitless slot (`pid_bus_pcr_source_unresolved`): a Hitless slot
///   carries its merger's output, so at start the PCR source resolves to no
///   slot.
///
/// A passthrough assembly has no programs, so nothing to refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssemblyRefusal {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for AssemblyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AssemblyRefusal {}

impl AssemblyRefusal {
    /// `pid_bus_hitless_leg_not_pid`, the engine's code for a Hitless slot
    /// whose leg is not a PID.
    pub const HITLESS_LEG_NOT_PID: &'static str = "pid_bus_hitless_leg_not_pid";
    /// `pid_bus_switch_legs_share_input`: a Switch slot with two or more legs
    /// on one input.
    pub const SWITCH_LEGS_SHARE_INPUT: &'static str = "pid_bus_switch_legs_share_input";
    /// `pid_bus_pcr_source_unresolved`, the engine's code for a PCR source
    /// that resolves to no slot of its program.
    pub const PCR_SOURCE_UNRESOLVED: &'static str = "pid_bus_pcr_source_unresolved";

    /// The first of the shapes above `assembly` has, if any, written over
    /// `held`, the plan its flow holds (`None` for a new flow, every slot
    /// judged): a Switch slot whose legs `held` has already, in the same
    /// order on the same program and `out_pid`, is not judged for two of them
    /// sharing an input. A route that writes such a plan does not bring that
    /// slot, and refusing it would refuse every edit and swap of a flow
    /// `config.json` holds with one, which the engine starts.
    pub(crate) fn over(
        held: Option<&crate::config::models::FlowAssembly>,
        assembly: &crate::config::models::FlowAssembly,
    ) -> Option<Self> {
        use crate::config::models::SlotSource;
        if let Some(too_large) = crate::engine::ts_assembler::PsiTooLarge::of(assembly) {
            let code = crate::engine::ts_assembler::PsiTooLarge::CODE;
            return Some(Self { code, message: too_large.to_string() });
        }
        // The input a Hitless leg names, which validation holds to a PID or
        // an essence leg.
        fn leg_input(leg: &SlotSource) -> Option<&str> {
            match leg {
                SlotSource::Pid { input_id, .. } | SlotSource::Essence { input_id, .. } => Some(input_id),
                SlotSource::Hitless { .. } | SlotSource::Switch { .. } => None,
            }
        }
        for program in &assembly.programs {
            let number = program.program_number;
            for stream in &program.streams {
                let slot = stream.out_pid;
                match &stream.source {
                    SlotSource::Hitless { primary, backup, .. } => {
                        for (leg, source) in [("primary", primary), ("backup", backup)] {
                            if matches!(**source, SlotSource::Essence { .. }) {
                                return Some(Self {
                                    code: Self::HITLESS_LEG_NOT_PID,
                                    message: format!(
                                        "program {number} slot 0x{slot:04X}: the Hitless slot's {leg} leg \
                                         is an essence leg, and a Hitless leg must name its PID ({})",
                                        Self::HITLESS_LEG_NOT_PID
                                    ),
                                });
                            }
                        }
                    }
                    SlotSource::Switch { legs, .. } => {
                        let held_already = held.is_some_and(|held| {
                            held.programs
                                .iter()
                                .filter(|p| p.program_number == number)
                                .flat_map(|p| &p.streams)
                                .any(|s| {
                                    s.out_pid == slot
                                        && matches!(&s.source, SlotSource::Switch { legs: held_legs, .. } if held_legs == legs)
                                })
                        });
                        let shared = legs.iter().enumerate().find_map(|(i, leg)| {
                            let input = leg.input_id();
                            let first = !legs[..i].iter().any(|earlier| earlier.input_id() == input);
                            let count = legs.iter().filter(|other| other.input_id() == input).count();
                            (first && count > 1).then_some((input, count))
                        });
                        let shared = shared.filter(|_| !held_already);
                        if let Some((input, count)) = shared {
                            return Some(Self {
                                code: Self::SWITCH_LEGS_SHARE_INPUT,
                                message: format!(
                                    "program {number} slot 0x{slot:04X} has {count} Switch legs on input \
                                     '{input}'; a Take names an input, not a leg, so a Switch slot may \
                                     have only one leg an input ({})",
                                    Self::SWITCH_LEGS_SHARE_INPUT
                                ),
                            });
                        }
                    }
                    SlotSource::Pid { .. } | SlotSource::Essence { .. } => {}
                }
            }
            let Some(pcr) = program.pcr_source.as_ref().or(assembly.pcr_source.as_ref()) else {
                continue;
            };
            let input = pcr.input_id.as_str();
            let read_outside_hitless = program.streams.iter().any(|stream| match &stream.source {
                SlotSource::Pid { input_id, .. } | SlotSource::Essence { input_id, .. } => input_id == input,
                SlotSource::Switch { legs, .. } => legs.iter().any(|leg| leg.input_id() == input),
                SlotSource::Hitless { .. } => false,
            });
            if read_outside_hitless {
                continue;
            }
            let hitless = program.streams.iter().find(|stream| match &stream.source {
                SlotSource::Hitless { primary, backup, .. } => {
                    [primary, backup].iter().any(|leg| leg_input(leg) == Some(input))
                }
                _ => false,
            });
            if let Some(stream) = hitless {
                return Some(Self {
                    code: Self::PCR_SOURCE_UNRESOLVED,
                    message: format!(
                        "program {number}: pcr_source input '{input}' is read only as a leg of the \
                         Hitless slot 0x{:04X}, which carries its merger's output rather than its legs, \
                         so the PCR source resolves to no slot of the program ({})",
                        stream.out_pid,
                        Self::PCR_SOURCE_UNRESOLVED
                    ),
                });
            }
        }
        None
    }
}

/// Refuse an [`AssemblyRefusal`] shape in `assembly`, written over `held`,
/// the plan its flow holds ([`AssemblyRefusal::over`]; `None` for a new
/// flow), with `context` ahead of its message.
///
/// Called by every route that creates a flow or swaps its assembly —
/// `POST /api/v1/flows`, `PUT /api/v1/flows/{id}/assembly` and the WS
/// `create_flow` and `update_flow_assembly` — and, through
/// [`validate_changed_assembly`], by the ones that edit a flow or a whole
/// config. A swap names the plan the flow holds in `config.json`, so one that
/// leaves a Switch slot with two legs on one input as it is, re-pointing
/// another, is taken. Not by [`validate_flow_assembly`], which config load
/// runs too: a `config.json` that already holds one (earlier releases took
/// each of them) must still boot the node, so such a flow is refused at its
/// own start instead (`build_assembly_plan` and the PCR-source fix-up after
/// it), with a Critical event, and every other flow starts — save a Switch
/// slot with two legs on one input, which it starts.
pub(crate) fn validate_written_assembly(
    assembly: Option<&crate::config::models::FlowAssembly>,
    held: Option<&crate::config::models::FlowAssembly>,
    context: &str,
) -> std::result::Result<(), AssemblyRefusal> {
    match assembly.and_then(|assembly| AssemblyRefusal::over(held, assembly)) {
        Some(refusal) => Err(AssemblyRefusal { message: format!("{context}: {}", refusal.message), ..refusal }),
        None => Ok(()),
    }
}

/// [`validate_written_assembly`] for `flow` as an edit saves it over `held`,
/// the flow of its id the node holds (`PUT /api/v1/flows/{id}`, WS
/// `update_flow`): judged only where the edit adds or changes the assembly,
/// and then over the plan `held` has. A flow held with a refused shape is
/// left to be refused at its start, as at load, so it can still be renamed or
/// disabled without being fixed first, which an edit of its other fields
/// refused while every whole-config push took it.
pub(crate) fn validate_changed_assembly(
    held: Option<&FlowConfig>,
    flow: &FlowConfig,
) -> std::result::Result<(), AssemblyRefusal> {
    if held.is_some_and(|held| held.assembly == flow.assembly) {
        return Ok(());
    }
    let held = held.and_then(|held| held.assembly.as_ref());
    validate_written_assembly(flow.assembly.as_ref(), held, &format!("Flow '{}'", flow.id))
}

/// [`validate_changed_assembly`] for a whole config (`PUT /api/v1/config`, WS
/// `update_config`), over each of its flows against the flow of that id `old`
/// holds. A flow `old` already holds unchanged is left to be refused at its
/// start, as at load: the manager may be replaying the config it cached before
/// these refusals, and refusing that would refuse every unrelated whole-config
/// push until the flow is edited.
pub(crate) fn validate_changed_assemblies(
    old: &AppConfig,
    new: &AppConfig,
) -> std::result::Result<(), AssemblyRefusal> {
    for flow in &new.flows {
        validate_changed_assembly(old.flows.iter().find(|f| f.id == flow.id), flow)?;
    }
    Ok(())
}

/// Longest output `delay` in milliseconds: `fixed` and `target_ms`, and a
/// `target_frames` delay's `fallback_ms`.
const MAX_OUTPUT_DELAY_MS: u64 = 10_000;
/// Range of a `target_frames` delay's `frames`.
const OUTPUT_DELAY_FRAMES: std::ops::RangeInclusive<f64> = 0.01..=300.0;

/// The `delay` of an output type that has one (UDP, RTP, SRT, RIST).
fn output_delay(output: &OutputConfig) -> Option<&OutputDelay> {
    match output {
        OutputConfig::Udp(c) => c.delay.as_ref(),
        OutputConfig::Rtp(c) => c.delay.as_ref(),
        OutputConfig::Srt(c) => c.delay.as_ref(),
        OutputConfig::Rist(c) => c.delay.as_ref(),
        _ => None,
    }
}

/// Refuse an output `delay` outside its documented range — `fixed` ms
/// 0–10000, `target_ms` ms 1–10000, `target_frames` frames 0.01–300 with
/// `fallback_ms` 0–10000 — when `output` brings it or changes it from what
/// `held`, the stored definition of that id, carries. Called by `POST` /
/// `PUT /api/v1/outputs` and the WS `create_output`, `update_output` and
/// `add_output`. Not by [`validate_output`], which the load runs: earlier
/// releases took any value, and a delay the output's buffer cannot hold at
/// its rate is reported when it runs (`output_delay_overflow`) rather than
/// stopping the node.
pub(crate) fn validate_changed_output_delay(held: Option<&OutputConfig>, output: &OutputConfig) -> Result<()> {
    let Some(delay) = output_delay(output) else {
        return Ok(());
    };
    if held.and_then(output_delay) == Some(delay) {
        return Ok(());
    }
    let id = output.id();
    match delay {
        OutputDelay::Fixed { ms } if *ms > MAX_OUTPUT_DELAY_MS => {
            bail!("Output '{id}': delay.ms {ms} out of range; a fixed delay is 0-{MAX_OUTPUT_DELAY_MS} ms")
        }
        OutputDelay::TargetMs { ms } if !(1..=MAX_OUTPUT_DELAY_MS).contains(ms) => {
            bail!("Output '{id}': delay.ms {ms} out of range; a target_ms delay is 1-{MAX_OUTPUT_DELAY_MS} ms")
        }
        OutputDelay::TargetFrames { frames, .. } if !OUTPUT_DELAY_FRAMES.contains(frames) => {
            bail!("Output '{id}': delay.frames {frames} out of range; a target_frames delay is 0.01-300 frames")
        }
        OutputDelay::TargetFrames { fallback_ms: Some(ms), .. } if *ms > MAX_OUTPUT_DELAY_MS => {
            bail!("Output '{id}': delay.fallback_ms {ms} out of range; it is 0-{MAX_OUTPUT_DELAY_MS} ms")
        }
        _ => Ok(()),
    }
}

/// [`validate_changed_output_delay`] for a whole config (`PUT
/// /api/v1/config`, WS `update_config`), over each of its outputs against
/// the output of that id `old` holds, so a config the manager replays with
/// a delay an earlier release accepted is not refused for it.
pub(crate) fn validate_changed_output_delays(old: &AppConfig, new: &AppConfig) -> Result<()> {
    for output in &new.outputs {
        validate_changed_output_delay(old.outputs.iter().find(|o| o.id() == output.id()), output)?;
    }
    Ok(())
}

fn validate_flow_assembly(
    assembly: &crate::config::models::FlowAssembly,
    flow_input_ids: &[String],
    context: &str,
) -> Result<()> {
    use crate::config::models::AssemblyKind;

    // PES Switch Phase 2.1c Stage 3 ships cross-flow ES routing — an
    // assembled flow's slot may reference an input owned by a sibling
    // flow on the same node, looked up through
    // `FlowManager::acquire_demuxer` against the node-wide
    // `input_publishers` registry. So the assembly-level membership
    // check is no longer "input must be on this flow" — that was the
    // Phase 1 restriction, lifted here. Cross-config existence is
    // validated at the `validate_config` level, which sees every
    // top-level input on the node.
    let _ = flow_input_ids; // kept for shape compatibility / future per-flow checks

    let check_input = |_iid: &str| -> Result<()> { Ok(()) };

    let check_pid = |pid: u16, what: &str| -> Result<()> {
        if !(0x0010..=0x1FFE).contains(&pid) {
            bail!(
                "{context}: {what} PID 0x{pid:04X} out of range; must be 0x0010..=0x1FFE"
            );
        }
        Ok(())
    };

    match assembly.kind {
        AssemblyKind::Passthrough => {
            if !assembly.programs.is_empty() {
                bail!(
                    "{context}: assembly.kind = passthrough must have empty programs"
                );
            }
            if assembly.pcr_source.is_some() {
                bail!(
                    "{context}: assembly.kind = passthrough must not carry pcr_source"
                );
            }
            return Ok(());
        }
        AssemblyKind::Spts => {
            if assembly.programs.len() != 1 {
                bail!(
                    "{context}: assembly.kind = spts requires exactly one program (got {})",
                    assembly.programs.len()
                );
            }
        }
        AssemblyKind::Mpts => {
            if assembly.programs.is_empty() {
                bail!(
                    "{context}: assembly.kind = mpts requires at least one program"
                );
            }
        }
    }

    // PCR rules differ between SPTS and MPTS:
    //   - SPTS: exactly one program. The flow-level `pcr_source`
    //     *or* the single program's `pcr_source` must be set. If both,
    //     per-program wins. The cross-check that the chosen
    //     `(input_id, pid)` hits a slot is deferred to the later loop.
    //   - MPTS: every program must have an effective `pcr_source`,
    //     taken from its own field when set, otherwise from the
    //     flow-level fallback. Any program without either is rejected
    //     here with `pid_bus_mpts_pcr_source_required`.
    // The flow-level `pcr_source` is validated shape-wise when set; it
    // is no longer mandatory at the assembly level.
    if let Some(pcr) = assembly.pcr_source.as_ref() {
        check_input(&pcr.input_id)?;
        check_pid(pcr.pid, "pcr_source")?;
    }
    match assembly.kind {
        AssemblyKind::Spts => {
            let has_flow_pcr = assembly.pcr_source.is_some();
            let has_prog_pcr = assembly
                .programs
                .first()
                .and_then(|p| p.pcr_source.as_ref())
                .is_some();
            if !has_flow_pcr && !has_prog_pcr {
                bail!(
                    "{context}: pcr_source is required for spts assembly (set either \
                     FlowAssembly.pcr_source or AssembledProgram.pcr_source)"
                );
            }
        }
        AssemblyKind::Mpts => {
            for prog in &assembly.programs {
                let effective = prog.pcr_source.as_ref().or(assembly.pcr_source.as_ref());
                if effective.is_none() {
                    bail!(
                        "{context}: mpts program {} has no pcr_source and no flow-level \
                         fallback — every MPTS program must name a PCR_PID within its \
                         own ES set",
                        prog.program_number
                    );
                }
            }
        }
        AssemblyKind::Passthrough => {}
    }

    // Collect program-level uniqueness + recurse into slots. Slot
    // resolution tables are built **per-program** so the per-program
    // pcr_source cross-check respects the H.222.0 rule that a
    // program's PCR_PID must reside in that program's own ES set.
    //
    // PIDs are global per mux, so two mux-wide tables are pre-built /
    // accumulated across the program loop: `all_pmt_pids` lets each
    // stream's `out_pid` be checked against EVERY program's PMT PID
    // (the manager's PMT-PID and out_pid allocators share the 0x100
    // base, so "+ Add program" can mint a pmt_pid colliding with a
    // sibling program's ES out_pid — interleaved PSI + PES on one PID
    // is a corrupt TS), and `mux_out_pids` rejects cross-program
    // out_pid duplicates that the per-program `seen_out` set misses.
    let all_pmt_pids: std::collections::HashMap<u16, u16> = assembly
        .programs
        .iter()
        .map(|p| (p.pmt_pid, p.program_number))
        .collect();
    let mut mux_out_pids: std::collections::HashMap<u16, u16> =
        std::collections::HashMap::new();
    let mut seen_pn = std::collections::HashSet::new();
    let mut seen_pmt = std::collections::HashSet::new();
    for prog in &assembly.programs {
        // Per-program slot-source tables (concrete + essence-input)
        // for the post-loop pcr_source cross-check.
        let mut prog_slot_pids: std::collections::HashSet<(&str, u16)> =
            std::collections::HashSet::new();
        let mut prog_slot_essence_inputs: std::collections::HashSet<&str> =
            std::collections::HashSet::new();
        if prog.program_number == 0 {
            bail!(
                "{context}: program_number must be > 0 (0 is reserved for the NIT)"
            );
        }
        if !seen_pn.insert(prog.program_number) {
            bail!(
                "{context}: duplicate program_number {} in assembly",
                prog.program_number
            );
        }
        check_pid(prog.pmt_pid, "pmt_pid")?;
        if !seen_pmt.insert(prog.pmt_pid) {
            bail!(
                "{context}: duplicate pmt_pid 0x{:04X} across programs",
                prog.pmt_pid
            );
        }
        if let Some(ref name) = prog.service_name
            && name.len() > 128 {
                bail!(
                    "{context}: program {} service_name exceeds 128 chars",
                    prog.program_number
                );
            }

        let mut seen_out = std::collections::HashSet::new();
        for stream in &prog.streams {
            check_pid(stream.out_pid, "stream.out_pid")?;
            if let Some(&owner_pn) = all_pmt_pids.get(&stream.out_pid) {
                if owner_pn == prog.program_number {
                    bail!(
                        "{context}: stream.out_pid 0x{:04X} collides with pmt_pid of its own program",
                        stream.out_pid
                    );
                }
                bail!(
                    "{context}: stream.out_pid 0x{:04X} in program {} collides with pmt_pid \
                     of program {} — PIDs are global per mux",
                    stream.out_pid,
                    prog.program_number,
                    owner_pn
                );
            }
            if !seen_out.insert(stream.out_pid) {
                bail!(
                    "{context}: duplicate stream.out_pid 0x{:04X} within program {}",
                    stream.out_pid,
                    prog.program_number
                );
            }
            if let Some(&other_pn) = mux_out_pids.get(&stream.out_pid) {
                bail!(
                    "{context}: stream.out_pid 0x{:04X} duplicated across programs {} and {} \
                     — PIDs are global per mux",
                    stream.out_pid,
                    other_pn,
                    prog.program_number
                );
            }
            mux_out_pids.insert(stream.out_pid, prog.program_number);
            if let Some(ref label) = stream.label
                && label.len() > 256 {
                    bail!(
                        "{context}: stream label exceeds 256 chars"
                    );
                }
            validate_slot_source(&stream.source, &check_input, &check_pid, context, false)?;
            collect_slot_ref(
                &stream.source,
                &mut prog_slot_pids,
                &mut prog_slot_essence_inputs,
            );
        }

        // Per-program pcr_source cross-check. Effective PCR =
        // program-level override or flow-level fallback. For SPTS or
        // Passthrough without a configured PCR this is a no-op. One found
        // only on a Hitless slot's leg is taken here, as every release took
        // it, and refused by the routes that write an assembly
        // (`AssemblyRefusal`): the engine resolves it to no slot.
        let effective_pcr = prog.pcr_source.as_ref().or(assembly.pcr_source.as_ref());
        if let Some(pcr) = effective_pcr {
            // `pcr` may have been validated shape-wise already (flow-
            // level) but the program-level field also needs validation.
            check_input(&pcr.input_id)?;
            check_pid(pcr.pid, "pcr_source")?;
            let concrete_hit = prog_slot_pids.contains(&(pcr.input_id.as_str(), pcr.pid));
            let essence_hit = prog_slot_essence_inputs.contains(pcr.input_id.as_str());
            if !concrete_hit && !essence_hit {
                bail!(
                    "{context}: pcr_source ({}, 0x{:04X}) does not resolve to any slot in program {}",
                    pcr.input_id,
                    pcr.pid,
                    prog.program_number,
                );
            }
        }
    }

    Ok(())
}

fn collect_slot_ref<'a>(
    src: &'a crate::config::models::SlotSource,
    pids: &mut std::collections::HashSet<(&'a str, u16)>,
    essence_inputs: &mut std::collections::HashSet<&'a str>,
) {
    use crate::config::models::{SlotSource, SwitchLeg};
    match src {
        SlotSource::Pid { input_id, source_pid } => {
            pids.insert((input_id.as_str(), *source_pid));
        }
        SlotSource::Essence { input_id, .. } => {
            essence_inputs.insert(input_id.as_str());
        }
        SlotSource::Hitless { primary, backup, .. } => {
            collect_slot_ref(primary, pids, essence_inputs);
            collect_slot_ref(backup, pids, essence_inputs);
        }
        SlotSource::Switch { legs, .. } => {
            for leg in legs {
                match leg {
                    SwitchLeg::Pid { input_id, source_pid } => {
                        pids.insert((input_id.as_str(), *source_pid));
                    }
                    SwitchLeg::Essence { input_id, .. } => {
                        essence_inputs.insert(input_id.as_str());
                    }
                }
            }
        }
    }
}

fn validate_slot_source<F, G>(
    src: &crate::config::models::SlotSource,
    check_input: &F,
    check_pid: &G,
    context: &str,
    inside_hitless: bool,
) -> Result<()>
where
    F: Fn(&str) -> Result<()>,
    G: Fn(u16, &str) -> Result<()>,
{
    use crate::config::models::{SlotSource, SwitchLeg};
    match src {
        SlotSource::Pid { input_id, source_pid } => {
            check_input(input_id)?;
            check_pid(*source_pid, "slot.source_pid")?;
        }
        SlotSource::Essence { input_id, kind: _ } => {
            check_input(input_id)?;
        }
        SlotSource::Hitless {
            primary,
            backup,
            mode,
            stall_ms,
            reorder_window,
            path_differential_ms,
        } => {
            if inside_hitless {
                bail!(
                    "{context}: hitless slot source cannot nest another hitless"
                );
            }
            if let Some(ms) = stall_ms
                && !(20..=5000).contains(ms) {
                    bail!(
                        "{context}: hitless stall_ms must be in 20..=5000 (got {ms})"
                    );
                }
            if let Some(w) = reorder_window {
                // The primary-preference merger forwards one leg and merges
                // on no sequence number: there is no window for this to set.
                if !matches!(mode, crate::config::models::HitlessMode::SeqAware) {
                    bail!(
                        "{context}: hitless reorder_window applies only to mode \"seq_aware\" \
                         — the primary-preference merger has no reorder window (got {w})"
                    );
                }
                if !(64..=4096).contains(w) || w % 64 != 0 {
                    bail!(
                        "{context}: hitless reorder_window must be a multiple of 64 in \
                         64..=4096 (got {w})"
                    );
                }
            }
            if let Some(ms) = path_differential_ms
                && !(5..=2000).contains(ms) {
                    bail!(
                        "{context}: hitless path_differential_ms must be in 5..=2000 (got {ms})"
                    );
                }
            validate_slot_source(primary, check_input, check_pid, context, true)?;
            validate_slot_source(backup, check_input, check_pid, context, true)?;
        }
        SlotSource::Switch {
            legs,
            initial_input_id,
            splice_mode: _,
            splice_budget_ms,
        } => {
            if let Some(ms) = splice_budget_ms
                && !crate::engine::pes_splice::SPLICE_BUDGET_MS_RANGE.contains(ms) {
                    let range = &crate::engine::pes_splice::SPLICE_BUDGET_MS_RANGE;
                    bail!(
                        "{context}: switch splice_budget_ms must be in {}..={} (got {ms}) \
                         (pid_bus_switch_splice_budget_out_of_range)",
                        range.start(),
                        range.end()
                    );
                }
            if inside_hitless {
                bail!(
                    "{context}: switch slot source cannot nest inside hitless \
                     (pid_bus_switch_nested_in_hitless)"
                );
            }
            if legs.is_empty() {
                bail!(
                    "{context}: switch source must have at least one leg \
                     (pid_bus_switch_empty_legs)"
                );
            }
            if legs.len() > 64 {
                bail!(
                    "{context}: switch source has {} legs; max 64 \
                     (pid_bus_switch_too_many_legs)",
                    legs.len()
                );
            }
            // Per-leg input + PID validation, and dedup of leg identity.
            // Identity = (input_id, source_pid) for explicit-PID legs,
            // (input_id, essence_kind) for essence legs. Two legs with
            // the same identity would forward the same bus key and the
            // operator's switch would be ambiguous.
            let mut seen_pid: std::collections::HashSet<(&str, u16)> =
                std::collections::HashSet::new();
            let mut seen_essence: std::collections::HashSet<(&str, &str)> =
                std::collections::HashSet::new();
            for leg in legs {
                match leg {
                    SwitchLeg::Pid { input_id, source_pid } => {
                        check_input(input_id)?;
                        check_pid(*source_pid, "switch_leg.source_pid")?;
                        if !seen_pid.insert((input_id.as_str(), *source_pid)) {
                            bail!(
                                "{context}: switch slot has duplicate leg \
                                 (input '{input_id}', pid 0x{source_pid:04X}) \
                                 (pid_bus_switch_duplicate_leg)"
                            );
                        }
                    }
                    SwitchLeg::Essence { input_id, kind } => {
                        check_input(input_id)?;
                        let kind_tag = match kind {
                            crate::config::models::EssenceKind::Video => "video",
                            crate::config::models::EssenceKind::Audio => "audio",
                            crate::config::models::EssenceKind::Subtitle => "subtitle",
                            crate::config::models::EssenceKind::Data => "data",
                        };
                        if !seen_essence.insert((input_id.as_str(), kind_tag)) {
                            bail!(
                                "{context}: switch slot has duplicate essence leg \
                                 (input '{input_id}', kind {kind_tag}) \
                                 (pid_bus_switch_duplicate_leg)"
                            );
                        }
                    }
                }
            }
            // initial_input_id must match exactly one leg.
            let matches = legs
                .iter()
                .filter(|leg| leg.input_id() == initial_input_id.as_str())
                .count();
            if matches == 0 {
                bail!(
                    "{context}: switch initial_input_id '{initial_input_id}' is not \
                     in any leg (pid_bus_switch_initial_leg_unknown)"
                );
            }
            // When all legs are Essence-typed, they must agree on kind —
            // otherwise the slot can't have a single consistent codec.
            // Mixed Pid/Essence is deferred to runtime since stream_type
            // for Pid legs comes from the source PMT.
            let all_essence = legs
                .iter()
                .all(|leg| matches!(leg, SwitchLeg::Essence { .. }));
            if all_essence {
                let mut first_kind: Option<crate::config::models::EssenceKind> = None;
                for leg in legs {
                    if let SwitchLeg::Essence { kind, .. } = leg {
                        match first_kind {
                            None => first_kind = Some(*kind),
                            Some(k) if k != *kind => {
                                bail!(
                                    "{context}: switch slot has legs with mismatched \
                                     essence kinds — every leg must agree \
                                     (pid_bus_switch_legs_kind_mismatch)"
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validate an optional MPEG-TS program_number selector. program_number 0 is
/// reserved for the NIT and never identifies a real program.
fn validate_program_number(prog: Option<u16>, context: &str) -> Result<()> {
    if let Some(n) = prog
        && n == 0 {
            bail!("{context}: program_number must be > 0 (0 is reserved for the NIT)");
        }
    Ok(())
}


/// Validate an optional MPEG-TS PID remap table. Keys and values must be
/// real user-range PIDs (0x0010–0x1FFE — reserved slots 0x0000..=0x000F,
/// PAT/CAT, and the NULL PID 0x1FFF are refused). No two source PIDs may
/// map to the same target. Target PIDs must be unique across the map too,
/// which together with the uniqueness-of-source property guarantees that
/// two different sources can never collide on the wire. A source mapping
/// to itself is refused as a pointless no-op that obscures intent.
fn validate_pid_map(
    map: Option<&std::collections::BTreeMap<u16, u16>>,
    context: &str,
) -> Result<()> {
    let Some(map) = map else {
        return Ok(());
    };
    if map.len() > 256 {
        bail!("{context}: pid_map has {} entries; at most 256 allowed", map.len());
    }
    let mut seen_targets: std::collections::HashSet<u16> =
        std::collections::HashSet::with_capacity(map.len());
    for (src, dst) in map {
        if *src < 0x0010 || *src > 0x1FFE {
            bail!(
                "{context}: pid_map source PID 0x{src:04X} out of range; must be in 0x0010..=0x1FFE"
            );
        }
        if *dst < 0x0010 || *dst > 0x1FFE {
            bail!(
                "{context}: pid_map target PID 0x{dst:04X} out of range; must be in 0x0010..=0x1FFE"
            );
        }
        if *src == *dst {
            bail!(
                "{context}: pid_map entry 0x{src:04X} -> 0x{dst:04X} is a no-op (source equals target)"
            );
        }
        if !seen_targets.insert(*dst) {
            bail!(
                "{context}: pid_map target PID 0x{dst:04X} used more than once (targets must be unique)"
            );
        }
    }
    Ok(())
}

/// Validate an optional per-program `pid_overrides` map. Walks every
/// `program_number → entry` pair, validating each entry's four optional
/// PID fields against the user-range (`0x0010..=0x1FFE`) and the
/// per-program collision rules (PMT ≠ video ≠ audio; PCR may alias
/// video/audio but not PMT). Empty map (no entries) is accepted as a
/// no-op. Unset/None map is also accepted.
///
/// `synthetic_ts_only`: when `true`, the map MUST contain at most one
/// entry keyed `1` — used for inputs/outputs that emit a single fixed
/// program via `TsMuxer` (RTMP/RTSP/WebRTC/test-pattern/media-player/
/// replay/PCM-encode/ST 2110-20/-23). MPTS sources/sinks pass `false`
/// to allow any subset of program numbers.
///
/// Mirrors the per-PID range used by `validate_flow_assembly`'s
/// `check_pid` helper and the per-PID range in `validate_pid_map`.
fn validate_pid_overrides(
    po: Option<&crate::config::models::TsPidOverridesMap>,
    context: &str,
    synthetic_ts_only: bool,
) -> Result<()> {
    let Some(po) = po else {
        return Ok(());
    };
    if po.is_empty() {
        return Ok(());
    }
    if synthetic_ts_only {
        for &program in po.keys() {
            if program != 1 {
                bail!(
                    "{context}: pid_overrides program {program} not allowed; this input/output only \
                     emits program 1 (synthetic-TS path). Use Flow Assembly for multi-program output."
                );
            }
        }
    }
    for (&program, entry) in po.iter() {
        if program == 0 {
            bail!(
                "{context}: pid_overrides program 0 is reserved for the NIT, not a real program"
            );
        }
        validate_pid_overrides_entry(entry, &format!("{context}: pid_overrides[program={program}]"))?;
    }
    Ok(())
}

/// Validate one `TsPidOverridesEntry` — range + intra-entry collision
/// checks. Factored out of `validate_pid_overrides` so both the
/// per-program walker and any caller working with a single entry (tests,
/// Flow Assembly cross-checks) share the same logic.
fn validate_pid_overrides_entry(
    entry: &crate::config::models::TsPidOverridesEntry,
    context: &str,
) -> Result<()> {
    let check = |pid: u16, what: &str| -> Result<()> {
        if !(0x0010..=0x1FFE).contains(&pid) {
            bail!(
                "{context}: {what} PID 0x{pid:04X} out of range; must be in 0x0010..=0x1FFE (0x0000-0x000F + 0x1FFF reserved)"
            );
        }
        Ok(())
    };
    if let Some(p) = entry.pmt_pid { check(p, "pmt_pid")?; }
    if let Some(p) = entry.video_pid { check(p, "video_pid")?; }
    if let Some(p) = entry.audio_pid { check(p, "audio_pid")?; }
    if let Some(p) = entry.pcr_pid { check(p, "pcr_pid")?; }
    if let Some(map) = entry.audio_pids.as_ref() {
        for (&src, &dst) in map.iter() {
            check(src, &format!("audio_pids[src=0x{src:04X}]"))?;
            check(dst, &format!("audio_pids[src=0x{src:04X}] target"))?;
        }
    }

    // Collision check across the four slots. PCR is allowed to alias
    // video or audio (the standard pattern — PCR rides whichever ES the
    // muxer is emitting it on) but NOT PMT (PCR must ride an ES PID).
    let pmt = entry.pmt_pid;
    let video = entry.video_pid;
    let audio = entry.audio_pid;
    if let (Some(p), Some(v)) = (pmt, video)
        && p == v {
            bail!("{context}: pmt_pid (0x{p:04X}) collides with video_pid");
        }
    if let (Some(p), Some(a)) = (pmt, audio)
        && p == a {
            bail!("{context}: pmt_pid (0x{p:04X}) collides with audio_pid");
        }
    if let (Some(v), Some(a)) = (video, audio)
        && v == a {
            bail!("{context}: video_pid (0x{v:04X}) collides with audio_pid");
        }
    if let Some(pcr) = entry.pcr_pid {
        if Some(pcr) == pmt {
            bail!("{context}: pcr_pid (0x{pcr:04X}) collides with pmt_pid; PCR must ride an ES PID, not the PMT PID");
        }
        // PCR must name a PID the muxer will actually emit PCR on. The muxer
        // writes PCR into the adaptation field of the video PES (or, for an
        // audio-only program, the audio PES) — it never synthesises PCR-only
        // packets on a standalone PID. A `pcr_pid` naming neither ES therefore
        // produces a PMT that declares a PCR PID carrying no PCR at all: a
        // TR 101 290 PCR_error, and a stream no receiver can clock.
        //
        // Caught by broadcast gate 10 on an audio-only ST 2110-30 → AAC flow
        // configured with `pcr_pid` pointing at an unused PID: the capture had
        // zero PCR packets anywhere. `ts_mux::write_pmt` documents the
        // requirement in a comment; nothing enforced it, so an operator could
        // only discover it from a receiver refusing to lock.
        let eff_video = video.unwrap_or(crate::engine::rtmp::ts_mux::DEFAULT_VIDEO_PID);
        let eff_audio = audio.unwrap_or(crate::engine::rtmp::ts_mux::DEFAULT_AUDIO_PID);
        let rides_an_es = pcr == eff_video
            || pcr == eff_audio
            || entry
                .audio_pids
                .as_ref()
                .is_some_and(|m| m.values().any(|&dst| dst == pcr));
        if !rides_an_es {
            bail!(
                "{context}: pcr_pid (0x{pcr:04X}) names neither the video PID (0x{eff_video:04X}) \
                 nor an audio PID (0x{eff_audio:04X}); the muxer only writes PCR into a video or \
                 audio PES adaptation field, never onto a standalone PID, so this would emit a PMT \
                 declaring a PCR PID that carries no PCR (TR 101 290 PCR_error). Point pcr_pid at \
                 the video or audio PID, or leave it unset to default correctly."
            );
        }
    }

    // Multi-audio collision checks. Targets in `audio_pids` must be
    // distinct from each other and from the singular video/pmt slots.
    // Aliasing PCR is allowed (PCR may ride an audio ES); aliasing
    // `audio_pid` is *redundant* (same source PID twice) — reject so the
    // operator can't accidentally hide the duplicate in JSON.
    if let Some(map) = entry.audio_pids.as_ref() {
        use std::collections::HashSet;
        let mut seen_targets: HashSet<u16> = HashSet::new();
        for (&src, &dst) in map.iter() {
            if Some(dst) == pmt {
                bail!(
                    "{context}: audio_pids[src=0x{src:04X}] target 0x{dst:04X} collides with pmt_pid"
                );
            }
            if Some(dst) == video {
                bail!(
                    "{context}: audio_pids[src=0x{src:04X}] target 0x{dst:04X} collides with video_pid"
                );
            }
            if !seen_targets.insert(dst) {
                bail!(
                    "{context}: audio_pids target 0x{dst:04X} is reused; each target audio PID must be unique within a program"
                );
            }
        }
    }

    Ok(())
}

/// Validate a `video_encode` block. The backend allowlist is
/// output-specific (future work — for now every TS-transport output
/// accepts the same set: x264/x265/nvenc variants). Validation here
/// enforces schema-level bounds (codec name, dimensions, fps, bitrate,
/// gop, preset, profile) regardless of which backends the current build
/// actually has compiled in. Unavailable backends are surfaced as a
/// runtime error when the output starts.
/// Validate a `webrtc_compatible` output (SRT / WebRTC). When enabled, the
/// edge always re-encodes video to browser-safe H.264 via
/// [`crate::config::models::webrtc_safe_video_encode`], so:
///  * an explicit HEVC `video_encode.codec` is a contradiction (WebRTC
///    browsers can't decode HEVC) — reject with a clear message; and
///  * the synthesised browser-safe encode is validated so a build with no
///    H.264 encoder backend compiled in fails at config time with a clear
///    "rebuild with ..." message instead of a runtime Critical event.
fn validate_webrtc_compatible(
    enabled: bool,
    video_encode: Option<&crate::config::models::VideoEncodeConfig>,
    context: &str,
) -> anyhow::Result<()> {
    if !enabled {
        return Ok(());
    }
    if let Some(ve) = video_encode
        && matches!(
            ve.codec.as_str(),
            "x265" | "hevc_nvenc" | "hevc_qsv" | "hevc_vaapi" | "hevc_rkmpp" | "hevc_auto"
        ) {
            bail!(
                "{context}: webrtc_compatible requires an H.264 output, but video_encode.codec \
                 '{}' is HEVC — WebRTC browsers can't decode HEVC. Remove the HEVC codec (or pick \
                 an H.264 one) or turn off webrtc_compatible.",
                ve.codec
            );
        }
    refuse_interlaced_for_browsers(video_encode, context)?;
    // Validate the browser-safe re-encode the edge will actually synthesise,
    // which also confirms an H.264 encoder backend is compiled in.
    let effective = crate::config::models::webrtc_safe_video_encode(video_encode);
    validate_video_encode(&effective, &format!("{context} webrtc_compatible re-encode"))?;
    Ok(())
}

/// The encoder names an operator may write, shared by every surface that takes
/// one.
///
/// Extracted so a second caller cannot drift from the first. A multiviewer
/// canvas takes the same strings as an output's `video_encode.codec` — its field
/// doc has always said so — and once the wall started honouring the value
/// (#129) an unrecognised one had to be refused at save time here rather than
/// surfacing as a flow that will not start.
/// Refuse `video_encode.scan: interlaced` where the encoder is fed raw
/// frames rather than decoded ones — ST 2110-20 / -23, SDI and MXL ingest.
/// Those frames carry no field order for the encoder to follow, so field
/// coding there would either guess the order or silently code progressive.
/// `auto` is progressive on those paths and `progressive` is what it says.
fn refuse_interlaced_raw_ingest(
    enc: &crate::config::models::VideoEncodeConfig,
    context: &str,
) -> anyhow::Result<()> {
    if enc.scan == Some(crate::config::models::VideoScan::Interlaced) {
        bail!(
            "{context}: video_encode.scan=interlaced is not supported on this input — it hands \
             the encoder raw frames with no field order; use auto or progressive"
        );
    }
    Ok(())
}

/// Refuse `video_encode.scan: interlaced` on a WebRTC re-encode: browsers
/// display progressive, and the `webrtc_compatible` re-encode pins
/// `scan` to progressive, which would silently override the request.
fn refuse_interlaced_for_browsers(
    enc: Option<&crate::config::models::VideoEncodeConfig>,
    context: &str,
) -> anyhow::Result<()> {
    if enc.and_then(|e| e.scan) == Some(crate::config::models::VideoScan::Interlaced) {
        bail!(
            "{context}: video_encode.scan=interlaced cannot reach a WebRTC viewer — browsers \
             display progressive only; use auto or progressive"
        );
    }
    Ok(())
}

pub(crate) fn validate_encoder_codec_name(codec: &str, context: &str) -> anyhow::Result<()> {
    match codec {
        "x264" | "x265" | "h264_nvenc" | "hevc_nvenc" | "h264_qsv" | "hevc_qsv"
        | "h264_vaapi" | "hevc_vaapi" | "h264_rkmpp" | "hevc_rkmpp"
        // Auto strings — resolved per-host at flow start.
        | "h264_auto" | "hevc_auto" | "auto" => Ok(()),
        other => bail!(
            "{context} '{other}' is not recognised; \
             expected one of x264, x265, h264_nvenc, hevc_nvenc, h264_qsv, hevc_qsv, \
             h264_vaapi, hevc_vaapi, h264_rkmpp, hevc_rkmpp, h264_auto, hevc_auto"
        ),
    }
}

/// Why an input's packets reach the PID bus without the upstream sequence
/// number a seq-aware Hitless merge runs on, or `None` when they carry it.
/// `owner_assembled` says whether the flow that owns the input has an
/// `assembly` block: its assembler then claims the A/V sync pacer and the
/// input runs no muxer-mode clock rewriter of its own.
///
/// The runtime's own rule, not the input type alone: only `input_rtp` and
/// `input_rist` stamp the sequence number (a FEC-decoded RTP input too), and
/// every packet that goes through an ingress transcoder or post-process
/// stage leaves without it (`process_input_packet_with_post`), so this asks
/// the stages' own `would_run`.
pub(crate) fn upstream_seq_missing(
    input: &crate::config::models::InputConfig,
    owner_assembled: bool,
) -> Option<String> {
    use crate::config::models::InputConfig;
    use crate::engine::input_post_process::InputPostProcess;
    use crate::engine::input_transcode::InputTranscoder;
    let (audio_encode, video_encode, program_number, pid_overrides, pid_map, passthrough_clock) =
        match input {
            InputConfig::Rtp(c) => (
                c.audio_encode.as_ref(),
                c.video_encode.as_ref(),
                c.program_number,
                c.pid_overrides.as_ref(),
                c.pid_map.as_ref(),
                c.passthrough_clock.unwrap_or(false),
            ),
            InputConfig::Rist(c) => (
                c.audio_encode.as_ref(),
                c.video_encode.as_ref(),
                c.program_number,
                c.pid_overrides.as_ref(),
                c.pid_map.as_ref(),
                c.passthrough_clock.unwrap_or(false),
            ),
            other => {
                return Some(format!(
                    "a {} input carries no sequence number; only RTP and RIST inputs do",
                    other.type_name()
                ));
            }
        };
    if InputTranscoder::would_run(audio_encode, video_encode) {
        return Some("its ingress transcode (`audio_encode` / `video_encode`) re-muxes it".into());
    }
    if !InputPostProcess::would_run(program_number, pid_overrides, pid_map, passthrough_clock, owner_assembled) {
        return None;
    }
    // Which stage: the same terms `would_run` reads.
    Some(if program_number.is_some() {
        "its `program_number` filter rewrites it".into()
    } else if InputPostProcess::would_run(None, pid_overrides, None, true, true) {
        "its `pid_overrides` rewrite it".into()
    } else if InputPostProcess::would_run(None, None, pid_map, true, true) {
        "its `pid_map` remaps it".into()
    } else {
        "its flow regenerates its PCR and PTS (muxer mode); set `passthrough_clock: true` on it".into()
    })
}

/// The seq-aware Hitless slots of `assembly` and, of each, every leg whose
/// input reaches the bus without an upstream sequence number: `(program
/// number, out PID, which leg, input id, why)`.
/// `config`'s flows read with `flow` in place of the one of its id, or
/// beside them when it is new, and its inputs likewise with `input`.
fn unsequenced_seq_aware_legs(
    assembly: &crate::config::models::FlowAssembly,
    config: &crate::config::models::AppConfig,
    flow: Option<&FlowConfig>,
    input: Option<&InputDefinition>,
) -> Vec<(u16, u16, &'static str, String, String)> {
    use crate::config::models::{HitlessMode, SlotSource};
    let leg_input = |src: &SlotSource| match src {
        SlotSource::Pid { input_id, .. } | SlotSource::Essence { input_id, .. } => {
            Some(input_id.clone())
        }
        _ => None,
    };
    let mut found = Vec::new();
    for program in &assembly.programs {
        for stream in &program.streams {
            let SlotSource::Hitless { primary, backup, mode: HitlessMode::SeqAware, .. } =
                &stream.source
            else {
                continue;
            };
            for (leg, src) in [("primary", primary), ("backup", backup)] {
                let Some(input_id) = leg_input(src) else { continue };
                // A missing input is refused elsewhere.
                let Some(leg_input) = input
                    .filter(|i| i.id == input_id)
                    .or_else(|| config.inputs.iter().find(|i| i.id == input_id))
                else {
                    continue;
                };
                // An input on no flow does not run, and sends nothing to merge.
                let owner_assembled = config
                    .flows
                    .iter()
                    .filter(|f| flow.is_none_or(|new| new.id != f.id))
                    .chain(flow)
                    .find(|f| f.input_ids.contains(&input_id))
                    .is_none_or(|f| f.assembly.is_some());
                if let Some(why) = upstream_seq_missing(&leg_input.config, owner_assembled) {
                    found.push((program.program_number, stream.out_pid, leg, input_id, why));
                }
            }
        }
    }
    found
}

/// Refuse a seq-aware Hitless slot of `assembly` (flow `flow_id`, in
/// `config`) one of whose legs reaches the PID bus without the upstream
/// sequence number the merge runs on. With such a primary the merger
/// forwarded the primary on its bypass and merged the stamped backup, so
/// both legs reached the output, every ES packet twice; with such a backup
/// it never failed over. Called by [`validate_config`] and, for the plan a
/// hot swap brings, by both of its handlers.
pub(crate) fn validate_hitless_seq_aware_legs(
    assembly: &crate::config::models::FlowAssembly,
    flow_id: &str,
    config: &crate::config::models::AppConfig,
) -> Result<()> {
    refuse_unsequenced_legs(unsequenced_seq_aware_legs(assembly, config, None, None), flow_id)
}

/// [`validate_hitless_seq_aware_legs`] for every flow, with `input` in
/// `config` in place of the input of its id: an input edit — a program
/// filter, a transcode — must not take the sequence number from a leg a
/// seq-aware slot merges on. An input edit validates the input alone
/// otherwise. Only the legs on `input` are judged: a leg the edit leaves
/// alone is no reason to refuse it.
pub(crate) fn validate_input_hitless_legs(
    input: &InputDefinition,
    config: &crate::config::models::AppConfig,
) -> Result<()> {
    refuse_unsequencing_edit(config, None, Some(input), |_, leg_input| leg_input == input.id)
}

/// [`validate_hitless_seq_aware_legs`] for a flow being created or
/// replaced: `flow` in `config` in place of the flow of its id, or beside
/// them when it is new. A create or update validates the flow alone
/// otherwise. Every flow's slots are judged, not only `flow`'s own: a leg's
/// owning flow decides whether its clock is regenerated, so a host flow that
/// drops its `assembly`, or a passthrough flow that takes a leg input on,
/// unsequences another flow's legs. Of those, only the legs the edit
/// involves: every leg of `flow`'s own slots, and any leg on an input `flow`
/// owns.
pub(crate) fn validate_flow_hitless_legs(
    flow: &FlowConfig,
    config: &crate::config::models::AppConfig,
) -> Result<()> {
    refuse_unsequencing_edit(config, Some(flow), None, |slot_flow, leg_input| {
        slot_flow == flow.id || flow.input_ids.iter().any(|id| id == leg_input)
    })
}

/// Refuse to hot-add input `input_id` to flow `flow_id` (`add_input`) while
/// another flow holds it: the assignment uniqueness [`validate_config`]
/// enforces, with its message, judged between the flows that run an input —
/// enabled ones, and any `running` says is running — since a flow that does
/// neither spawns none. Unrefused, the input was saved in both flows'
/// `input_ids`, and the config failed validation at the next load.
pub(crate) fn validate_add_input_assignment(
    flow_id: &str,
    input_id: &str,
    config: &crate::config::models::AppConfig,
    running: impl Fn(&str) -> bool,
) -> Result<()> {
    let runs = running(flow_id)
        || config.flows.iter().find(|f| f.id == flow_id).is_none_or(|f| f.enabled);
    if runs {
        refuse_input_held_elsewhere(flow_id, input_id, config, &running)?;
    }
    Ok(())
}

/// [`validate_add_input_assignment`] for every input of `flow`, created or
/// replacing the flow of its id (a targeted `create_flow` / `update_flow`, or
/// a `start_flow`, REST or WS): a flow that will run (`runs`) may not take an
/// input another flow runs. Those routes validated the flow alone, so each
/// could save one input in two enabled flows — a config the next load
/// refused. A route that starts the flow whatever its `enabled` says (the WS
/// `create_flow`, a REST `start_flow`) judges it as running, and a flow such
/// a route started holds its inputs though it is saved disabled: until
/// 2026-10-31 the rule exempted disabled flows on both sides, and either
/// route could start a second runtime of an input another flow ran.
pub(crate) fn validate_flow_input_assignment(
    flow: &FlowConfig,
    runs: bool,
    config: &crate::config::models::AppConfig,
    running: impl Fn(&str) -> bool,
) -> Result<()> {
    if runs {
        for input_id in &flow.input_ids {
            refuse_input_held_elsewhere(&flow.id, input_id, config, &running)?;
        }
    }
    Ok(())
}

/// Refuse `input_id` to flow `flow_id` when another flow that runs an input —
/// enabled, or `running` — holds it, in [`validate_config`]'s words.
fn refuse_input_held_elsewhere(
    flow_id: &str,
    input_id: &str,
    config: &crate::config::models::AppConfig,
    running: &dyn Fn(&str) -> bool,
) -> Result<()> {
    let holder = config.flows.iter().find(|f| {
        f.id != flow_id && (f.enabled || running(&f.id)) && f.input_ids.iter().any(|id| id == input_id)
    });
    if let Some(holder) = holder {
        bail!(
            "Flow '{flow_id}': input '{input_id}' is already assigned to another flow ('{}')",
            holder.id
        );
    }
    Ok(())
}

/// [`validate_hitless_seq_aware_legs`] for `input` hot-added to flow
/// `flow_id` (`add_input`): its definition in `config` in place of the input
/// of its id, and that flow its owner. Only the legs on `input` are judged.
pub(crate) fn validate_add_input_hitless_legs(
    flow_id: &str,
    input: &InputDefinition,
    config: &crate::config::models::AppConfig,
) -> Result<()> {
    let owner = config.flows.iter().find(|f| f.id == flow_id).map(|f| {
        let mut owner = f.clone();
        if !owner.input_ids.contains(&input.id) {
            owner.input_ids.push(input.id.clone());
        }
        owner
    });
    refuse_unsequencing_edit(config, owner.as_ref(), Some(input), |_, leg_input| {
        leg_input == input.id
    })
}

/// Refuse an edit — `flow` and `input` in `config` in place of the flow and
/// input of their ids, or beside them when new — that leaves a leg of a
/// seq-aware Hitless slot, of any flow, without an upstream sequence number,
/// when `involved(slot's flow id, leg's input id)` says the edit is what
/// touched it.
fn refuse_unsequencing_edit(
    config: &crate::config::models::AppConfig,
    flow: Option<&FlowConfig>,
    input: Option<&InputDefinition>,
    involved: impl Fn(&str, &str) -> bool,
) -> Result<()> {
    let flows = config.flows.iter().filter(|f| flow.is_none_or(|new| new.id != f.id)).chain(flow);
    for f in flows {
        let Some(assembly) = &f.assembly else {
            continue;
        };
        let found = unsequenced_seq_aware_legs(assembly, config, flow, input)
            .into_iter()
            .filter(|(_, _, _, leg_input, _)| involved(&f.id, leg_input))
            .collect();
        refuse_unsequenced_legs(found, &f.id)?;
    }
    Ok(())
}

fn refuse_unsequenced_legs(
    found: Vec<(u16, u16, &'static str, String, String)>,
    flow_id: &str,
) -> Result<()> {
    if let Some((program, out_pid, leg, input_id, why)) = found.into_iter().next() {
        bail!(
            "Flow '{flow_id}': program {program} stream 0x{out_pid:04X}: the {leg} leg of a \
             seq_aware Hitless slot, input '{input_id}', reaches the PID bus without the upstream \
             sequence number the merge runs on — {why}. Use mode \"primary_preference\", or a leg \
             that carries one: an RTP or RIST input with no ingress transcode, program filter, PID \
             rewrite or clock regeneration (hitless_seq_aware_leg_unsequenced)"
        );
    }
    Ok(())
}

/// A seq-aware Hitless slot a whole config was repaired of, switched to
/// primary preference since one of its legs carries no upstream sequence
/// number: see [`repair_hitless_seq_aware_legs`].
pub struct RepairedSeqAwareSlot {
    pub flow_id: String,
    pub program_number: u16,
    pub out_pid: u16,
    pub leg: &'static str,
    pub input_id: String,
    pub why: String,
}

impl RepairedSeqAwareSlot {
    /// What the repair says of the slot.
    pub fn message(&self) -> String {
        format!(
            "flow '{}': program {} stream 0x{:04X}: switched a seq_aware Hitless slot to \
             \"primary_preference\" — its {} leg, input '{}', carries no upstream sequence number \
             to merge on ({}), so it never merged. Give it a leg that does, then set mode \
             \"seq_aware\" again.",
            self.flow_id, self.program_number, self.out_pid, self.leg, self.input_id, self.why,
        )
    }
}

/// Switch every seq-aware Hitless slot with a leg that reaches the bus
/// without an upstream sequence number to primary preference, dropping its
/// seq-aware-only `reorder_window` and `path_differential_ms`, and say which.
///
/// [`validate_hitless_seq_aware_legs`] refuses such a slot, but releases
/// before that refusal accepted it, and the load path turns a validation
/// error into an exit — a node that will not start has no manager WebSocket
/// to be repaired over. The slot never merged anyway: its merger forwarded
/// an unsequenced primary and the backup both, or never failed over to an
/// unsequenced backup. Primary preference forwards the primary and fails
/// over on a stall, which is what such a pair can do. Run on every whole
/// config through [`repair_hitless_slots`].
pub fn repair_hitless_seq_aware_legs(
    config: &mut crate::config::models::AppConfig,
) -> Vec<RepairedSeqAwareSlot> {
    use crate::config::models::{HitlessMode, SlotSource};
    let mut repaired = Vec::new();
    for f in 0..config.flows.len() {
        let Some(assembly) = config.flows[f].assembly.as_ref() else {
            continue;
        };
        let found = unsequenced_seq_aware_legs(assembly, config, None, None);
        if found.is_empty() {
            continue;
        }
        let flow_id = config.flows[f].id.clone();
        let assembly = config.flows[f].assembly.as_mut().expect("checked above");
        for (program_number, out_pid, leg, input_id, why) in found {
            let slot = assembly
                .programs
                .iter_mut()
                .filter(|p| p.program_number == program_number)
                .flat_map(|p| p.streams.iter_mut())
                .find(|s| s.out_pid == out_pid);
            if let Some(stream) = slot
                && let SlotSource::Hitless { mode, reorder_window, path_differential_ms, .. } =
                    &mut stream.source
            {
                *mode = HitlessMode::PrimaryPreference;
                *reorder_window = None;
                *path_differential_ms = None;
            }
            repaired.push(RepairedSeqAwareSlot {
                flow_id: flow_id.clone(),
                program_number,
                out_pid,
                leg,
                input_id,
                why,
            });
        }
    }
    repaired
}

/// What [`repair_hitless_slots`] changed in a whole config, and what it
/// found but left alone.
#[derive(Default)]
pub struct HitlessRepairs {
    /// Seq-aware slots switched to primary preference
    /// ([`repair_hitless_seq_aware_legs`]).
    pub seq_aware: Vec<RepairedSeqAwareSlot>,
    /// Flows a `reorder_window` was dropped from
    /// ([`repair_hitless_reorder_windows`]).
    pub reorder_windows: Vec<String>,
    /// Inputs whose id takes the prefix [`validate_new_input_id`] reserves.
    /// Reported, not repaired — an input's id is the operator's to change —
    /// so not counted by [`HitlessRepairs::is_empty`], which decides whether
    /// a repaired config is written back.
    pub reserved_input_ids: Vec<String>,
}

/// Repair the Hitless slots of a whole config that validation refuses but
/// earlier releases accepted — [`repair_hitless_reorder_windows`], then
/// [`repair_hitless_seq_aware_legs`] — and say what changed, and which inputs
/// hold an id [`validate_new_input_id`] would refuse a new input, which are
/// left as they are and only reported.
///
/// Every route that takes a whole config runs it before validating: the
/// load, `POST /api/v1/config/reload`, `PUT /api/v1/config` and the WS
/// `update_config`. Without it one such slot refused the whole config — a
/// reload, or a manager replaying the config it cached before the upgrade,
/// with a device rename riding on it — and only the load repaired it. The
/// edits that name a flow, input or assembly still refuse: a slot they
/// would make is the operator's to fix, not one persisted by a release that
/// knew no better.
pub fn repair_hitless_slots(config: &mut crate::config::models::AppConfig) -> HitlessRepairs {
    let reorder_windows = repair_hitless_reorder_windows(config);
    let seq_aware = repair_hitless_seq_aware_legs(config);
    let prefix = crate::engine::ts_es_hitless::HITLESS_INPUT_PREFIX;
    let reserved_input_ids =
        config.inputs.iter().filter(|i| i.id.starts_with(prefix)).map(|i| i.id.clone()).collect();
    HitlessRepairs { seq_aware, reorder_windows, reserved_input_ids }
}

impl HitlessRepairs {
    /// Whether nothing was repaired.
    pub fn is_empty(&self) -> bool {
        self.seq_aware.is_empty() && self.reorder_windows.is_empty()
    }

    /// Say what was repaired: a warning log line each, and for each
    /// seq-aware slot a Warning `config` event naming its flow, for the
    /// operator who reads the Events page rather than the journal.
    pub fn report(&self, events: &crate::manager::events::EventSender) {
        for slot in &self.seq_aware {
            let message = slot.message();
            tracing::warn!("{message}");
            events.emit_flow_with_details(
                crate::manager::events::EventSeverity::Warning,
                crate::manager::events::category::CONFIG,
                message,
                &slot.flow_id,
                serde_json::json!({
                    "error_code": "hitless_seq_aware_leg_unsequenced",
                    "program_number": slot.program_number,
                    "out_pid": slot.out_pid,
                    "leg": slot.leg,
                    "input_id": slot.input_id,
                    "repaired_to": "primary_preference",
                }),
            );
        }
        for flow_id in &self.reorder_windows {
            tracing::warn!(
                "flow '{flow_id}': dropped `reorder_window` from a Hitless slot whose mode is not \
                 \"seq_aware\" — the primary-preference merger has no reorder window, so it never \
                 had an effect. Set mode \"seq_aware\" to size the merge."
            );
        }
        for input_id in &self.reserved_input_ids {
            let prefix = crate::engine::ts_es_hitless::HITLESS_INPUT_PREFIX;
            let message = format!(
                "input '{input_id}': its id starts with '{prefix}', which is reserved for the \
                 PID-bus keys of Hitless slots' mergers, so a new input is refused such an id. \
                 This one is kept and runs as it is; rename it."
            );
            tracing::warn!("{message}");
            events.emit_input_with_details(
                crate::manager::events::EventSeverity::Warning,
                crate::manager::events::category::CONFIG,
                message,
                input_id,
                serde_json::json!({ "error_code": "input_id_reserved", "input_id": input_id }),
            );
        }
    }
}

/// Drop a persisted `reorder_window` from every Hitless slot that is not
/// seq-aware, and say which flows had one.
///
/// [`validate_slot_source`] refuses the field on those slots: their
/// primary-preference merger has no reorder window. Releases before that
/// refusal accepted it and applied it nowhere — not even on a seq-aware
/// slot, the defect that refusal came with — so it can be sitting in a
/// config now. The load path turns a validation error into an exit, and a
/// node that will not start has no manager WebSocket, so the field goes
/// instead, like the mosaic codecs below: it never had an effect there. Run
/// on every whole config through [`repair_hitless_slots`].
pub fn repair_hitless_reorder_windows(
    config: &mut crate::config::models::AppConfig,
) -> Vec<String> {
    use crate::config::models::{HitlessMode, SlotSource};
    let mut repaired = Vec::new();
    for flow in &mut config.flows {
        let Some(assembly) = flow.assembly.as_mut() else {
            continue;
        };
        let mut dropped = false;
        for stream in assembly.programs.iter_mut().flat_map(|p| p.streams.iter_mut()) {
            if let SlotSource::Hitless { mode, reorder_window, .. } = &mut stream.source
                && *mode != HitlessMode::SeqAware
                && reorder_window.take().is_some()
            {
                dropped = true;
            }
        }
        if dropped {
            repaired.push(flow.id.clone());
        }
    }
    repaired
}

/// One AAC channel count [`repair_aac_channel_counts`] replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairedAacChannels {
    /// `"input"` or `"output"`.
    pub kind: &'static str,
    pub id: String,
    /// `"audio_encode.channels"` or `"transcode.channels"`.
    pub field: &'static str,
    pub codec: String,
    pub was: u8,
    pub now: u8,
}

impl RepairedAacChannels {
    fn message(&self) -> String {
        format!(
            "{} '{}': {} {} has no {} encoder mode, so its audio was dropped; set to {} (AAC \
             encodes 1-6 or 8 channels, he_aac_v2 2). Set another count if that is not the one wanted.",
            self.kind, self.id, self.field, self.was, self.codec, self.now
        )
    }
}

/// What [`repair_aac_channel_counts`] changed in a whole config.
#[derive(Debug, Default)]
pub struct AacChannelRepairs(pub Vec<RepairedAacChannels>);

impl AacChannelRepairs {
    /// Whether nothing was repaired.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Say what was repaired: a warning log line each and a Warning
    /// `config` event scoped to the input or output, for the operator who
    /// reads the Events page rather than the journal.
    pub fn report(&self, events: &crate::manager::events::EventSender) {
        use crate::manager::events::{EventSeverity, category};
        for r in &self.0 {
            let message = r.message();
            tracing::warn!("{message}");
            let details = serde_json::json!({
                "error_code": "aac_channels_repaired",
                "field": r.field,
                "codec": r.codec,
                "was": r.was,
                "now": r.now,
            });
            if r.kind == "input" {
                events.emit_input_with_details(EventSeverity::Warning, category::CONFIG, message, &r.id, details);
            } else {
                events.emit_output_with_details(EventSeverity::Warning, category::CONFIG, message, &r.id, details);
            }
        }
    }
}

/// The channel count an AAC encoder of `codec` takes in place of
/// `channels`, which it has no mode for ([`aac_layout_refusal`]): HE-AAC v2
/// stereo, else 6 for 7 (the nearest below, which every receiver takes) and
/// 8 for 9-16. `None` when the encoder takes `channels`, or for a count
/// (0, past 16) earlier releases refused anyway.
fn aac_layout_repair(codec: &str, channels: u8) -> Option<u8> {
    aac_layout_refusal(codec, channels)?;
    match (codec, channels) {
        (_, 0) | (_, 17..) => None,
        ("he_aac_v2", _) => Some(2),
        (_, 7) => Some(6),
        _ => Some(8),
    }
}

/// Repair, in one input's or output's JSON, the AAC channel counts this
/// release refuses and earlier ones accepted: `audio_encode.channels: 7`
/// with `aac_lc` (the only count `audio_encode`'s own checks let through
/// that the AAC encoder has no mode for), and a `transcode` block's
/// `channels` beside an AAC `audio_encode` ([`aac_layout_refusal`]: 7 or
/// 9-16 with `aac_lc` / `he_aac_v1`, anything but 2 with `he_aac_v2`). Every
/// object of the entity that carries an `audio_encode` is looked at, with
/// the `transcode` beside it. Returns `(field, codec, was, now)` for each.
fn repair_aac_channels_in(value: &mut serde_json::Value, found: &mut Vec<(&'static str, String, u8, u8)>) {
    match value {
        serde_json::Value::Object(map) => {
            let codec = map
                .get("audio_encode")
                .and_then(|a| a.get("codec"))
                .and_then(|c| c.as_str())
                .map(str::to_owned);
            if let Some(codec) = codec {
                let channels = |v: Option<&serde_json::Value>| {
                    v.and_then(|b| b.get("channels")).and_then(|c| c.as_u64()).and_then(|c| u8::try_from(c).ok())
                };
                if codec == "aac_lc"
                    && let Some(was) = channels(map.get("audio_encode"))
                    && let Some(now) = aac_layout_repair(&codec, was)
                    && let Some(serde_json::Value::Object(ae)) = map.get_mut("audio_encode")
                {
                    ae.insert("channels".into(), now.into());
                    found.push(("audio_encode.channels", codec.clone(), was, now));
                }
                if let Some(was) = channels(map.get("transcode"))
                    && let Some(now) = aac_layout_repair(&codec, was)
                    && let Some(serde_json::Value::Object(tj)) = map.get_mut("transcode")
                {
                    tj.insert("channels".into(), now.into());
                    found.push(("transcode.channels", codec, was, now));
                }
            }
            for v in map.values_mut() {
                repair_aac_channels_in(v, found);
            }
        }
        serde_json::Value::Array(items) => {
            for v in items {
                repair_aac_channels_in(v, found);
            }
        }
        _ => {}
    }
}

/// Repair the AAC channel counts [`aac_layout_refusal`] began refusing in a
/// whole config, and say what changed.
///
/// Such a count used to pass validation, and the output (or the input's
/// transcode) then carried no audio: the AAC encoder has no 6.1 mode, none
/// past eight channels, and HE-AAC v2 takes stereo alone. Refused at load,
/// it turned the upgrade into a node that exits at boot — every flow down,
/// and no manager WebSocket to repair it over (an automated upgrade's boot
/// watchdog rolls back; a manual one leaves the node dead). Like
/// [`repair_hitless_slots`], every route that takes a whole config runs it
/// before validating — the load, `POST /api/v1/config/reload`,
/// `PUT /api/v1/config` and the WS `update_config`, the first two writing
/// the repair back to `config.json` — and the count is set to one the
/// encoder has ([`aac_layout_repair`]: 7 to 6, 9-16 to 8, HE-AAC v2 to 2),
/// so the audio flows from then on. The edits that name an input or an
/// output still refuse such a count: it is the operator's to fix there.
///
/// Each entity is repaired through its JSON, the form it is persisted in,
/// and only an entity with something to repair is read back from it.
pub fn repair_aac_channel_counts(config: &mut crate::config::models::AppConfig) -> AacChannelRepairs {
    let mut repaired = Vec::new();
    let mut note = |kind: &'static str, id: &str, found: Vec<(&'static str, String, u8, u8)>| {
        for (field, codec, was, now) in found {
            repaired.push(RepairedAacChannels { kind, id: id.to_owned(), field, codec, was, now });
        }
    };
    for input in &mut config.inputs {
        let Ok(mut v) = serde_json::to_value(&input.config) else {
            continue;
        };
        let mut found = Vec::new();
        repair_aac_channels_in(&mut v, &mut found);
        if found.is_empty() {
            continue;
        }
        match serde_json::from_value(v) {
            Ok(c) => {
                input.config = c;
                note("input", &input.id, found);
            }
            Err(e) => tracing::warn!("input '{}': could not repair its AAC channel count: {e}", input.id),
        }
    }
    for output in &mut config.outputs {
        let Ok(mut v) = serde_json::to_value(&*output) else {
            continue;
        };
        let mut found = Vec::new();
        repair_aac_channels_in(&mut v, &mut found);
        if found.is_empty() {
            continue;
        }
        match serde_json::from_value(v) {
            Ok(c) => {
                *output = c;
                note("output", output.id(), found);
            }
            Err(e) => tracing::warn!("output '{}': could not repair its AAC channel count: {e}", output.id()),
        }
    }
    AacChannelRepairs(repaired)
}

/// The `timeout_secs` an RTSP input takes: the manager form's range.
pub const RTSP_TIMEOUT_SECS: std::ops::RangeInclusive<u64> = 1..=300;

/// One RTSP input's `timeout_secs` [`repair_rtsp_inputs`] repaired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairedRtspTimeout {
    pub input_id: String,
    pub was: u64,
    pub now: u64,
}

/// What [`repair_rtsp_inputs`] changed in a whole config, and what it kept
/// and warns of.
#[derive(Debug, Default)]
pub struct RtspInputRepairs {
    /// `timeout_secs` outside [`RTSP_TIMEOUT_SECS`], set to its end.
    pub timeouts: Vec<RepairedRtspTimeout>,
    /// Inputs whose `rtsp_url` an edit naming them would refuse. Reported,
    /// not repaired — no rewrite of a URL keeps what it means (an
    /// `rtsps://` made `rtsp://` drops its TLS) — so not counted by
    /// [`RtspInputRepairs::is_empty`], which decides whether a repaired
    /// config is written back.
    pub url_problems: Vec<(String, crate::engine::input_rtsp::RtspUrlProblem)>,
}

impl RtspInputRepairs {
    /// Whether nothing was repaired.
    pub fn is_empty(&self) -> bool {
        self.timeouts.is_empty()
    }

    /// Say what was repaired and what was kept: a warning log line each and
    /// a Warning `config` event naming the input.
    pub fn report(&self, events: &crate::manager::events::EventSender) {
        use crate::manager::events::{EventSeverity, category};
        for t in &self.timeouts {
            let message = format!(
                "input '{}': timeout_secs {} is outside 1-300, so set to {}, the most time the bound \
                 allows. It now bounds the RTSP session setup (connection, DESCRIBE, SETUP, PLAY) and, \
                 once the session plays, the wait for each video or audio frame, past which the input \
                 retries; earlier releases read it nowhere. Set another value if that is not the one \
                 wanted.",
                t.input_id, t.was, t.now
            );
            tracing::warn!("{message}");
            events.emit_input_with_details(
                EventSeverity::Warning,
                category::CONFIG,
                message,
                &t.input_id,
                serde_json::json!({
                    "error_code": "rtsp_timeout_repaired",
                    "field": "timeout_secs",
                    "was": t.was,
                    "now": t.now,
                }),
            );
        }
        for (input_id, problem) in &self.url_problems {
            let message = format!(
                "input '{input_id}': {}. It is kept, and the input reports it and does not connect; \
                 an edit of the input is refused until it is changed.",
                problem.describe()
            );
            tracing::warn!("{message}");
            events.emit_input_with_details(
                EventSeverity::Warning,
                category::CONFIG,
                message,
                input_id,
                serde_json::json!({ "error_code": problem.error_code() }),
            );
        }
    }
}

/// Repair, in a whole config, the RTSP inputs whose `timeout_secs`
/// validation began refusing, and find those whose `rtsp_url` an edit
/// naming them refuses.
///
/// `timeout_secs` was read nowhere before it bounded the session setup, so
/// any value sat in configs harmlessly — 0 ("no timeout") or 600 from the
/// manager form, which checks nothing. Refused at load, it turned the
/// upgrade into a node that exits at boot, every flow down and no manager
/// WebSocket to repair it over. Like [`repair_aac_channel_counts`], every
/// route that takes a whole config runs this before validating — the load,
/// `POST /api/v1/config/reload`, `PUT /api/v1/config` and the WS
/// `update_config`, the first two writing the repair back to `config.json`
/// — and the value is set to 300, the end of [`RTSP_TIMEOUT_SECS`]. A
/// value past 300 is brought down to it; 0, which bounded nothing, is
/// given the most time the bound allows rather than its least: clamped to
/// 1, an input that played on a camera slow to answer — or over a
/// cellular or satellite path — stopped connecting at the upgrade.
///
/// An `rtsp_url` that is `rtsps://` or that url::Url cannot read has no
/// repair that keeps what it means, so the input is kept as it is and
/// reported ([`crate::engine::input_rtsp::RtspUrlProblem`]). The edits that
/// name an input still refuse both ([`validate_input_edit`]).
pub fn repair_rtsp_inputs(config: &mut crate::config::models::AppConfig) -> RtspInputRepairs {
    let mut repairs = RtspInputRepairs::default();
    for input in &mut config.inputs {
        let InputConfig::Rtsp(rtsp) = &mut input.config else {
            continue;
        };
        let was = rtsp.timeout_secs;
        if !RTSP_TIMEOUT_SECS.contains(&was) {
            let now = *RTSP_TIMEOUT_SECS.end();
            rtsp.timeout_secs = now;
            repairs.timeouts.push(RepairedRtspTimeout { input_id: input.id.clone(), was, now });
        }
        if let Some(problem) = crate::engine::input_rtsp::RtspUrlProblem::of(&rtsp.rtsp_url) {
            repairs.url_problems.push((input.id.clone(), problem));
        }
    }
    repairs
}

/// The Cargo feature a codec name needs, when this build lacks it.
///
/// Extracted alongside [`validate_encoder_codec_name`] so the mosaic gets the
/// same refusal an output gets. Naming `h264_qsv` on a build without
/// `video-encoder-qsv` has to fail at save time with a message naming the
/// rebuild — at flow start it is a wall that will not come up, and the operator
/// has no way to tell that from a bad address.
/// Coerce a persisted mosaic codec this build no longer accepts, and say so.
///
/// The refusals above are right for a *mutation*: `UpdateConfig` and the REST
/// flow routes validate before they persist, so a bad value is rejected with a
/// clean `command_ack` and never reaches disk. The **load** path has no such
/// luxury — `main.rs` turns a validation error into `return Err(e)` and the
/// process exits, and a node that will not start has no manager WebSocket, so
/// it cannot be repaired remotely.
///
/// Releases through v0.105.0 length-checked this field only — the value reached
/// nothing, which was the defect — so `"banana"` could be written through a
/// shipped build's API and is sitting in configs now. Falling those back to the
/// default and reporting them beats refusing to boot over a field that, until
/// this release, selected nothing.
#[cfg(feature = "multiviewer")]
pub fn repair_legacy_mosaic_codecs(
    config: &mut crate::config::models::AppConfig,
) -> Vec<(String, String)> {
    let mut repaired = Vec::new();
    for input in &mut config.inputs {
        if let crate::config::models::InputConfig::Mosaic(mosaic) = &mut input.config
            && (validate_encoder_codec_name(&mosaic.codec, "mosaic: codec").is_err()
                || encoder_backend_feature_missing(&mosaic.codec, "mosaic: codec").is_err())
        {
            let was = std::mem::replace(
                &mut mosaic.codec,
                crate::config::models::default_mosaic_codec(),
            );
            repaired.push((input.id.clone(), was));
        }
    }
    repaired
}

pub(crate) fn encoder_backend_feature_missing(codec: &str, context: &str) -> anyhow::Result<()> {
    let backend_feature: Option<&'static str> = match codec {
        "x264" => {
            if cfg!(feature = "video-encoder-x264") { None } else { Some("video-encoder-x264") }
        }
        "x265" => {
            if cfg!(feature = "video-encoder-x265") { None } else { Some("video-encoder-x265") }
        }
        "h264_nvenc" | "hevc_nvenc" => {
            if cfg!(feature = "video-encoder-nvenc") { None } else { Some("video-encoder-nvenc") }
        }
        "h264_qsv" | "hevc_qsv" => {
            if cfg!(feature = "video-encoder-qsv") { None } else { Some("video-encoder-qsv") }
        }
        "h264_vaapi" | "hevc_vaapi" => {
            if cfg!(feature = "video-encoder-vaapi") { None } else { Some("video-encoder-vaapi") }
        }
        "h264_rkmpp" | "hevc_rkmpp" => {
            if cfg!(feature = "video-encoder-rkmpp") { None } else { Some("video-encoder-rkmpp") }
        }
        "h264_auto" | "hevc_auto" | "auto" => {
            // Auto needs at least one encoder family in the build to land
            // somewhere. Reject only when nothing is present.
            if crate::engine::hardware_probe::any_video_encoder_compiled() {
                None
            } else {
                Some("video-encoder-x264 (or x265 / nvenc / qsv / vaapi / rkmpp)")
            }
        }
        _ => None,
    };
    if let Some(feat) = backend_feature {
        bail!(
            "{context} '{codec}' requires this edge to be built with the `{feat}` Cargo \
             feature; rebuild the edge or pick a codec whose backend is compiled in",
        );
    }
    Ok(())
}

fn validate_video_encode(
    enc: &crate::config::models::VideoEncodeConfig,
    context: &str,
) -> anyhow::Result<()> {
    validate_encoder_codec_name(&enc.codec, &format!("{context}: video_encode.codec"))?;
    // Reject codecs whose backend wasn't compiled into this build. Runtime
    // would surface a Critical event and passthrough the video anyway, but
    // that's confusing UX — catch it here so the manager's command_ack
    // carries a human-readable "rebuild with ..." message straight into
    // the modal error banner. Auto strings are deliberately exempt — they
    // resolve per-host at flow start, and a build that compiled in *any*
    // encoder (the typical case) will satisfy at least the SW fallback
    // libx264 / libx265 tail of the priority chain.
    encoder_backend_feature_missing(&enc.codec, &format!("{context}: video_encode.codec"))?;
    if let Some(w) = enc.width {
        if !(64..=7680).contains(&w) {
            bail!("{context}: video_encode.width must be 64..=7680, got {w}");
        }
        if w % 2 != 0 {
            bail!(
                "{context}: video_encode.width must be even (libx264/x265/HW encoders \
                 require chroma-aligned dimensions), got {w}"
            );
        }
    }
    if let Some(h) = enc.height {
        if !(64..=4320).contains(&h) {
            bail!("{context}: video_encode.height must be 64..=4320, got {h}");
        }
        if h % 2 != 0 {
            bail!(
                "{context}: video_encode.height must be even (libx264/x265/HW encoders \
                 require chroma-aligned dimensions), got {h}"
            );
        }
    }
    match (enc.fps_num, enc.fps_den) {
        (Some(_), None) | (None, Some(_)) => bail!(
            "{context}: video_encode.fps_num and fps_den must be set together"
        ),
        (Some(n), Some(d)) => {
            if n == 0 || d == 0 {
                bail!(
                    "{context}: video_encode.fps_num and fps_den must be non-zero (got {n}/{d})"
                );
            }
            // 1 fps up to 240 fps is the useful range for broadcast.
            let ratio = n as f64 / d as f64;
            if !(0.5..=240.0).contains(&ratio) {
                bail!("{context}: video_encode effective frame rate {ratio:.3} is out of range (0.5..=240)");
            }
        }
        (None, None) => {}
    }
    if let Some(b) = enc.bitrate_kbps
        && !(100..=100_000).contains(&b) {
            bail!("{context}: video_encode.bitrate_kbps must be 100..=100000, got {b}");
        }
    if let Some(g) = enc.gop_size
        && !(1..=600).contains(&g) {
            bail!("{context}: video_encode.gop_size must be 1..=600, got {g}");
        }
    if let Some(ref p) = enc.preset {
        match p.as_str() {
            "ultrafast" | "superfast" | "veryfast" | "faster" | "fast" | "medium"
            | "slow" | "slower" | "veryslow" => {}
            other => bail!(
                "{context}: video_encode.preset '{other}' is not recognised; \
                 expected one of ultrafast, superfast, veryfast, faster, fast, \
                 medium, slow, slower, veryslow"
            ),
        }
    }
    if let Some(ref pr) = enc.profile {
        match pr.as_str() {
            // H.264 profile names.
            "baseline" | "main" | "high" | "high10" | "high422" | "high444"
            // HEVC profile names. `main10` is HEVC Main 10 (4:2:0 10-bit
            // distribution); `main422-10` and `main422-10-intra` are
            // the canonical HEVC broadcast-contribution profiles
            // (4:2:2 10-bit). Operators copying configs from broadcast
            // contribution presets routinely use the hyphenated forms,
            // so accepting both keeps the manager UI ↔ ffmpeg ↔
            // codec-matrix doc story honest. The chroma/bit-depth
            // companion check below rejects mismatched combinations
            // (e.g. `main422-10` + chroma=yuv420p) with a precise
            // operator-facing message.
            | "main10"
            | "main422-10"
            | "main422-10-intra" => {}
            other => bail!(
                "{context}: video_encode.profile '{other}' is not recognised; \
                 expected one of baseline, main, high, high10, high422, high444, \
                 main10, main422-10, main422-10-intra"
            ),
        }
    }
    // ── chroma / bit depth ────────────────────────────────────────────
    let chroma_str: Option<&str> = enc.chroma.as_deref();
    if let Some(c) = chroma_str {
        match c {
            "yuv420p" | "yuv422p" | "yuv444p" => {}
            other => bail!(
                "{context}: video_encode.chroma '{other}' is not recognised; \
                 expected one of yuv420p, yuv422p, yuv444p"
            ),
        }
    }
    if let Some(bd) = enc.bit_depth
        && bd != 8 && bd != 10 {
            bail!(
                "{context}: video_encode.bit_depth must be 8 or 10, got {bd}"
            );
        }
    // NVENC backend restrictions — catch at validation time rather than
    // at encoder-open. Mirrors the runtime gates in
    // `video_engine/src/video_encoder.rs::open()` (lines 235-262).
    match (enc.codec.as_str(), chroma_str, enc.bit_depth) {
        ("h264_nvenc", _, Some(10)) => bail!(
            "{context}: h264_nvenc does not support 10-bit encoding; \
             use hevc_nvenc, x264, or x265 instead"
        ),
        ("h264_nvenc" | "hevc_nvenc", Some("yuv444p"), _) => bail!(
            "{context}: NVENC backends do not support chroma=yuv444p; \
             use x264 or x265 instead"
        ),
        ("h264_nvenc" | "hevc_nvenc", Some("yuv422p"), _) => bail!(
            "{context}: NVENC backends do not support chroma=yuv422p (NVENC is 4:2:0 / 4:4:4 only); \
             use hevc_vaapi (Intel iHD), x264, or x265 instead — or pick `hevc_auto` and let the resolver choose"
        ),
        _ => {}
    }
    // QSV backend restrictions — same shape as NVENC. h264_qsv is 8-bit
    // only (use hevc_qsv for 10-bit on supported Intel hardware), and
    // neither QSV variant supports 4:4:4 / 4:2:2 chroma in oneVPL today.
    match (enc.codec.as_str(), chroma_str, enc.bit_depth) {
        ("h264_qsv", _, Some(10)) => bail!(
            "{context}: h264_qsv does not support 10-bit encoding; \
             use hevc_qsv, x264, or x265 instead"
        ),
        ("h264_qsv" | "hevc_qsv", Some("yuv444p"), _) => bail!(
            "{context}: QSV backends do not support chroma=yuv444p; \
             use x264 or x265 instead"
        ),
        ("h264_qsv" | "hevc_qsv", Some("yuv422p"), _) => bail!(
            "{context}: QSV backends do not support chroma=yuv422p in oneVPL today; \
             use hevc_vaapi (Intel iHD), x264, or x265 instead — or pick `hevc_auto` and let the resolver choose"
        ),
        _ => {}
    }
    // VAAPI backend restrictions — h264_vaapi is 8-bit only (HEVC Main10
    // is the path to 10-bit, and only on Intel iHD; AMD's H.264 encoder
    // is 4:2:0 8-bit only across every VCN generation). Neither VAAPI
    // variant exposes 4:4:4 chroma through libva today.
    match (enc.codec.as_str(), chroma_str, enc.bit_depth) {
        ("h264_vaapi", _, Some(10)) => bail!(
            "{context}: h264_vaapi does not support 10-bit encoding; \
             use hevc_vaapi, x264, or x265 instead"
        ),
        ("h264_vaapi", Some("yuv422p"), _) => bail!(
            "{context}: h264_vaapi is 4:2:0 only on every implementation; \
             use hevc_vaapi (Intel iHD) or x264/x265 for 4:2:2 — or pick `hevc_auto` and let the resolver choose"
        ),
        ("h264_vaapi" | "hevc_vaapi", Some("yuv444p"), _) => bail!(
            "{context}: VAAPI backends do not support chroma=yuv444p (NV24 packer staged for follow-up); \
             use x264 or x265 instead"
        ),
        _ => {}
    }
    // RKMPP (Rockchip VPU) backend restrictions — BOTH h264_rkmpp and
    // hevc_rkmpp are 8-bit 4:2:0 ONLY (unlike VAAPI/QSV/NVENC, whose HEVC
    // variants allow 10-bit). The RK3568 / RK3588 VEPU has no 4:2:2, no
    // 4:4:4, and no 10-bit encode path (10-bit on RK3588 is decode-only).
    // Mirrors the runtime gate in `video_engine/src/video_encoder.rs::open()`
    // — this is what protects the "must not regress 10-bit" contract when an
    // operator explicitly selects RKMPP for a 10-bit / 4:2:2 flow.
    match (enc.codec.as_str(), chroma_str, enc.bit_depth) {
        ("h264_rkmpp" | "hevc_rkmpp", _, Some(10)) => bail!(
            "{context}: RKMPP encoders are 8-bit only (the Rockchip VEPU has no 10-bit encode path); \
             use x265 for 10-bit HEVC (or x264) — or pick `hevc_auto` / `h264_auto` and let the resolver choose"
        ),
        ("h264_rkmpp" | "hevc_rkmpp", Some("yuv422p"), _) => bail!(
            "{context}: RKMPP encoders are 4:2:0 only (the Rockchip VEPU is 4:2:0); \
             use x264 or x265 for 4:2:2 — or pick `hevc_auto` / `h264_auto`"
        ),
        ("h264_rkmpp" | "hevc_rkmpp", Some("yuv444p"), _) => bail!(
            "{context}: RKMPP encoders do not support chroma=yuv444p; use x264 or x265 instead"
        ),
        _ => {}
    }
    // Profile ↔ chroma/bit_depth compatibility.
    match (
        enc.profile.as_deref(),
        chroma_str.unwrap_or("yuv420p"),
        enc.bit_depth.unwrap_or(8),
    ) {
        (Some("high10"), _, 8) => bail!(
            "{context}: video_encode.profile=high10 requires bit_depth=10"
        ),
        (Some("main10"), _, 8) => bail!(
            "{context}: video_encode.profile=main10 requires bit_depth=10"
        ),
        (Some("high422"), "yuv420p", _) | (Some("high422"), "yuv444p", _) => bail!(
            "{context}: video_encode.profile=high422 requires chroma=yuv422p"
        ),
        (Some("high444"), "yuv420p", _) | (Some("high444"), "yuv422p", _) => bail!(
            "{context}: video_encode.profile=high444 requires chroma=yuv444p"
        ),
        // HEVC broadcast-contribution profile (4:2:2 10-bit). The
        // hyphenated form is the industry-canonical spelling used by
        // ffmpeg's libx265 wrapper and by HEVC contribution-grade
        // presets in the wild; accepting it lets operators copy real
        // contribution configs without a hand-edit. `chroma=yuv422p`
        // still carries the 4:2:2 plane layout — the profile string
        // is the bitstream identifier, not a chroma replacement.
        (Some("main422-10") | Some("main422-10-intra"), "yuv420p", _)
        | (Some("main422-10") | Some("main422-10-intra"), "yuv444p", _) => bail!(
            "{context}: video_encode.profile=main422-10 requires chroma=yuv422p"
        ),
        (Some("main422-10") | Some("main422-10-intra"), _, 8) => bail!(
            "{context}: video_encode.profile=main422-10 requires bit_depth=10"
        ),
        _ => {}
    }
    // ── scan ──────────────────────────────────────────────────────────
    // `interlaced` field-codes on H.264 only, and only on the backends
    // FFmpeg gives an interlaced tool (libx264 MBAFF, h264_nvenc / h264_qsv
    // field pictures).
    // `h264_auto` / `auto` are accepted: the resolver chain is walked for
    // the first backend that can, and falls back to progressive with a
    // Warning when none on the host can. An explicit backend that cannot
    // is refused here rather than failing every frame at flow start.
    if enc.scan == Some(crate::config::models::VideoScan::Interlaced) {
        match enc.codec.as_str() {
            "x264" | "h264_nvenc" | "h264_qsv" | "h264_auto" | "auto" => {}
            "h264_vaapi" | "h264_rkmpp" => bail!(
                "{context}: video_encode.scan=interlaced needs a backend that codes fields — \
                 {} ignores interlacing and would code progressive frames; use x264, \
                 h264_nvenc, h264_qsv or h264_auto",
                enc.codec
            ),
            other => bail!(
                "{context}: video_encode.scan=interlaced is H.264 only (no HEVC encoder \
                 codes field pictures), got codec '{other}'; use x264, h264_nvenc, \
                 h264_qsv or h264_auto"
            ),
        }
        // Each field of a 4:2:0 frame needs a whole number of chroma rows.
        let multiple = if chroma_str.unwrap_or("yuv420p") == "yuv420p" { 4 } else { 2 };
        if let Some(h) = enc.height
            && h % multiple != 0
        {
            bail!(
                "{context}: video_encode.scan=interlaced needs a height divisible by {multiple} \
                 (two fields of whole chroma rows), got {h}"
            );
        }
    }
    // ── rate control ──────────────────────────────────────────────────
    if let Some(ref rc) = enc.rate_control {
        match rc.as_str() {
            "vbr" | "cbr" | "crf" | "abr" => {}
            other => bail!(
                "{context}: video_encode.rate_control '{other}' is not recognised; \
                 expected one of vbr, cbr, crf, abr"
            ),
        }
    }
    if let Some(crf) = enc.crf
        && crf > 51 {
            bail!(
                "{context}: video_encode.crf must be 0..=51, got {crf}"
            );
        }
    if let Some(mb) = enc.max_bitrate_kbps {
        if !(100..=100_000).contains(&mb) {
            bail!(
                "{context}: video_encode.max_bitrate_kbps must be 100..=100000, got {mb}"
            );
        }
        if let Some(br) = enc.bitrate_kbps
            && mb < br {
                bail!(
                    "{context}: video_encode.max_bitrate_kbps ({mb}) must be >= bitrate_kbps ({br})"
                );
            }
    }
    // ── frame structure ───────────────────────────────────────────────
    if let Some(bf) = enc.bframes
        && bf > 16 {
            bail!("{context}: video_encode.bframes must be 0..=16, got {bf}");
        }
    if let Some(rf) = enc.refs
        && !(1..=16).contains(&rf) {
            bail!("{context}: video_encode.refs must be 1..=16, got {rf}");
        }
    if let Some(ref lv) = enc.level {
        if lv.len() > 8 {
            bail!(
                "{context}: video_encode.level string too long (max 8 chars)"
            );
        }
        if !lv.chars().all(|c| c.is_ascii_digit() || c == '.') {
            bail!(
                "{context}: video_encode.level must contain only digits and '.', got '{lv}'"
            );
        }
    }
    // `tune` vocabulary is per-backend: x264 / x265 share one table, NVENC has
    // its own, and QSV / VAAPI expose no `tune` option at all.
    //
    // Validation stays permissive over the union, because `*_auto` resolves its
    // backend per-host at flow start — a tune legal for the x264 this host picks
    // may be illegal for the NVENC another host picks, and neither is knowable
    // here. `video_encode_util::sanitise_tune` drops an incompatible tune (with
    // a warning) once the backend is known, so no config can reach
    // `avcodec_open2` with a tune that backend would reject.
    if let Some(ref t) = enc.tune {
        match t.as_str() {
            // Empty string = unset (encoder default).
            "" => {}
            // libx264 / libx265.
            "zerolatency" | "film" | "animation" | "grain" | "stillimage" | "fastdecode"
            | "psnr" | "ssim" => {}
            // NVENC. Previously unrepresentable: an NVENC operator could not
            // name a tune their encoder actually understands.
            "hq" | "ll" | "ull" | "lossless" => {}
            other => bail!(
                "{context}: video_encode.tune '{other}' is not recognised; \
                 expected one of (empty), zerolatency, film, animation, grain, \
                 stillimage, fastdecode, psnr, ssim (libx264/libx265), \
                 or hq, ll, ull, lossless (NVENC)"
            ),
        }
    }
    // ── colour metadata ───────────────────────────────────────────────
    if let Some(ref p) = enc.color_primaries {
        match p.as_str() {
            "" | "bt709" | "bt2020" | "smpte170m" | "smpte240m" | "bt470m" | "bt470bg" => {}
            other => bail!(
                "{context}: video_encode.color_primaries '{other}' is not recognised"
            ),
        }
    }
    if let Some(ref t) = enc.color_transfer {
        match t.as_str() {
            "" | "bt709" | "smpte170m" | "smpte2084" | "pq" | "arib-std-b67" | "hlg"
            | "bt2020-10" | "bt2020-12" => {}
            other => bail!(
                "{context}: video_encode.color_transfer '{other}' is not recognised"
            ),
        }
    }
    if let Some(ref m) = enc.color_matrix {
        match m.as_str() {
            "" | "bt709" | "bt2020nc" | "bt2020c" | "smpte170m" | "smpte240m" => {}
            other => bail!(
                "{context}: video_encode.color_matrix '{other}' is not recognised"
            ),
        }
    }
    if let Some(ref r) = enc.color_range {
        match r.as_str() {
            "" | "tv" | "limited" | "mpeg" | "pc" | "full" | "jpeg" => {}
            other => bail!(
                "{context}: video_encode.color_range '{other}' is not recognised; \
                 expected one of tv, pc"
            ),
        }
    }
    if let Some(pid) = enc.source_video_pid
        && !(0x0010..=0x1FFE).contains(&pid) {
            bail!(
                "{context}: video_encode.source_video_pid 0x{pid:04X} out of range; must be in 0x0010..=0x1FFE"
            );
        }
    Ok(())
}

/// Validate an `audio_encode` block. Each output type passes its allowed
/// codec set so we can reject invalid combinations (e.g. Opus on RTMP)
/// at config load time rather than at output start time.
/// Why an AAC encoder of `codec` cannot open at `channels`, or `None` when it
/// can (or `codec` is not AAC). fdk-aac has a channel mode for 1-6 and 8
/// channels (`aac_codec::ChannelMode::from_channels`), none for 7 (6.1) or
/// past eight, and HE-AAC v2's parametric stereo takes stereo alone. Such a
/// count used to pass validation and leave the output with no audio and a
/// Critical `audio_encode` event at its first frame.
fn aac_layout_refusal(codec: &str, channels: u8) -> Option<String> {
    match codec {
        "aac_lc" | "he_aac_v1" if !matches!(channels, 1..=6 | 8) => Some(format!(
            "{channels} has no {codec} encoder mode: AAC encodes 1-6 (mono to 5.1) or 8 (7.1) channels{}",
            if channels == 7 { "; use 6 or 8" } else { "" }
        )),
        "he_aac_v2" if channels != 2 => Some(format!(
            "{channels} has no he_aac_v2 encoder mode: parametric stereo encodes 2 channels"
        )),
        _ => None,
    }
}

/// The `transcode` block's `channels`, which the AAC encoder `enc` names
/// opens at (the block wins over `audio_encode.channels`), refused when the
/// encoder has no mode for it ([`aac_layout_refusal`]).
fn validate_transcode_aac_layout(
    enc: Option<&crate::config::models::AudioEncodeConfig>,
    tj: &crate::engine::audio_transcode::TranscodeJson,
    context: &str,
) -> Result<()> {
    if let (Some(enc), Some(ch)) = (enc, tj.channels)
        && let Some(why) = aac_layout_refusal(&enc.codec, ch)
    {
        bail!("{context}.channels {why}");
    }
    Ok(())
}

fn validate_audio_encode(
    enc: &crate::config::models::AudioEncodeConfig,
    allowed_codecs: &[&str],
    context: &str,
) -> Result<()> {
    if !allowed_codecs.contains(&enc.codec.as_str()) {
        bail!(
            "{context}: audio_encode.codec '{}' is not allowed for this output; allowed: {:?}",
            enc.codec,
            allowed_codecs
        );
    }

    // AC-3 PMT carriage choice: meaningful for an AC-3 target only.
    // Accepting it on another codec would be a silent no-op. Checked ahead
    // of the s302m branch below, which returns early: an s302m block with
    // `ts_signalling` used to pass.
    if enc.ts_signalling.is_some() && enc.codec != "ac3" {
        bail!(
            "{context}: audio_encode.ts_signalling only applies to codec=ac3 (it selects \
             the AC-3 PMT carriage), got codec={}",
            enc.codec
        );
    }

    // SMPTE 302M is a lossless wrap, not an encoder — it has a different
    // field set than the compressed codecs and must be checked apart.
    if enc.codec == "s302m" {
        if enc.bitrate_kbps.is_some() {
            bail!(
                "{context}: audio_encode.bitrate_kbps is not applicable to s302m \
                 (302M is a lossless PCM wrap, not a compressed codec)"
            );
        }
        if let Some(sr) = enc.sample_rate
            && sr != 48_000 {
                bail!(
                    "{context}: audio_encode.sample_rate must be 48000 for s302m, got {sr}"
                );
            }
        if let Some(ch) = enc.channels
            && !matches!(ch, 2 | 4 | 6 | 8) {
                bail!(
                    "{context}: audio_encode.channels must be 2, 4, 6, or 8 for s302m \
                     (SMPTE 302M-2007), got {ch}"
                );
            }
        return Ok(());
    }

    if let Some(br) = enc.bitrate_kbps
        && !(16..=512).contains(&br) {
            bail!(
                "{context}: audio_encode.bitrate_kbps must be 16..=512, got {}",
                br
            );
        }
    if let Some(sr) = enc.sample_rate {
        const ALLOWED_SR: &[u32] = &[8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000];
        if !ALLOWED_SR.contains(&sr) {
            bail!(
                "{context}: audio_encode.sample_rate must be one of {:?}, got {}",
                ALLOWED_SR,
                sr
            );
        }
    }
    if let Some(ch) = enc.channels {
        // fdk-aac supports up to 8 channels (7.1) for AAC-LC. HE-AAC v1/v2
        // and Opus are limited to 1-2 channels. MP2/AC-3 support up to 6.
        let max_ch: u8 = match enc.codec.as_str() {
            "aac_lc" => 8,
            "ac3" => 6,
            _ => 2, // he_aac_v1, he_aac_v2, opus, mp2
        };
        if ch == 0 || ch > max_ch {
            bail!(
                "{context}: audio_encode.channels must be 1-{max_ch} for {}, got {}",
                enc.codec, ch
            );
        }
        if let Some(why) = aac_layout_refusal(&enc.codec, ch) {
            bail!("{context}: audio_encode.channels {why}");
        }
        // HE-AAC v2 (Parametric Stereo) requires stereo input — libfdk_aac
        // hard-rejects mono. Catch this at config-load so the operator
        // sees a precise error in the modal banner instead of a critical
        // event after flow start.
        if enc.codec == "he_aac_v2" && ch != 2 {
            bail!(
                "{context}: audio_encode.codec=he_aac_v2 requires channels=2 (Parametric Stereo); \
                 mono / multichannel inputs must use aac_lc or he_aac_v1"
            );
        }
    }
    // Opus-specific knobs — silently ignored on every other codec, but
    // explicitly rejected on a non-Opus codec so the operator sees the
    // setting was wrong instead of running with default Opus behaviour.
    let opus_set =
        enc.opus_vbr_mode.is_some()
            || enc.opus_fec
            || enc.opus_dtx
            || enc.opus_frame_duration_ms.is_some();
    if opus_set && enc.codec != "opus" {
        bail!(
            "{context}: audio_encode.opus_* fields only apply to codec=opus, got codec={}",
            enc.codec
        );
    }
    if let Some(ref m) = enc.opus_vbr_mode
        && !matches!(m.as_str(), "vbr" | "cbr") {
            bail!(
                "{context}: audio_encode.opus_vbr_mode must be 'vbr' or 'cbr', got '{m}'"
            );
        }
    if let Some(d) = enc.opus_frame_duration_ms
        && !matches!(d, 5 | 10 | 20 | 40 | 60) {
            bail!(
                "{context}: audio_encode.opus_frame_duration_ms must be one of 5, 10, 20, 40, 60, got {d}"
            );
        }
    // Source PID override: must sit in the user-PID range; reserved
    // system PIDs (0x0000..=0x000F) and the NULL PID (0x1FFF) refused.
    if let Some(pid) = enc.source_audio_pid
        && !(0x0010..=0x1FFE).contains(&pid) {
            bail!(
                "{context}: audio_encode.source_audio_pid 0x{pid:04X} out of range; must be in 0x0010..=0x1FFE"
            );
        }
    Ok(())
}

/// Refuse `audio_encode.ts_signalling` where no TS audio replacer runs, so
/// the setting cannot be saved as a silent no-op: HLS always signals AC-3
/// the ATSC way (Apple HLS / hls.js expect 0x81), and the PCM inputs
/// (ST 2110-30 / -31, `rtp_audio`, SDI, MXL audio) build their TS with the
/// shared muxer rather than the replacer.
fn reject_ts_signalling(
    enc: &crate::config::models::AudioEncodeConfig,
    context: &str,
    why: &str,
) -> Result<()> {
    if enc.ts_signalling.is_some() {
        bail!("{context}: audio_encode.ts_signalling is not supported here — {why}");
    }
    Ok(())
}

/// TS-carrying inputs accept the same audio codec set as TS outputs — Opus
/// has no standard MPEG-TS mapping, so it is excluded.
const TS_INPUT_AUDIO_CODECS: &[&str] = &["aac_lc", "he_aac_v1", "he_aac_v2", "mp2", "ac3"];

/// Codecs a PCM-only input (ST 2110-30, `rtp_audio`) may set on
/// `audio_encode` to convert its PCM-RTP into MPEG-TS. Same set as
/// [`TS_INPUT_AUDIO_CODECS`] plus `s302m` — SMPTE 302M-in-TS is a
/// lossless PCM-preserving wrap, not really an "encoder", but it shares
/// the same `audio_encode` config slot because the semantics (PCM in →
/// TS out) are identical from the operator's point of view.
const PCM_INPUT_AUDIO_CODECS: &[&str] =
    &["aac_lc", "he_aac_v1", "he_aac_v2", "mp2", "ac3", "s302m"];

/// ST 2110-31 (AES3 transparent) carries SMPTE 337M sub-frames that cannot
/// be decoded to linear PCM without a 337M parser. The only valid
/// `audio_encode` on -31 is `s302m`, which wraps the AES3 bytes in a
/// SMPTE 302M private PES bit-for-bit — no decode, no re-encode.
const AES3_INPUT_AUDIO_CODECS: &[&str] = &["s302m"];

/// Apply the standard Group-A (TS-carrying input) transcoding validation:
/// video_encode + audio_encode + transcode. All three are optional; any
/// combination may be set or unset. The upstream audio shape is unknown at
/// config-load time (codec and channel count come from the live stream), so
/// transcode validation uses the deferred variant.
fn validate_input_transcode_group_a(
    audio_encode: Option<&crate::config::models::AudioEncodeConfig>,
    transcode: Option<&crate::engine::audio_transcode::TranscodeJson>,
    video_encode: Option<&crate::config::models::VideoEncodeConfig>,
    label: &str,
) -> Result<()> {
    if let Some(ve) = video_encode {
        validate_video_encode(ve, label)?;
    }
    if let Some(ae) = audio_encode {
        validate_audio_encode(ae, TS_INPUT_AUDIO_CODECS, label)?;
    }
    if let Some(tj) = transcode {
        validate_transcode_block_deferred(tj, &format!("{label} transcode"))?;
        validate_transcode_aac_layout(audio_encode, tj, &format!("{label} transcode"))?;
    }
    Ok(())
}

/// [`validate_output`], plus what only a route that writes the output
/// refuses: a bonded output whose `encryption_key` is set and that has a
/// RIST leg ([`validate_bond_key_covers_legs`]). Called by `POST` /
/// `PUT /api/v1/outputs` and the WS `create_output`, `update_output` and
/// `add_output`; a whole config is held to it only for the bonded outputs it
/// adds or changes ([`validate_changed_bond_legs`]).
pub fn validate_output_edit(output: &OutputConfig) -> Result<()> {
    validate_output(output)?;
    if let OutputConfig::Bonded(c) = output {
        validate_bond_key_covers_legs(
            c.encryption_key.as_deref(),
            &c.paths,
            &format!("bonded output '{}'", c.id),
        )?;
    }
    Ok(())
}

/// Validates a single output configuration.
///
/// For **RTP** outputs: checks that the output ID is non-empty, validates `dest_addr`
/// as a socket address, validates the optional `bind_addr`, and checks any FEC encode
/// parameters.
///
/// For **SRT** outputs: checks that the output ID is non-empty, validates `local_addr`
/// as a socket address, checks SRT mode-specific requirements (caller/rendezvous need
/// `remote_addr`), validates passphrase and AES key length, and validates the optional
/// redundancy configuration.
///
/// # Errors
///
/// Returns an error describing the first validation failure encountered.
pub fn validate_output(output: &OutputConfig) -> Result<()> {
    validate_output_with_input(output, None)?;
    validate_output_interface_bindings(output)?;
    validate_output_egress_buffer(output)?;
    validate_output_epoch_lock(output)?;
    validate_pid_overrides(
        output_pid_overrides(output),
        "output pid_overrides",
        false, // Outputs that go through TsMuxer (RTMP/HLS/CMAF/WebRTC) don't expose pid_overrides; the TS-native ones (RTP/UDP/SRT/RIST) can carry MPTS.
    )?;
    check_multi_program_transcode_combo(
        output_pid_overrides(output),
        output_audio_encode(output),
        output_video_encode(output),
        "output",
    )?;
    Ok(())
}

/// Validate every `interface_binding` field reachable from an
/// `OutputConfig`. Walked once per output so the per-variant validators
/// don't need to learn about the new field. Mirrors
/// `validate_input_interface_bindings`.
fn validate_output_interface_bindings(output: &OutputConfig) -> Result<()> {
    match output {
        OutputConfig::Rtp(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (RTP)", c.id))?;
            }
            if let Some(red) = &c.redundancy
                && let Some(b) = &red.interface_binding {
                    validate_interface_binding(b, &format!("output '{}' (RTP leg 2)", c.id))?;
                }
        }
        OutputConfig::Udp(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (UDP)", c.id))?;
            }
        }
        OutputConfig::Srt(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (SRT)", c.id))?;
            }
            if let Some(red) = &c.redundancy
                && let Some(b) = &red.interface_binding {
                    validate_interface_binding(b, &format!("output '{}' (SRT leg 2)", c.id))?;
                }
            if let Some(bonding) = &c.bonding {
                for (i, ep) in bonding.endpoints.iter().enumerate() {
                    if let Some(b) = &ep.interface_binding {
                        validate_interface_binding(
                            b,
                            &format!("output '{}' (SRT bonding endpoint {i})", c.id),
                        )?;
                    }
                }
            }
        }
        OutputConfig::Rist(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (RIST)", c.id))?;
            }
        }
        OutputConfig::St2110_30(c) | OutputConfig::St2110_31(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (ST 2110 audio)", c.id))?;
            }
        }
        OutputConfig::St2110_40(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (ST 2110-40)", c.id))?;
            }
        }
        OutputConfig::St2110_20(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (ST 2110-20)", c.id))?;
            }
        }
        OutputConfig::St2110_23(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (ST 2110-23)", c.id))?;
            }
        }
        OutputConfig::RtpAudio(c) => {
            if let Some(b) = &c.interface_binding {
                validate_interface_binding(b, &format!("output '{}' (rtp_audio)", c.id))?;
            }
        }
        // RTMP / HLS / CMAF / WebRTC / Display are out of Phase 1 scope.
        _ => {}
    }
    Ok(())
}

/// Validate the egress pacing knobs (`egress_pacing` + `egress_buffer_ms`)
/// on the compressed UDP/RTP outputs. The buffer setpoint is bounded
/// 20–2000 ms (the wire-emit servo clamps to the same range; rejecting
/// out-of-range here gives the operator an explicit error instead of a
/// silent clamp) and is only meaningful in `servo` mode — the cushion is
/// seeded by the servo's leaky bucket, so accepting it under `forward` /
/// `pcr` would be a silent no-op (exactly the trap this validation exists
/// to prevent). All other output types ignore both fields (the wire emitter
/// only runs on UDP/RTP). Walked once per output, mirroring
/// [`validate_output_interface_bindings`].
fn validate_output_egress_buffer(output: &OutputConfig) -> Result<()> {
    let (pacing, val, label) = match output {
        OutputConfig::Rtp(c) => (
            c.egress_pacing,
            c.egress_buffer_ms,
            format!("output '{}' (RTP)", c.id),
        ),
        OutputConfig::Udp(c) => (
            c.egress_pacing,
            c.egress_buffer_ms,
            format!("output '{}' (UDP)", c.id),
        ),
        _ => return Ok(()),
    };
    if let Some(ms) = val {
        if pacing != Some(EgressPacingMode::Servo) {
            bail!(
                "{label}: egress_buffer_ms requires egress_pacing = \"servo\" \
                 (the de-jitter cushion only exists in servo mode; under \
                 forward/pcr pacing it would be a silent no-op)"
            );
        }
        if !(20..=2000).contains(&ms) {
            bail!("{label}: egress_buffer_ms must be 20-2000 ms, got {ms}");
        }
    }
    Ok(())
}

/// Validate the `epoch_lock` block on the compressed UDP/RTP outputs.
///
/// Two rules, both guarding against a silent no-op rather than a crash —
/// epoch lock that isn't actually working looks exactly like epoch lock
/// that is, until someone measures two nodes against each other.
///
/// 1. **`egress_pacing` must be an explicit `"pcr"`.** That is the only
///    mode where `wire_emit` owns release timing and consults the anchor.
///    Under `forward` nothing re-paces; under `servo` the leaky bucket is
///    a rate regulator with ±5 % authority, not a phase actuator. Unset
///    (`auto`) is rejected too, even though it *can* resolve to `pcr`:
///    it only does so for flows with a bonded input, so accepting it here
///    would make the feature silently depend on unrelated flow shape.
///
/// 2. **The offset must be in range.** Below
///    [`MIN_EPOCH_LOCK_OFFSET_MS`] there is no room for even a LAN
///    receive path and every node sits at a permanent deficit; above
///    [`MAX_EPOCH_LOCK_OFFSET_MS`] the wire-emit queue is not sized to
///    hold the backlog.
///
/// The remaining requirement — that the flow's master clock is
/// epoch-locked — cannot be checked here, because outputs are validated
/// independently of any flow. It is enforced in [`validate_flow`] via
/// [`validate_flow_epoch_lock`].
fn validate_output_epoch_lock(output: &OutputConfig) -> Result<()> {
    let (pacing, epoch, label) = match output {
        OutputConfig::Rtp(c) => (
            c.egress_pacing,
            c.epoch_lock.as_ref(),
            format!("output '{}' (RTP)", c.id),
        ),
        OutputConfig::Udp(c) => (
            c.egress_pacing,
            c.epoch_lock.as_ref(),
            format!("output '{}' (UDP)", c.id),
        ),
        _ => return Ok(()),
    };
    let Some(epoch) = epoch else { return Ok(()) };

    if pacing != Some(EgressPacingMode::Pcr) {
        bail!(
            "{label}: epoch_lock requires an explicit egress_pacing = \"pcr\" \
             (got {}). Only PCR pacing lets the wire emitter own release \
             timing; under forward pacing nothing re-paces and the epoch \
             anchor would be a silent no-op, and servo pacing regulates rate, \
             not phase. \"auto\" is rejected because it resolves to pcr only \
             for bonded-input flows",
            match pacing {
                Some(m) => format!("\"{}\"", m.as_str()),
                None => "unset (auto)".to_string(),
            }
        );
    }

    let ms = epoch.egress_offset_ms;
    if !(MIN_EPOCH_LOCK_OFFSET_MS..=MAX_EPOCH_LOCK_OFFSET_MS).contains(&ms) {
        bail!(
            "{label}: epoch_lock.egress_offset_ms must be \
             {MIN_EPOCH_LOCK_OFFSET_MS}-{MAX_EPOCH_LOCK_OFFSET_MS} ms, got {ms}"
        );
    }

    if let Some(g) = epoch.group_label.as_deref()
        && g.len() > 64 {
            bail!("{label}: epoch_lock.group_label must be at most 64 characters");
        }

    // `wire_emit` latches "the first PCR-bearing PID this emitter ever
    // saw". Two members joining an MPTS at different byte offsets can
    // therefore latch *different programs* and misalign by seconds while
    // every other check passes. Require the ambiguity to be removed —
    // either the output down-selects to a single program, or the operator
    // names the PCR PID explicitly.
    let program_number = match output {
        OutputConfig::Rtp(c) => c.program_number,
        OutputConfig::Udp(c) => c.program_number,
        _ => None,
    };
    if program_number.is_none() && epoch.pcr_pid.is_none() {
        bail!(
            "{label}: epoch_lock requires an unambiguous PCR PID — set \
             program_number on the output (down-selects to a single \
             program) or epoch_lock.pcr_pid explicitly. Without it the wire \
             emitter anchors on whichever PCR-bearing PID it happens to see \
             first, and two members joining a multi-program source at \
             different byte offsets can latch different programs"
        );
    }
    if let Some(pid) = epoch.pcr_pid
        && pid >= 0x1FFF {
            bail!("{label}: epoch_lock.pcr_pid must be < 0x1FFF (0x1FFF is the null PID)");
        }
    Ok(())
}

/// Does this output carry an `epoch_lock` block? Only the two
/// wire-emit-paced output types can.
fn output_has_epoch_lock(output: &OutputConfig) -> bool {
    match output {
        OutputConfig::Rtp(c) => c.epoch_lock.is_some(),
        OutputConfig::Udp(c) => c.epoch_lock.is_some(),
        _ => false,
    }
}

/// Is this input's PCR **content-invariant** — i.e. would two independent
/// nodes fed the identical source stamp the identical PCR on the identical
/// content?
///
/// This is the load-bearing precondition for cross-node alignment, and it
/// is the one PR #83 got backwards. It required `master_clock.kind = "ptp"`,
/// which *forces* muxer mode on, and rejected `passthrough`, which is one
/// of the two paths that actually work.
///
/// In muxer mode `engine::ts_pts_rewriter::rewrite_pcr_value` seeds its
/// anchor **once**, from `master_now - PCR_PREROLL_27MHZ`, at the moment
/// *this node's* ingest path delivered the first PCR — and thereafter
/// free-runs on source deltas. The emitted PCR therefore carries this
/// node's ingest latency as a fixed additive term, which is exactly the
/// quantity alignment must cancel. Measured: two rewriters sharing one
/// master clock (a hypothetical perfect PTP, zero clock offset), fed
/// identical bytes with a 120 ms ingest-latency difference, emitted PCRs
/// 120.000 ms apart on every packet.
///
/// Returns the operator-facing reason on rejection.
fn input_pcr_is_content_invariant(input: &InputConfig) -> Result<(), String> {
    // `passthrough_clock: true` makes `input_post_process` skip the
    // rewriter entirely, so out_pcr == src_pcr byte-for-byte.
    let passthrough = match input {
        InputConfig::Srt(c) => c.passthrough_clock,
        InputConfig::Udp(c) => c.passthrough_clock,
        InputConfig::Rtp(c) => c.passthrough_clock,
        InputConfig::Rist(c) => c.passthrough_clock,
        // A bonded input never builds an `InputPostProcess` at all, so
        // source PCR is republished verbatim with nothing to configure.
        InputConfig::Bonded(_) => return Ok(()),
        _ => {
            return Err(format!(
                "input type '{}' cannot carry an epoch-locked output: only \
                 srt / udp / rtp / rist (with passthrough_clock) and bonded \
                 inputs republish the source PCR unchanged. Locally \
                 originated sources (test_pattern, media_player, replay, \
                 sdi, webrtc, rtmp, rtsp) are not carrying the same content \
                 as another node in the first place, and ST 2110 / MXL \
                 essence is raster-paced rather than PCR-paced",
                input.type_name()
            ))
        }
    };
    if passthrough == Some(true) {
        Ok(())
    } else {
        Err(
            "requires passthrough_clock: true. In the default muxer mode the \
             PES/PCR rewriter anchors output PCR to THIS node's wall clock at \
             the first PCR it saw, so the emitted PCR carries this node's own \
             ingest latency and two nodes can never agree on it. Note the \
             trade-off: passthrough_clock also disables PES PTS regeneration \
             and the discontinuity bridge on this input"
                .to_string(),
        )
    }
}

/// Cross-object precondition for epoch lock: does this flow present a
/// content-invariant PCR to its outputs, and is the output itself one that
/// can be aligned?
///
/// Exposed (rather than private to `validate_config`) so that every path
/// which can attach an epoch-locked output to a flow runs the same
/// predicate — the per-entity WS/REST validators cannot see both halves,
/// and `resolve_flow` is the engine-side chokepoint.
pub fn validate_flow_epoch_lock(
    flow: &FlowConfig,
    inputs: &[&InputDefinition],
    outputs: &[&OutputConfig],
) -> Result<()> {
    // Only relevant if some output on this flow actually asks for it.
    if !outputs.iter().any(|o| output_has_epoch_lock(o)) {
        return Ok(());
    }

    // Two independent encoders do not produce the same bitstream, so a
    // transcoded output can never be aligned with a peer's — no amount of
    // release-timing accuracy fixes that.
    for out in outputs.iter().filter(|o| output_has_epoch_lock(o)) {
        let (has_video, has_audio, cbr_pad) = match out {
            OutputConfig::Rtp(c) => (
                c.video_encode.is_some(),
                c.audio_encode.is_some() || c.transcode.is_some(),
                c.cbr_pad_to_kbps.is_some(),
            ),
            OutputConfig::Udp(c) => (
                c.video_encode.is_some(),
                c.audio_encode.is_some() || c.transcode.is_some(),
                c.cbr_pad_to_kbps.is_some(),
            ),
            _ => continue,
        };
        if has_video || has_audio {
            bail!(
                "Flow '{}': output '{}' has epoch_lock together with \
                 transcoding. Two independent encoders do not produce the \
                 same bitstream, so aligned release timing cannot make two \
                 nodes interchangeable — remove video_encode / audio_encode \
                 / transcode, or remove epoch_lock",
                flow.id,
                out.id()
            );
        }
        // Null padding is generated against each node's own monotonic
        // clock, so the two byte streams diverge between PCRs even when
        // every PCR-bearing datagram is aligned.
        if cbr_pad {
            bail!(
                "Flow '{}': output '{}' has epoch_lock together with \
                 cbr_pad_to_kbps. The null padder seeds its budget from \
                 this node's own clock, so the inter-PCR byte streams \
                 diverge between members even when every PCR lands together",
                flow.id,
                out.id()
            );
        }
    }

    // A Take re-anchors the source timeline, and two nodes cannot be
    // relied on to Take the same content at the same moment.
    if inputs.len() != 1 {
        bail!(
            "Flow '{}': epoch_lock requires exactly one input (got {}). A \
             multi-input switcher re-anchors on every Take, and two members \
             taking independently are not carrying the same content",
            flow.id,
            inputs.len()
        );
    }
    // The assembler runs its own master-clock-anchored rewriter, seeded by
    // whichever slot happened to arrive first at *this* node.
    if flow.assembly.is_some() {
        bail!(
            "Flow '{}': epoch_lock is not supported on an assembled \
             (PID-bus) flow — the assembler re-stamps PCR from its own \
             anchor, seeded by this node's slot fan-in order",
            flow.id
        );
    }

    for def in inputs {
        if let Err(why) = input_pcr_is_content_invariant(&def.config) {
            bail!(
                "Flow '{}': input '{}' cannot feed an epoch-locked output — {}",
                flow.id,
                def.id,
                why
            );
        }
    }

    Ok(())
}

/// Validates the optional `group` tag on an output. Returns an error if the
/// group string exceeds 64 characters. Used by [`validate_output_with_input`].
fn validate_output_group(group: Option<&str>, output_id: &str) -> Result<()> {
    if let Some(g) = group
        && g.len() > 64 {
            bail!(
                "Output '{}': group tag must be at most 64 characters",
                output_id
            );
        }
    Ok(())
}

/// Like [`validate_output`] but additionally takes the parent flow's
/// upstream audio shape (sample_rate, bit_depth, channels) when the input is
/// itself an uncompressed audio source. Used by `validate_flow` so transcode
/// channel-map presets are checked against the actual upstream channel count
/// rather than the output's own declared channels.
pub fn validate_output_with_input(
    output: &OutputConfig,
    upstream_audio: Option<(u32, u8, u8)>,
) -> Result<()> {
    validate_output_group(output.group(), output.id())?;
    match output {
        OutputConfig::Rtp(rtp) => {
            validate_id(&rtp.id, "RTP output")?;
            validate_name(&rtp.name, "RTP output")?;
            validate_program_number(rtp.program_number, &format!("RTP output '{}'", rtp.id))?;
            validate_pid_map(rtp.pid_map.as_ref(), &format!("RTP output '{}'", rtp.id))?;
            validate_socket_addr(&rtp.dest_addr, "RTP output dest_addr")?;
            if let Some(ref bind) = rtp.bind_addr {
                validate_socket_addr(bind, "RTP output bind_addr")?;
            }
            if let Some(ref iface) = rtp.interface_addr {
                validate_ip_addr(iface, "RTP output interface_addr")?;
            }
            if let Some(ref fec) = rtp.fec_encode {
                validate_fec(fec)?;
            }
            // Validate address family consistency
            validate_rtp_output_addr_family(rtp)?;
            // Validate DSCP value
            if rtp.dscp > 63 {
                bail!("RTP output '{}': DSCP must be 0-63, got {}", rtp.id, rtp.dscp);
            }
            // Validate 2022-7 redundancy (leg 2)
            if let Some(ref red) = rtp.redundancy {
                validate_socket_addr(&red.dest_addr, "RTP output redundancy dest_addr")?;
                if let Some(ref bind) = red.bind_addr {
                    validate_socket_addr(bind, "RTP output redundancy bind_addr")?;
                }
                if let Some(ref iface) = red.interface_addr {
                    validate_ip_addr(iface, "RTP output redundancy interface_addr")?;
                }
                if let Some(dscp) = red.dscp
                    && dscp > 63 {
                        bail!("RTP output '{}' redundancy: DSCP must be 0-63, got {}", rtp.id, dscp);
                    }
                // Validate address family consistency between legs
                let leg1: SocketAddr = rtp.dest_addr.parse()?;
                let leg2: SocketAddr = red.dest_addr.parse()?;
                if leg1.is_ipv4() != leg2.is_ipv4() {
                    bail!("RTP output '{}' redundancy: leg 1 ({}) and leg 2 ({}) must use the same address family", rtp.id, rtp.dest_addr, red.dest_addr);
                }
            }
            if let Some(ref enc) = rtp.audio_encode {
                if rtp.redundancy.is_some() {
                    bail!(
                        "RTP output '{}': audio_encode is not yet supported with SMPTE 2022-7 redundancy",
                        rtp.id
                    );
                }
                if rtp.fec_encode.is_some() {
                    bail!(
                        "RTP output '{}': audio_encode is not yet supported with SMPTE 2022-1 FEC encode",
                        rtp.id
                    );
                }
                validate_audio_encode(
                    enc,
                    &["aac_lc", "he_aac_v1", "he_aac_v2", "mp2", "ac3"],
                    &format!("RTP output '{}'", rtp.id),
                )?;
            }
            if let Some(ref tj) = rtp.transcode {
                if rtp.audio_encode.is_none() {
                    bail!(
                        "RTP output '{}': transcode has no effect without audio_encode set",
                        rtp.id
                    );
                }
                validate_transcode_block_deferred(
                    tj,
                    &format!("RTP output '{}' transcode", rtp.id),
                )?;
                validate_transcode_aac_layout(
                    rtp.audio_encode.as_ref(),
                    tj,
                    &format!("RTP output '{}' transcode", rtp.id),
                )?;
            }
            if let Some(ref enc) = rtp.video_encode {
                if rtp.redundancy.is_some() {
                    bail!(
                        "RTP output '{}': video_encode is not yet supported with SMPTE 2022-7 redundancy",
                        rtp.id
                    );
                }
                if rtp.fec_encode.is_some() {
                    bail!(
                        "RTP output '{}': video_encode is not yet supported with SMPTE 2022-1 FEC encode",
                        rtp.id
                    );
                }
                validate_video_encode(enc, &format!("RTP output '{}'", rtp.id))?;
            }
            validate_cbr_pad_to_kbps(
                rtp.cbr_pad_to_kbps,
                rtp.audio_encode.as_ref().and_then(|a| a.bitrate_kbps),
                rtp.video_encode.as_ref().and_then(|v| v.bitrate_kbps),
                &format!("RTP output '{}'", rtp.id),
            )?;
        }
        OutputConfig::Udp(udp) => {
            validate_id(&udp.id, "UDP output")?;
            validate_name(&udp.name, "UDP output")?;
            validate_program_number(udp.program_number, &format!("UDP output '{}'", udp.id))?;
            validate_pid_map(udp.pid_map.as_ref(), &format!("UDP output '{}'", udp.id))?;
            if udp.pid_map.is_some() && udp.transport_mode.as_deref() == Some("audio_302m") {
                bail!(
                    "UDP output '{}': pid_map is incompatible with transport_mode 'audio_302m'",
                    udp.id
                );
            }
            validate_socket_addr(&udp.dest_addr, "UDP output dest_addr")?;
            if let Some(ref bind) = udp.bind_addr {
                validate_socket_addr(bind, "UDP output bind_addr")?;
            }
            if let Some(ref iface) = udp.interface_addr {
                validate_ip_addr(iface, "UDP output interface_addr")?;
            }
            if udp.dscp > 63 {
                bail!("UDP output '{}': DSCP must be 0-63, got {}", udp.id, udp.dscp);
            }
            if let Some(ref tm) = udp.transport_mode {
                if !matches!(tm.as_str(), "ts" | "audio_302m") {
                    bail!(
                        "UDP output '{}': transport_mode must be 'ts' or 'audio_302m', got '{}'",
                        udp.id,
                        tm
                    );
                }
                if tm == "audio_302m" && udp.program_number.is_some() {
                    bail!(
                        "UDP output '{}': transport_mode 'audio_302m' is incompatible with program_number",
                        udp.id
                    );
                }
            }
            if let Some(ref enc) = udp.audio_encode {
                if udp.transport_mode.as_deref() == Some("audio_302m") {
                    bail!(
                        "UDP output '{}': audio_encode is incompatible with transport_mode 'audio_302m'",
                        udp.id
                    );
                }
                validate_audio_encode(
                    enc,
                    &["aac_lc", "he_aac_v1", "he_aac_v2", "mp2", "ac3"],
                    &format!("UDP output '{}'", udp.id),
                )?;
            }
            if let Some(ref tj) = udp.transcode {
                if udp.audio_encode.is_none() {
                    bail!(
                        "UDP output '{}': transcode has no effect without audio_encode set",
                        udp.id
                    );
                }
                validate_transcode_block_deferred(
                    tj,
                    &format!("UDP output '{}' transcode", udp.id),
                )?;
                validate_transcode_aac_layout(
                    udp.audio_encode.as_ref(),
                    tj,
                    &format!("UDP output '{}' transcode", udp.id),
                )?;
            }
            if let Some(ref enc) = udp.video_encode {
                if udp.transport_mode.as_deref() == Some("audio_302m") {
                    bail!(
                        "UDP output '{}': video_encode is incompatible with transport_mode 'audio_302m'",
                        udp.id
                    );
                }
                validate_video_encode(enc, &format!("UDP output '{}'", udp.id))?;
            }
            validate_cbr_pad_to_kbps(
                udp.cbr_pad_to_kbps,
                udp.audio_encode.as_ref().and_then(|a| a.bitrate_kbps),
                udp.video_encode.as_ref().and_then(|v| v.bitrate_kbps),
                &format!("UDP output '{}'", udp.id),
            )?;
        }
        OutputConfig::Srt(srt) => {
            validate_id(&srt.id, "SRT output")?;
            validate_name(&srt.name, "SRT output")?;
            validate_webrtc_compatible(
                srt.webrtc_compatible,
                srt.video_encode.as_ref(),
                &format!("SRT output '{}'", srt.id),
            )?;
            validate_program_number(srt.program_number, &format!("SRT output '{}'", srt.id))?;
            validate_pid_map(srt.pid_map.as_ref(), &format!("SRT output '{}'", srt.id))?;
            if srt.pid_map.is_some() && srt.transport_mode.as_deref() == Some("audio_302m") {
                bail!(
                    "SRT output '{}': pid_map is incompatible with transport_mode 'audio_302m'",
                    srt.id
                );
            }
            match srt.mode {
                SrtMode::Listener | SrtMode::Rendezvous => {
                    let addr = srt.local_addr.as_deref()
                        .ok_or_else(|| anyhow::anyhow!("SRT output local_addr is required for {:?} mode", srt.mode))?;
                    validate_socket_addr(addr, "SRT output local_addr")?;
                }
                SrtMode::Caller => {
                    if let Some(ref addr) = srt.local_addr {
                        validate_socket_addr(addr, "SRT output local_addr")?;
                        reject_srt_caller_self_connect(
                            addr,
                            srt.remote_addr.as_deref(),
                            &format!("SRT output '{}'", srt.id),
                        )?;
                    }
                }
            }
            if let Some(ref ext) = srt.external_address {
                if !matches!(srt.mode, SrtMode::Listener) {
                    bail!(
                        "SRT output '{}': external_address is only meaningful in listener mode, got {:?}",
                        srt.id, srt.mode
                    );
                }
                validate_socket_addr(ext, &format!("SRT output '{}' external_address", srt.id))?;
            }
            validate_srt_common(
                &srt.mode, &srt.remote_addr,
                srt.passphrase.as_deref(), srt.aes_key_len, srt.crypto_mode.as_deref(),
                srt.max_rexmit_bw, srt.stream_id.as_deref(), srt.packet_filter.as_deref(),
                srt.max_bw, srt.overhead_bw, srt.flight_flag_size,
                srt.send_buffer_size, srt.recv_buffer_size, srt.ip_tos,
                srt.retransmit_algo.as_deref(), srt.send_drop_delay, srt.loss_max_ttl,
                srt.km_refresh_rate, srt.km_pre_announce, srt.payload_size,
                srt.mss, srt.ip_ttl,
                "SRT output",
            )?;
            if srt.redundancy.is_some() && srt.bonding.is_some() {
                bail!(
                    "SRT output '{}': `redundancy` and `bonding` are mutually exclusive (bonding is libsrt-native SMPTE 2022-7 / primary-backup; redundancy is the app-layer fallback)",
                    srt.id
                );
            }
            if let Some(ref red) = srt.redundancy {
                validate_srt_redundancy(red, "SRT output")?;
                // The hold belongs to the input's merger: an output duplicates
                // to both legs and merges nothing.
                if red.path_differential_ms.is_some() {
                    bail!(
                        "SRT output '{}': redundancy.path_differential_ms applies only to an \
                         SRT input, whose merger holds the legs' packets; an output sends to \
                         both legs and holds nothing",
                        srt.id
                    );
                }
            }
            if let Some(ref bond) = srt.bonding {
                validate_srt_bonding(bond, &srt.mode, &format!("SRT output '{}'", srt.id))?;
            }
            if let Some(ref tm) = srt.transport_mode {
                if !matches!(tm.as_str(), "ts" | "audio_302m") {
                    bail!(
                        "SRT output '{}': transport_mode must be 'ts' or 'audio_302m', got '{}'",
                        srt.id,
                        tm
                    );
                }
                if tm == "audio_302m" {
                    if srt.packet_filter.is_some() {
                        bail!(
                            "SRT output '{}': transport_mode 'audio_302m' is incompatible with packet_filter (FEC)",
                            srt.id
                        );
                    }
                    if srt.program_number.is_some() {
                        bail!(
                            "SRT output '{}': transport_mode 'audio_302m' is incompatible with program_number",
                            srt.id
                        );
                    }
                    if srt.redundancy.is_some() {
                        bail!(
                            "SRT output '{}': transport_mode 'audio_302m' is incompatible with SMPTE 2022-7 redundancy",
                            srt.id
                        );
                    }
                }
            }
            if let Some(ref enc) = srt.audio_encode {
                if srt.transport_mode.as_deref() == Some("audio_302m") {
                    bail!(
                        "SRT output '{}': audio_encode is incompatible with transport_mode 'audio_302m'",
                        srt.id
                    );
                }
                if srt.redundancy.is_some() {
                    bail!(
                        "SRT output '{}': audio_encode is not yet supported with SMPTE 2022-7 redundancy",
                        srt.id
                    );
                }
                if srt.packet_filter.is_some() {
                    bail!(
                        "SRT output '{}': audio_encode is not yet supported with SRT FEC (packet_filter)",
                        srt.id
                    );
                }
                validate_audio_encode(
                    enc,
                    &["aac_lc", "he_aac_v1", "he_aac_v2", "mp2", "ac3"],
                    &format!("SRT output '{}'", srt.id),
                )?;
            }
            if let Some(ref tj) = srt.transcode {
                if srt.audio_encode.is_none() {
                    bail!(
                        "SRT output '{}': transcode has no effect without audio_encode set",
                        srt.id
                    );
                }
                validate_transcode_block_deferred(
                    tj,
                    &format!("SRT output '{}' transcode", srt.id),
                )?;
                validate_transcode_aac_layout(
                    srt.audio_encode.as_ref(),
                    tj,
                    &format!("SRT output '{}' transcode", srt.id),
                )?;
            }
            if let Some(ref enc) = srt.video_encode {
                if srt.transport_mode.as_deref() == Some("audio_302m") {
                    bail!(
                        "SRT output '{}': video_encode is incompatible with transport_mode 'audio_302m'",
                        srt.id
                    );
                }
                if srt.redundancy.is_some() {
                    bail!(
                        "SRT output '{}': video_encode is not yet supported with SMPTE 2022-7 redundancy",
                        srt.id
                    );
                }
                if srt.packet_filter.is_some() {
                    bail!(
                        "SRT output '{}': video_encode is not yet supported with SRT FEC (packet_filter)",
                        srt.id
                    );
                }
                validate_video_encode(enc, &format!("SRT output '{}'", srt.id))?;
            }
            validate_cbr_pad_to_kbps(
                srt.cbr_pad_to_kbps,
                srt.audio_encode.as_ref().and_then(|a| a.bitrate_kbps),
                srt.video_encode.as_ref().and_then(|v| v.bitrate_kbps),
                &format!("SRT output '{}'", srt.id),
            )?;
        }
        OutputConfig::Rist(rist) => {
            validate_rist_output(rist)?;
        }
        OutputConfig::Rtmp(rtmp) => {
            validate_id(&rtmp.id, "RTMP output")?;
            validate_name(&rtmp.name, "RTMP output")?;
            validate_program_number(rtmp.program_number, &format!("RTMP output '{}'", rtmp.id))?;
            if !rtmp.dest_url.starts_with("rtmp://") && !rtmp.dest_url.starts_with("rtmps://") {
                bail!("RTMP output '{}': dest_url must start with rtmp:// or rtmps://", rtmp.id);
            }
            if rtmp.dest_url.len() > 2048 {
                bail!("RTMP output '{}': dest_url must be at most 2048 characters", rtmp.id);
            }
            ::url::Url::parse(&rtmp.dest_url).map_err(|e| {
                anyhow::anyhow!("RTMP output '{}': dest_url is malformed: {e}", rtmp.id)
            })?;
            if rtmp.stream_key.is_empty() {
                bail!("RTMP output '{}': stream_key cannot be empty", rtmp.id);
            }
            if rtmp.stream_key.len() > 256 {
                bail!("RTMP output '{}': stream_key must be at most 256 characters", rtmp.id);
            }
            if rtmp.reconnect_delay_secs == 0 {
                bail!("RTMP output '{}': reconnect_delay_secs must be > 0", rtmp.id);
            }
            if let Some(ref enc) = rtmp.audio_encode {
                validate_audio_encode(
                    enc,
                    &["aac_lc", "he_aac_v1", "he_aac_v2"],
                    &format!("RTMP output '{}'", rtmp.id),
                )?;
            }
            if let Some(ref tj) = rtmp.transcode {
                if rtmp.audio_encode.is_none() {
                    bail!(
                        "RTMP output '{}': transcode has no effect without audio_encode set",
                        rtmp.id
                    );
                }
                validate_transcode_block_deferred(
                    tj,
                    &format!("RTMP output '{}' transcode", rtmp.id),
                )?;
                validate_transcode_aac_layout(
                    rtmp.audio_encode.as_ref(),
                    tj,
                    &format!("RTMP output '{}' transcode", rtmp.id),
                )?;
            }
            if let Some(ref enc) = rtmp.video_encode {
                validate_video_encode(enc, &format!("RTMP output '{}'", rtmp.id))?;
            }
        }
        OutputConfig::Hls(hls) => {
            validate_id(&hls.id, "HLS output")?;
            validate_name(&hls.name, "HLS output")?;
            validate_program_number(hls.program_number, &format!("HLS output '{}'", hls.id))?;
            validate_pid_map(hls.pid_map.as_ref(), &format!("HLS output '{}'", hls.id))?;
            if !hls.ingest_url.starts_with("http://") && !hls.ingest_url.starts_with("https://") {
                bail!("HLS output '{}': ingest_url must start with http:// or https://", hls.id);
            }
            // The HLS uploader has no TLS. We ACCEPT https:// at validation so an
            // existing config still loads (rejecting here would fail the whole
            // config load), but the uploader refuses to transmit over cleartext
            // at runtime (see engine::output_hls::http_put) so the bearer token
            // is never sent unencrypted. Surface the misconfiguration at load.
            if hls.ingest_url.starts_with("https://") {
                tracing::warn!(
                    "SECURITY: HLS output '{}' uses https:// but the HLS uploader has no TLS — \
                     uploads will be refused at runtime to avoid sending the auth_token in cleartext. \
                     Use http:// to a trusted network, or terminate TLS at a local reverse proxy.",
                    hls.id
                );
            }
            if hls.ingest_url.len() > 2048 {
                bail!("HLS output '{}': ingest_url must be at most 2048 characters", hls.id);
            }
            // HLS segments are pushed via raw HTTP PUT with the URL inlined into the
            // request line. CRLF or other ASCII control bytes would allow header
            // injection / request smuggling against the ingest server.
            if hls.ingest_url.chars().any(|c| c.is_ascii_control()) {
                bail!(
                    "HLS output '{}': ingest_url must not contain ASCII control characters",
                    hls.id
                );
            }
            ::url::Url::parse(&hls.ingest_url).map_err(|e| {
                anyhow::anyhow!("HLS output '{}': ingest_url is malformed: {e}", hls.id)
            })?;
            if let Some(ref token) = hls.auth_token {
                if token.len() > 4096 {
                    bail!("HLS output '{}': auth_token must be at most 4096 characters", hls.id);
                }
                // Bearer tokens are inlined into the Authorization header — reject
                // control or whitespace bytes that could inject extra headers.
                if token.chars().any(|c| c.is_ascii_control() || c.is_whitespace()) {
                    bail!(
                        "HLS output '{}': auth_token must not contain control or whitespace characters",
                        hls.id
                    );
                }
            }
            if hls.segment_duration_secs < 0.5 || hls.segment_duration_secs > 10.0 {
                bail!(
                    "HLS output '{}': segment_duration_secs must be 0.5-10.0, got {}",
                    hls.id, hls.segment_duration_secs
                );
            }
            if hls.max_segments == 0 || hls.max_segments > 30 {
                bail!("HLS output '{}': max_segments must be 1-30, got {}", hls.id, hls.max_segments);
            }
            if let Some(ref enc) = hls.audio_encode {
                validate_audio_encode(
                    enc,
                    &["aac_lc", "he_aac_v1", "he_aac_v2", "mp2", "ac3"],
                    &format!("HLS output '{}'", hls.id),
                )?;
                reject_ts_signalling(
                    enc,
                    &format!("HLS output '{}'", hls.id),
                    "HLS always signals AC-3 the ATSC way (stream_type 0x81), which is what \
                     Apple HLS and hls.js expect",
                )?;
            }
            if let Some(ref tj) = hls.transcode {
                if hls.audio_encode.is_none() {
                    bail!(
                        "HLS output '{}': transcode has no effect without audio_encode set",
                        hls.id
                    );
                }
                validate_transcode_block_deferred(
                    tj,
                    &format!("HLS output '{}' transcode", hls.id),
                )?;
                validate_transcode_aac_layout(
                    hls.audio_encode.as_ref(),
                    tj,
                    &format!("HLS output '{}' transcode", hls.id),
                )?;
            }
        }
        OutputConfig::Cmaf(cmaf) => {
            fn validate_cenc_block(
                cenc: &crate::config::models::CencConfig,
                ctx: &str,
            ) -> anyhow::Result<()> {
                fn check_hex(s: &str, expected: usize, label: &str, ctx: &str) -> anyhow::Result<()> {
                    if s.len() != expected {
                        anyhow::bail!(
                            "{ctx}: encryption.{label} must be exactly {expected} hex characters, got {}",
                            s.len()
                        );
                    }
                    if !s.chars().all(|c| c.is_ascii_hexdigit()) {
                        anyhow::bail!("{ctx}: encryption.{label} must be hex-only");
                    }
                    Ok(())
                }
                check_hex(&cenc.key_id, 32, "key_id", ctx)?;
                check_hex(&cenc.key, 32, "key", ctx)?;
                match cenc.scheme.as_str() {
                    "cenc" | "cbcs" => {}
                    _ => anyhow::bail!(
                        "{ctx}: encryption.scheme must be \"cenc\" or \"cbcs\", got \"{}\"",
                        cenc.scheme
                    ),
                }
                for (i, pssh_hex) in cenc.pssh_boxes.iter().enumerate() {
                    if pssh_hex.len() % 2 != 0
                        || !pssh_hex.chars().all(|c| c.is_ascii_hexdigit())
                    {
                        anyhow::bail!("{ctx}: encryption.pssh_boxes[{i}] must be even-length hex");
                    }
                    let bytes_len = pssh_hex.len() / 2;
                    if !(32..=4096).contains(&bytes_len) {
                        anyhow::bail!(
                            "{ctx}: encryption.pssh_boxes[{i}] must decode to 32..=4096 bytes"
                        );
                    }
                    // Sanity-check fourcc at bytes 4..8.
                    let b4 = u8::from_str_radix(&pssh_hex[8..10], 16).unwrap_or(0);
                    let b5 = u8::from_str_radix(&pssh_hex[10..12], 16).unwrap_or(0);
                    let b6 = u8::from_str_radix(&pssh_hex[12..14], 16).unwrap_or(0);
                    let b7 = u8::from_str_radix(&pssh_hex[14..16], 16).unwrap_or(0);
                    if &[b4, b5, b6, b7] != b"pssh" {
                        anyhow::bail!(
                            "{ctx}: encryption.pssh_boxes[{i}] is not a valid pssh box (fourcc mismatch)"
                        );
                    }
                }
                Ok(())
            }
            validate_id(&cmaf.id, "CMAF output")?;
            validate_name(&cmaf.name, "CMAF output")?;
            validate_program_number(cmaf.program_number, &format!("CMAF output '{}'", cmaf.id))?;
            if !cmaf.ingest_url.starts_with("http://") && !cmaf.ingest_url.starts_with("https://") {
                bail!(
                    "CMAF output '{}': ingest_url must start with http:// or https://",
                    cmaf.id
                );
            }
            if cmaf.ingest_url.len() > 2048 {
                bail!(
                    "CMAF output '{}': ingest_url must be at most 2048 characters",
                    cmaf.id
                );
            }
            // The URL is inlined into the HTTP request — reject CRLF / other
            // control bytes that would permit header injection.
            if cmaf.ingest_url.chars().any(|c| c.is_ascii_control()) {
                bail!(
                    "CMAF output '{}': ingest_url must not contain ASCII control characters",
                    cmaf.id
                );
            }
            if let Some(ref token) = cmaf.auth_token {
                if token.len() > 4096 {
                    bail!(
                        "CMAF output '{}': auth_token must be at most 4096 characters",
                        cmaf.id
                    );
                }
                if token.chars().any(|c| c.is_ascii_control() || c.is_whitespace()) {
                    bail!(
                        "CMAF output '{}': auth_token must not contain control or whitespace characters",
                        cmaf.id
                    );
                }
            }
            if cmaf.segment_duration_secs < 1.0 || cmaf.segment_duration_secs > 10.0 {
                bail!(
                    "CMAF output '{}': segment_duration_secs must be 1.0-10.0, got {}",
                    cmaf.id, cmaf.segment_duration_secs
                );
            }
            if cmaf.max_segments == 0 || cmaf.max_segments > 30 {
                bail!(
                    "CMAF output '{}': max_segments must be 1-30, got {}",
                    cmaf.id, cmaf.max_segments
                );
            }
            if let Some(w) = cmaf.dvr_window_secs {
                if !w.is_finite() || w < 1.0 {
                    bail!(
                        "CMAF output '{}': dvr_window_secs must be >= 1.0, got {}",
                        cmaf.id, w
                    );
                }
                // Bound the derived entry count, not the raw window: a long
                // window with long segments is cheap, it is entries that cost.
                let derived = (w / cmaf.segment_duration_secs).ceil() as usize;
                if derived > crate::config::models::MAX_PLAYLIST_SEGMENTS {
                    bail!(
                        "CMAF output '{}': dvr_window_secs {} over segment_duration_secs {} derives {} playlist entries, above the {} cap. Every viewer refetches the whole playlist each segment, so lengthen segment_duration_secs or shorten the window.",
                        cmaf.id,
                        w,
                        cmaf.segment_duration_secs,
                        derived,
                        crate::config::models::MAX_PLAYLIST_SEGMENTS
                    );
                }
            }
            if cmaf.manifests.is_empty() {
                bail!(
                    "CMAF output '{}': manifests must be a non-empty subset of [\"hls\",\"dash\"]",
                    cmaf.id
                );
            }
            let mut seen_manifests = std::collections::HashSet::new();
            for m in &cmaf.manifests {
                if !seen_manifests.insert(m.as_str()) {
                    bail!(
                        "CMAF output '{}': duplicate manifest entry '{}'",
                        cmaf.id, m
                    );
                }
                match m.as_str() {
                    "hls" | "dash" => {}
                    other => {
                        bail!(
                            "CMAF output '{}': manifest entry '{}' must be \"hls\" or \"dash\"",
                            cmaf.id, other
                        );
                    }
                }
            }
            if cmaf.low_latency
                && (cmaf.chunk_duration_ms < 100 || cmaf.chunk_duration_ms > 2000)
            {
                bail!(
                    "CMAF output '{}': chunk_duration_ms must be 100-2000 when low_latency is true, got {}",
                    cmaf.id, cmaf.chunk_duration_ms
                );
            }
            if let Some(ref th) = cmaf.thumbnails {
                if th.interval_secs < 1 || th.interval_secs > 30 {
                    bail!(
                        "CMAF output '{}': thumbnails.interval_secs must be 1-30, got {}",
                        cmaf.id, th.interval_secs
                    );
                }
                if th.frames_per_sheet < 1 || th.frames_per_sheet > 200 {
                    bail!(
                        "CMAF output '{}': thumbnails.frames_per_sheet must be 1-200, got {}",
                        cmaf.id, th.frames_per_sheet
                    );
                }
                if th.width < 64 || th.width > 640 {
                    bail!(
                        "CMAF output '{}': thumbnails.width must be 64-640, got {}",
                        cmaf.id, th.width
                    );
                }
                if th.height < 36 || th.height > 360 {
                    bail!(
                        "CMAF output '{}': thumbnails.height must be 36-360, got {}",
                        cmaf.id, th.height
                    );
                }
                // A sheet wider than a common maximum texture size is refused
                // outright by browsers on the Android hardware this targets,
                // and a refused image is a preview that shows nothing with no
                // error anywhere. 10 columns is the layout; bound the product.
                const MAX_SHEET_PX: u32 = 4096;
                const SHEET_COLUMNS: u32 = 10;
                let sheet_width = th.width * SHEET_COLUMNS;
                if sheet_width > MAX_SHEET_PX {
                    bail!(
                        "CMAF output '{}': thumbnails.width {} makes a {} px sheet, over the \
                         {} px many mobile GPUs will decode; use {} or less",
                        cmaf.id,
                        th.width,
                        sheet_width,
                        MAX_SHEET_PX,
                        MAX_SHEET_PX / SHEET_COLUMNS
                    );
                }
                // Both axes hit the same limit. A tall sheet is the easier one
                // to reach by accident, because it grows with `frames_per_sheet`
                // rather than with a field named in pixels.
                let rows = th.frames_per_sheet.div_ceil(SHEET_COLUMNS);
                let sheet_height = rows * th.height;
                if sheet_height > MAX_SHEET_PX {
                    bail!(
                        "CMAF output '{}': thumbnails.frames_per_sheet {} at height {} makes \
                         a {} px tall sheet, over the {} px many mobile GPUs will decode; \
                         lower either",
                        cmaf.id,
                        th.frames_per_sheet,
                        th.height,
                        sheet_height,
                        MAX_SHEET_PX
                    );
                }
                // A sheet is only published once it is full, so the newest
                // `interval_secs * frames_per_sheet` of the window has no
                // picture. Sized past the window itself, the index never
                // describes anything the player can still seek to — a scrub
                // bar that shows a preview nowhere, which is the symptom the
                // track exists to remove.
                let window_secs = cmaf
                    .dvr_window_secs
                    .unwrap_or(cmaf.max_segments as f64 * cmaf.segment_duration_secs);
                let sheet_lag_secs = f64::from(th.interval_secs * th.frames_per_sheet);
                if sheet_lag_secs >= window_secs {
                    bail!(
                        "CMAF output '{}': thumbnails.interval_secs {} x frames_per_sheet {} \
                         is {:.0} s of lag before the first sheet is published, but the \
                         playlist window is only {:.0} s — no sheet would ever describe a \
                         segment the playlist still lists. Lower either, or raise \
                         dvr_window_secs",
                        cmaf.id,
                        th.interval_secs,
                        th.frames_per_sheet,
                        sheet_lag_secs,
                        window_secs
                    );
                }
            }
            if let Some(ref cenc) = cmaf.encryption {
                validate_cenc_block(cenc, &format!("CMAF output '{}'", cmaf.id))?;
                // The low-latency path does not encrypt. Its chunks come from
                // `fmp4::build_segment_chunk`, which writes no senc/saiz/saio
                // and applies no CENC transform — so with `low_latency` set,
                // the media goes out in the clear while `state.cenc` is
                // initialised, "CENC active" is logged, and every surface says
                // the output is encrypted.
                //
                // Refused rather than warned: a configuration whose security
                // property silently does not hold is worse than one that will
                // not start, and an operator who wanted DRM would rather be
                // told now than discover it from a packet capture. See
                // bilbycast-edge#135 — closing this properly means encrypting
                // the chunks, at which point this check goes away.
                if cmaf.low_latency {
                    bail!(
                        "CMAF output '{}': encryption is not applied on the low-latency path — \
                         its chunks are written unencrypted. Use low_latency = false for an \
                         encrypted output, or drop `encryption` if low latency matters more.",
                        cmaf.id
                    );
                }
            }
            if let Some(ref enc) = cmaf.audio_encode {
                validate_audio_encode(
                    enc,
                    &["aac_lc", "he_aac_v1", "he_aac_v2"],
                    &format!("CMAF output '{}'", cmaf.id),
                )?;
            }
            if let Some(ref tj) = cmaf.transcode {
                if cmaf.audio_encode.is_none() {
                    bail!(
                        "CMAF output '{}': transcode has no effect without audio_encode set",
                        cmaf.id
                    );
                }
                validate_transcode_block_deferred(
                    tj,
                    &format!("CMAF output '{}' transcode", cmaf.id),
                )?;
                validate_transcode_aac_layout(
                    cmaf.audio_encode.as_ref(),
                    tj,
                    &format!("CMAF output '{}' transcode", cmaf.id),
                )?;
            }
            if let Some(ref ve) = cmaf.video_encode {
                // Checked BEFORE the generic validator, because this reason
                // holds on every build: it is about what the CMAF re-encoder
                // can resolve, not about which backends were compiled in.
                //
                // The CMAF re-encoder resolves no `*_auto` alias: its codec
                // match in `engine::cmaf::encode::VideoReencoder::new` lists
                // the explicit backends and bails on anything else. The
                // general validator accepts the aliases, so a CMAF output
                // carrying one passed here and then failed at flow start —
                // raising a Critical event and, worse, carrying on with the
                // re-encoder unset, i.e. publishing the SOURCE encoding under
                // a config that says it is being re-encoded.
                if matches!(ve.codec.as_str(), "h264_auto" | "hevc_auto" | "auto") {
                    bail!(
                        "CMAF output '{}': video_encode.codec '{}' is not resolvable here — \
                         a CMAF output needs an explicit backend (x264, x265, h264_nvenc, \
                         hevc_nvenc, h264_qsv, hevc_qsv, h264_vaapi, hevc_vaapi, h264_rkmpp, \
                         hevc_rkmpp), because the CMAF re-encoder does not resolve the \
                         `*_auto` aliases",
                        cmaf.id, ve.codec
                    );
                }
                validate_video_encode(ve, &format!("CMAF output '{}'", cmaf.id))?;
            }
        }
        OutputConfig::Webrtc(webrtc) => {
            validate_id(&webrtc.id, "WebRTC output")?;
            validate_name(&webrtc.name, "WebRTC output")?;
            validate_program_number(webrtc.program_number, &format!("WebRTC output '{}'", webrtc.id))?;
            match webrtc.mode {
                crate::config::models::WebrtcOutputMode::WhipClient => {
                    let url = webrtc.whip_url.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("WebRTC output '{}': whip_url is required for whip_client mode", webrtc.id)
                    })?;
                    if !url.starts_with("http://") && !url.starts_with("https://") {
                        bail!("WebRTC output '{}': whip_url must start with http:// or https://", webrtc.id);
                    }
                    if url.len() > 2048 {
                        bail!("WebRTC output '{}': whip_url must be at most 2048 characters", webrtc.id);
                    }
                }
                crate::config::models::WebrtcOutputMode::WhepServer => {
                    if let Some(max) = webrtc.max_viewers
                        && (max == 0 || max > 100) {
                            bail!("WebRTC output '{}': max_viewers must be 1-100, got {}", webrtc.id, max);
                        }
                }
            }
            if let Some(ref token) = webrtc.bearer_token
                && token.len() > 4096 {
                    bail!("WebRTC output '{}': bearer_token must be at most 4096 characters", webrtc.id);
                }
            if let Some(ref fp) = webrtc.cert_fingerprint {
                crate::util::tls::canonicalise_fingerprint(fp).map_err(|e| {
                    anyhow::anyhow!("WebRTC output '{}': cert_fingerprint: {}", webrtc.id, e)
                })?;
            }
            if let Some(ref ip) = webrtc.public_ip
                && ip.parse::<std::net::IpAddr>().is_err() {
                    bail!("WebRTC output '{}': invalid public_ip '{}'", webrtc.id, ip);
                }
            if let Some(ref enc) = webrtc.audio_encode {
                if webrtc.video_only {
                    bail!(
                        "WebRTC output '{}': audio_encode requires video_only=false (audio MID must be negotiated in SDP)",
                        webrtc.id
                    );
                }
                validate_audio_encode(
                    enc,
                    &["opus"],
                    &format!("WebRTC output '{}'", webrtc.id),
                )?;
            }
            if let Some(ref tj) = webrtc.transcode {
                if webrtc.audio_encode.is_none() {
                    bail!(
                        "WebRTC output '{}': transcode has no effect without audio_encode set",
                        webrtc.id
                    );
                }
                validate_transcode_block_deferred(
                    tj,
                    &format!("WebRTC output '{}' transcode", webrtc.id),
                )?;
            }
            if let Some(ref ve) = webrtc.video_encode {
                // Reject HEVC encoders *before* the generic validator so
                // operators don't get a misleading "rebuild with x265"
                // suggestion — WebRTC browsers can't decode HEVC at all,
                // so rebuilding wouldn't help. `hevc_auto` is also
                // rejected because it would always resolve to an HEVC
                // backend; `h264_auto` is allowed (the resolver picks an
                // H.264 backend per host).
                match ve.codec.as_str() {
                    "x265" | "hevc_nvenc" | "hevc_qsv" | "hevc_vaapi" | "hevc_rkmpp"
                    | "hevc_auto" => bail!(
                        "WebRTC output '{}': video_encode.codec '{}' is not supported — WebRTC browsers only decode H.264 (use 'x264', 'h264_nvenc', 'h264_qsv', 'h264_vaapi', 'h264_rkmpp', or 'h264_auto')",
                        webrtc.id, ve.codec,
                    ),
                    _ => {}
                }
                validate_video_encode(
                    ve,
                    &format!("WebRTC output '{}'", webrtc.id),
                )?;
                refuse_interlaced_for_browsers(
                    Some(ve),
                    &format!("WebRTC output '{}'", webrtc.id),
                )?;
            }
            validate_webrtc_compatible(
                webrtc.webrtc_compatible,
                webrtc.video_encode.as_ref(),
                &format!("WebRTC output '{}'", webrtc.id),
            )?;
        }
        OutputConfig::St2110_30(c) => {
            validate_st2110_audio_output(c, St2110Profile::Pcm, upstream_audio)?
        }
        OutputConfig::St2110_31(c) => {
            validate_st2110_audio_output(c, St2110Profile::Aes3, upstream_audio)?
        }
        OutputConfig::St2110_40(c) => validate_st2110_ancillary_output(c)?,
        OutputConfig::St2110_20(c) => validate_st2110_video_output(c)?,
        OutputConfig::St2110_23(c) => validate_st2110_23_output(c)?,
        OutputConfig::RtpAudio(c) => validate_rtp_audio_output(c, upstream_audio)?,
        OutputConfig::Bonded(c) => validate_bonded_output(c)?,
        OutputConfig::Display(c) => validate_display_output(c)?,
        OutputConfig::Sdi(c) => validate_sdi_output(c)?,
        OutputConfig::MxlVideo(c) => validate_mxl_video_output(c)?,
        OutputConfig::MxlAudio(c) => validate_mxl_audio_output(c)?,
        OutputConfig::MxlAnc(c)   => validate_mxl_anc_output(c)?,
    }
    Ok(())
}

fn validate_bonded_output(c: &crate::config::models::BondedOutputConfig) -> Result<()> {
    if c.id.is_empty() || c.id.len() > 64 {
        return Err(anyhow::anyhow!(
            "bonded output id length must be in [1, 64]"
        ));
    }
    if c.name.len() > 256 {
        return Err(anyhow::anyhow!("bonded output name too long (>256 chars)"));
    }
    validate_output_group(c.group.as_deref(), &c.id)?;
    if c.paths.is_empty() {
        return Err(anyhow::anyhow!(
            "bonded output '{}': at least one path required",
            c.id
        ));
    }
    let mut ids = std::collections::HashSet::new();
    for p in &c.paths {
        if !ids.insert(p.id) {
            return Err(anyhow::anyhow!(
                "bonded output '{}': duplicate path id {}",
                c.id,
                p.id
            ));
        }
        validate_bond_path_transport(&p.transport, /* sender_mode */ true, &p.name)?;
        validate_bond_path_common(p, &format!("bonded output '{}'", c.id))?;
        // Fail-closed: a relayed leg must carry exactly one encryption layer.
        // `is_some()` mirrors the runtime conditional-AEAD decision in
        // `engine::input_bonded::prepare_relay_leg`.
        validate_relay_leg_encryption(
            c.encryption_key.is_some(),
            &p.transport,
            &format!("bonded output '{}'", c.id),
            &p.name,
        )?;
    }
    if let Some(ms) = c.max_bonding_latency_ms
        && !(50..=5_000).contains(&ms) {
            return Err(anyhow::anyhow!(
                "bonded output '{}': max_bonding_latency_ms must be in [50, 5000]",
                c.id
            ));
        }
    if let Some(mtu) = c.path_mtu {
        // 576 = conservative IPv4 floor (leaves ≥2 TS packets of budget under
        // worst-case overheads); 9000 = jumbo frames.
        if !(576..=9_000).contains(&mtu) {
            return Err(anyhow::anyhow!(
                "bonded output '{}': path_mtu must be in [576, 9000] (smallest per-leg \
                 IP path MTU in bytes)",
                c.id
            ));
        }
    }
    if let Some(pn) = c.program_number
        && pn == 0 {
            return Err(anyhow::anyhow!(
                "bonded output '{}' program_number must be > 0",
                c.id
            ));
        }
    validate_bond_encryption_key(&c.encryption_key, &format!("bonded output '{}'", c.id))?;
    validate_bond_congestion(&c.congestion, &format!("bonded output '{}'", c.id))?;
    validate_bond_fec(&c.fec, &format!("bonded output '{}'", c.id))?;
    validate_bond_fec_exclusive(&c.fec, &c.paths, &format!("bonded output '{}'", c.id))?;
    validate_bond_redundancy(&c.redundancy, &format!("bonded output '{}'", c.id))?;
    validate_pid_map(c.pid_map.as_ref(), &format!("bonded output '{}'", c.id))?;
    Ok(())
}

/// Validate the non-transport fields of a bond leg (shared by input and
/// output): the optional per-link hard bandwidth ceiling.
fn validate_bond_path_common(
    p: &crate::config::models::BondPathConfig,
    ctx: &str,
) -> Result<()> {
    if let Some(bps) = p.max_bitrate_bps {
        // 100 kbps floor (below this a media leg is pointless) to 10 Gbps.
        if !(100_000..=10_000_000_000).contains(&bps) {
            return Err(anyhow::anyhow!(
                "{ctx} path '{}': max_bitrate_bps must be in [100000, 10000000000], got {bps}",
                p.name
            ));
        }
    }
    validate_bond_fec_inner(&p.fec, &format!("{ctx} path '{}' (per-leg)", p.name), true)?;
    Ok(())
}

/// Validate a bonded output's optional redundancy config.
fn validate_bond_redundancy(
    c: &Option<crate::config::models::BondRedundancyConfig>,
    ctx: &str,
) -> Result<()> {
    if let Some(r) = c
        && let Some(n) = r.replicas
            && !(2..=8).contains(&n) {
                return Err(anyhow::anyhow!(
                    "{ctx}: redundancy.replicas must be in [2, 8], got {n}"
                ));
            }
    Ok(())
}

/// Reject configuring BOTH the bond-level combined `fec` and any per-leg
/// `path.fec` — they are different recovery models (combined protects the
/// global striped stream; per-leg protects each leg independently) and the
/// wire mode is one or the other.
fn validate_bond_fec_exclusive(
    combined: &Option<crate::config::models::BondFecConfig>,
    paths: &[crate::config::models::BondPathConfig],
    ctx: &str,
) -> Result<()> {
    if combined.is_some() && paths.iter().any(|p| p.fec.is_some()) {
        return Err(anyhow::anyhow!(
            "{ctx}: combined `fec` and per-leg `path.fec` are mutually exclusive — \
             use one FEC model (per-leg recovers each leg's burst locally; \
             combined protects the global striped stream)"
        ));
    }
    Ok(())
}

/// Fail-closed encryption invariant for a **relayed** bonded leg: exactly ONE
/// encryption layer must protect it — the bond's own `encryption_key` (`0xBD`
/// AEAD, sealed inside the bond and applied on the attached path) XOR this
/// leg's `tunnel_encryption_key` (the tunnel AEAD the bridge applies under the
/// 16-byte prefix). Neither = media transits the public relay in the clear (a
/// silent confidentiality blackhole if the operator believed it was protected);
/// both = a wasteful double-encrypt AND a real footgun (the two ends must agree
/// which layer is live — a mismatch is total blackout). The manager FK stamps
/// the choice on both ends together; this rejects an inconsistent hand-authored
/// config. Non-relay legs are unaffected (the bond key, or none, governs).
///
/// `bond_has_key` must mirror the runtime decision in
/// `engine::input_bonded::prepare_relay_leg` (`encryption_key.is_some()`).
fn validate_relay_leg_encryption(
    bond_has_key: bool,
    transport: &crate::config::models::BondPathTransportConfig,
    ctx: &str,
    path_name: &str,
) -> Result<()> {
    use crate::config::models::BondPathTransportConfig;
    let BondPathTransportConfig::Relay {
        tunnel_encryption_key,
        ..
    } = transport
    else {
        return Ok(());
    };
    let leg_has_key = tunnel_encryption_key
        .as_deref()
        .map(|k| !k.trim().is_empty())
        .unwrap_or(false);
    match (bond_has_key, leg_has_key) {
        (true, true) => Err(anyhow::anyhow!(
            "{ctx} relay path '{path_name}': both the bond `encryption_key` and the leg \
             `tunnel_encryption_key` are set — a relayed bonded leg must carry EXACTLY ONE \
             encryption layer (double-encrypt wastes a ChaCha20 pass and risks a layer-mismatch \
             blackout). Drop the leg's `tunnel_encryption_key`; the bond key already protects it."
        )),
        (false, false) => Err(anyhow::anyhow!(
            "{ctx} relay path '{path_name}': neither the bond `encryption_key` nor the leg \
             `tunnel_encryption_key` is set — media would transit the public relay in the clear. \
             Set the bond `encryption_key` (protects every leg) OR this leg's \
             `tunnel_encryption_key`."
        )),
        _ => Ok(()),
    }
}

/// The `error_code` of a keyed bond with a RIST leg: the text of
/// [`validate_bond_key_covers_legs`]'s refusal on the write routes, and the
/// Critical event a bonded input or output raises when it refuses to start.
pub(crate) const BOND_RIST_LEG_UNENCRYPTED: &str = "bond_rist_leg_unencrypted";

/// Refuse a bond whose `encryption_key` is set and that has a RIST leg.
///
/// The bond key seals the `0xBD` ChaCha20-Poly1305 envelope on the UDP and
/// relay legs only: `bonding-transport` builds a RIST path without it, so the
/// key does not cover a RIST leg. A keyed bond takes UDP, relay and QUIC
/// (TLS) legs.
///
/// Called by the write routes — [`validate_input_edit`],
/// [`validate_output_edit`] and, for a whole config,
/// [`validate_changed_bond_legs`] — and by a bonded input's and output's own
/// start, which refuses with a Critical [`BOND_RIST_LEG_UNENCRYPTED`]. Not by
/// the load-time validator: a node whose config holds such a bond still
/// starts, and only that bond does not.
pub(crate) fn validate_bond_key_covers_legs(
    encryption_key: Option<&str>,
    paths: &[BondPathConfig],
    ctx: &str,
) -> Result<()> {
    if encryption_key.is_none() {
        return Ok(());
    }
    match paths
        .iter()
        .find(|p| matches!(p.transport, BondPathTransportConfig::Rist { .. }))
    {
        Some(p) => bail!(
            "{ctx} RIST path '{}': the bond `encryption_key` does not encrypt RIST legs, so this \
             leg would carry the bond's media in the clear. Use a UDP or QUIC leg in its place, \
             or remove the key ({BOND_RIST_LEG_UNENCRYPTED})",
            p.name
        ),
        None => Ok(()),
    }
}

/// [`validate_bond_key_covers_legs`] for a whole config (`PUT /api/v1/config`,
/// WS `update_config`), over each bonded input and output it adds or whose
/// key or legs it changes, against the one of that id `old` holds. One `old`
/// already holds with the same key and legs is left to be refused at its
/// start, as at load: the manager may be replaying a config it cached before
/// this rule, and refusing it would refuse every unrelated push.
pub(crate) fn validate_changed_bond_legs(old: &AppConfig, new: &AppConfig) -> Result<()> {
    for def in &new.inputs {
        let InputConfig::Bonded(c) = &def.config else {
            continue;
        };
        let held = old.inputs.iter().find_map(|held| match &held.config {
            InputConfig::Bonded(h) if held.id == def.id => Some(h),
            _ => None,
        });
        if held.is_some_and(|h| h.encryption_key == c.encryption_key && h.paths == c.paths) {
            continue;
        }
        validate_bond_key_covers_legs(
            c.encryption_key.as_deref(),
            &c.paths,
            &format!("bonded input '{}'", def.id),
        )?;
    }
    for output in &new.outputs {
        let OutputConfig::Bonded(c) = output else {
            continue;
        };
        let held = old.outputs.iter().find_map(|held| match held {
            OutputConfig::Bonded(h) if h.id == c.id => Some(h),
            _ => None,
        });
        if held.is_some_and(|h| h.encryption_key == c.encryption_key && h.paths == c.paths) {
            continue;
        }
        validate_bond_key_covers_legs(
            c.encryption_key.as_deref(),
            &c.paths,
            &format!("bonded output '{}'", c.id),
        )?;
    }
    Ok(())
}

/// Validate a 64-hex-char bond AEAD key, if present.
fn validate_bond_encryption_key(key: &Option<String>, ctx: &str) -> Result<()> {
    if let Some(k) = key {
        let k = k.trim();
        if k.len() != 64 {
            return Err(anyhow::anyhow!(
                "{ctx}: encryption_key must be 64 hex chars (32 bytes), got {}",
                k.len()
            ));
        }
        if !k.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(anyhow::anyhow!("{ctx}: encryption_key must be hexadecimal"));
        }
    }
    Ok(())
}

/// Validate the optional adaptive-scheduler congestion knobs.
fn validate_bond_congestion(
    c: &Option<crate::config::models::BondCongestionConfig>,
    ctx: &str,
) -> Result<()> {
    let Some(c) = c else { return Ok(()) };
    if let Some(v) = c.min_rate_kbps
        && !(50..=10_000_000).contains(&v) {
            return Err(anyhow::anyhow!(
                "{ctx}: congestion.min_rate_kbps must be in [50, 10000000]"
            ));
        }
    if let Some(v) = c.start_rate_kbps
        && !(50..=10_000_000).contains(&v) {
            return Err(anyhow::anyhow!(
                "{ctx}: congestion.start_rate_kbps must be in [50, 10000000]"
            ));
        }
    for (label, v) in [("loss_low_pct", c.loss_low_pct), ("loss_high_pct", c.loss_high_pct)] {
        if let Some(v) = v
            && (!(0.0..=100.0).contains(&v) || v.is_nan()) {
                return Err(anyhow::anyhow!(
                    "{ctx}: congestion.{label} must be in [0, 100]"
                ));
            }
    }
    if let (Some(lo), Some(hi)) = (c.loss_low_pct, c.loss_high_pct)
        && lo > hi {
            return Err(anyhow::anyhow!(
                "{ctx}: congestion.loss_low_pct ({lo}) must not exceed loss_high_pct ({hi})"
            ));
        }
    if let Some(v) = c.delay_inflation_ms
        && !(1..=10_000).contains(&v) {
            return Err(anyhow::anyhow!(
                "{ctx}: congestion.delay_inflation_ms must be in [1, 10000]"
            ));
        }
    if let Some(v) = c.burst_ms
        && !(1..=5_000).contains(&v) {
            return Err(anyhow::anyhow!(
                "{ctx}: congestion.burst_ms must be in [1, 5000]"
            ));
        }
    if let Some(v) = c.probe_cap_mult
        && (!(1.1..=10.0).contains(&v) || v.is_nan()) {
            return Err(anyhow::anyhow!(
                "{ctx}: congestion.probe_cap_mult must be in [1.1, 10.0]"
            ));
        }
    if let Some(v) = c.rtt_min_window_ms
        && !(1_000..=120_000).contains(&v) {
            return Err(anyhow::anyhow!(
                "{ctx}: congestion.rtt_min_window_ms must be in [1000, 120000]"
            ));
        }
    if let Some(v) = c.jitter_demote_ms
        && v > 5_000 {
            return Err(anyhow::anyhow!(
                "{ctx}: congestion.jitter_demote_ms must be in [0, 5000] (0 disables)"
            ));
        }
    Ok(())
}

/// Validate optional proactive-FEC geometry (matches the library's
/// `FecParams::is_valid`).
fn validate_bond_fec(c: &Option<crate::config::models::BondFecConfig>, ctx: &str) -> Result<()> {
    validate_bond_fec_inner(c, ctx, false)
}

/// `allow_rs` = whether the Reed-Solomon algorithm is permitted (per-leg
/// only; the bond-wide combined FEC is XOR-only).
fn validate_bond_fec_inner(
    c: &Option<crate::config::models::BondFecConfig>,
    ctx: &str,
    allow_rs: bool,
) -> Result<()> {
    use crate::config::models::BondFecAlgorithm;
    if let Some(f) = c {
        match f.algorithm.unwrap_or_default() {
            BondFecAlgorithm::ReedSolomon => {
                if !allow_rs {
                    return Err(anyhow::anyhow!(
                        "{ctx}: reed_solomon FEC is per-leg only — the bond-wide `fec` is XOR"
                    ));
                }
                // columns = data shards (k), rows = parity shards (m).
                if !(1..=64).contains(&f.columns) {
                    return Err(anyhow::anyhow!(
                        "{ctx}: reed_solomon fec.columns (data shards) must be in [1, 64]"
                    ));
                }
                if !(1..=64).contains(&f.rows) {
                    return Err(anyhow::anyhow!(
                        "{ctx}: reed_solomon fec.rows (parity shards) must be in [1, 64]"
                    ));
                }
                if (f.columns as u32) + (f.rows as u32) > 256 {
                    return Err(anyhow::anyhow!(
                        "{ctx}: reed_solomon block (data + parity) must be ≤ 256"
                    ));
                }
                if let Some(pmax) = f.parity_max {
                    if pmax < f.rows {
                        return Err(anyhow::anyhow!(
                            "{ctx}: reed_solomon parity_max ({pmax}) must be ≥ rows/parity ({})",
                            f.rows
                        ));
                    }
                    if !(1..=64).contains(&pmax) || (f.columns as u32) + (pmax as u32) > 256 {
                        return Err(anyhow::anyhow!(
                            "{ctx}: reed_solomon parity_max must be in [1, 64] with data + parity_max ≤ 256"
                        ));
                    }
                }
            }
            BondFecAlgorithm::Xor => {
                // `parity_max` is a Reed-Solomon-only (per-leg) knob — it has no
                // meaning for XOR and the combined bond-wide FEC ignores it. Reject
                // it rather than silently drop it, mirroring how `reed_solomon` is
                // rejected on the combined path above.
                if !allow_rs && f.parity_max.is_some() {
                    return Err(anyhow::anyhow!(
                        "{ctx}: parity_max is a per-leg Reed-Solomon knob — it has no effect on \
                         the bond-wide XOR `fec`"
                    ));
                }
                if !(1..=64).contains(&f.columns) {
                    return Err(anyhow::anyhow!("{ctx}: fec.columns must be in [1, 64]"));
                }
                if !(2..=64).contains(&f.rows) {
                    return Err(anyhow::anyhow!(
                        "{ctx}: fec.rows must be in [2, 64] (rows < 2 recovers nothing)"
                    ));
                }
                if (f.columns as u32) * (f.rows as u32) > 4096 {
                    return Err(anyhow::anyhow!(
                        "{ctx}: fec block (columns × rows) must be ≤ 4096"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Validate a single `DisplayOutputConfig`.
///
/// Schema-level checks only — the edge does not know at config-load time
/// whether a particular `device` or `audio_device` actually exists on the
/// host. The runtime spawner rejects with `display_device_invalid` /
/// `display_audio_device_invalid` if enumeration disagrees.
fn validate_display_output(c: &crate::config::models::DisplayOutputConfig) -> Result<()> {
    if c.id.is_empty() || c.id.len() > 64 {
        return Err(anyhow::anyhow!(
            "display output id length must be in [1, 64]"
        ));
    }
    if c.name.len() > 256 {
        return Err(anyhow::anyhow!("display output '{}' name too long (>256 chars)", c.id));
    }
    // Lead time buys smoothness with latency, one for one. Bounded at 1 s so a
    // typo cannot park the picture a minute behind the source; 0 is explicitly
    // allowed and means "no lead", which is the right answer wherever the
    // decoder hands frames over on time.
    if let Some(lead) = c.present_lead_ms
        && lead > 1000
    {
        return Err(anyhow::anyhow!(
            "display output '{}': present_lead_ms must be in [0, 1000], got {lead}",
            c.id
        ));
    }
    validate_output_group(c.group.as_deref(), &c.id)?;

    // Connector regex — KMS canonical names: HDMI-A-1, DP-2, DVI-D-1, VGA-1.
    // Accepts a leading uppercase letter, then up to 63 [A-Z0-9-] chars.
    if c.device.is_empty() || c.device.len() > 64 {
        return Err(anyhow::anyhow!(
            "display output '{}': device must be 1..=64 chars",
            c.id
        ));
    }
    let dev_bytes = c.device.as_bytes();
    if !dev_bytes[0].is_ascii_uppercase()
        || !dev_bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(anyhow::anyhow!(
            "display output '{}': device '{}' must match the KMS connector pattern \
             ^[A-Z][A-Z0-9-]{{0,63}}$ (e.g. HDMI-A-1, DP-2, DVI-D-1)",
            c.id,
            c.device
        ));
    }

    // ALSA device pattern (optional). Empty == None == mute.
    if let Some(aud) = c.audio_device.as_deref()
        && !aud.is_empty() {
            if aud.len() > 64 {
                return Err(anyhow::anyhow!(
                    "display output '{}': audio_device too long (>64 chars)",
                    c.id
                ));
            }
            if !is_valid_alsa_device(aud) {
                return Err(anyhow::anyhow!(
                    "display output '{}': audio_device '{}' is not a recognised ALSA name \
                     (expected one of hw:N[,M], plughw:N[,M], default, sysdefault, pulse)",
                    c.id,
                    aud
                ));
            }
        }

    if c.audio_channel_pair[0] >= 8 || c.audio_channel_pair[1] >= 8 {
        return Err(anyhow::anyhow!(
            "display output '{}': audio_channel_pair indices must be < 8",
            c.id
        ));
    }
    if c.audio_channel_pair[0] == c.audio_channel_pair[1] {
        return Err(anyhow::anyhow!(
            "display output '{}': audio_channel_pair indices must differ",
            c.id
        ));
    }

    if let Some(p) = c.program_number
        && p == 0 {
            return Err(anyhow::anyhow!(
                "display output '{}' program_number must be > 0 (0 is reserved for the NIT)",
                c.id
            ));
        }
    if let Some(t) = c.audio_track_index
        && t >= 16 {
            return Err(anyhow::anyhow!(
                "display output '{}' audio_track_index must be < 16",
                c.id
            ));
        }

    // `resolution` / `refresh_hz` are deprecated and ignored at runtime —
    // replaced by `scaling_mode`. We still accept them on the wire so old
    // saved configs round-trip without erroring out, but we warn so the
    // operator knows to re-save the output and drops the legacy fields.
    if c.resolution.is_some() || c.refresh_hz.is_some() {
        tracing::warn!(
            output_id = %c.id,
            resolution = ?c.resolution,
            refresh_hz = ?c.refresh_hz,
            "display output '{}' carries deprecated `resolution` / `refresh_hz` \
             fields — these are ignored at runtime; use `scaling_mode` \
             (`match_source` or `monitor_native`) instead. Re-save the \
             output via the manager UI to drop these fields.",
            c.id
        );
    }

    // `vsync_to_display` (default) paces video to the measured ALSA audio
    // playout (audio-master). `genlock` instead locks the display's audio to
    // the flow master clock so the panel stays rate-coherent with the flow's
    // wire outputs (and with other edges on the same grandmaster); video
    // still follows the audio playout, so lip-sync is identical either way.
    if c.sync_mode != "vsync_to_display" && c.sync_mode != "genlock" {
        return Err(anyhow::anyhow!(
            "display output '{}': sync_mode '{}' is not supported \
             (accepted: 'vsync_to_display', 'genlock')",
            c.id,
            c.sync_mode
        ));
    }

    Ok(())
}

// ── MXL (Media eXchange Layer) validators ──────────────────────────────
//
// Common rules at v1.0 (enforced across all three essences):
//   - `domain_path` must be a non-empty absolute path; the runtime
//     additionally checks `is_tmpfs()` and warns on a miss (see
//     `engine::mxl::domain`).
//   - `flow_name` 1..=256 chars, only `[A-Za-z0-9_-]`.
//   - `clock_domain` (when set) 0..=127.
//   - `sample_rate` (audio) fixed at 48000 Hz; channels in {1,2,4,8,16}.
//   - Pixel format / bit depth implicit: V210 only at v1.0.

fn validate_mxl_domain(mxl: &crate::config::models::MxlDomainRef, ctx: &str) -> Result<()> {
    if mxl.domain_path.is_empty() || mxl.domain_path.len() > 4096 {
        bail!("{ctx}: domain_path length must be in [1, 4096]");
    }
    if !mxl.domain_path.starts_with('/') {
        bail!("{ctx}: domain_path must be absolute (got {:?})", mxl.domain_path);
    }
    if mxl.flow_name.is_empty() || mxl.flow_name.len() > 256 {
        bail!("{ctx}: flow_name length must be in [1, 256]");
    }
    if !mxl
        .flow_name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!(
            "{ctx}: flow_name must contain only [A-Za-z0-9_-] (got {:?})",
            mxl.flow_name
        );
    }
    Ok(())
}

fn validate_mxl_clock_domain(clock: Option<u8>, ctx: &str) -> Result<()> {
    if let Some(d) = clock
        && d > 127 {
            bail!("{ctx}: clock_domain must be 0..=127, got {d}");
        }
    Ok(())
}

fn validate_mxl_channels(channels: u8, ctx: &str) -> Result<()> {
    if !matches!(channels, 1 | 2 | 4 | 8 | 16) {
        bail!(
            "{ctx}: channels must be 1, 2, 4, 8, or 16 (got {channels})"
        );
    }
    Ok(())
}

fn validate_mxl_packet_time_us(packet_time_us: u32, ctx: &str) -> Result<()> {
    // Same compatible packet-time set as ST 2110-30 PM/AM (RFC 8331-friendly).
    if !matches!(packet_time_us, 125 | 250 | 333 | 500 | 1000 | 4000) {
        bail!(
            "{ctx}: packet_time_us must be one of 125, 250, 333, 500, 1000, 4000 (got {packet_time_us})"
        );
    }
    Ok(())
}

fn validate_mxl_frame_rate(num: u32, den: u32, ctx: &str) -> Result<()> {
    if num == 0 || den == 0 {
        bail!("{ctx}: frame_rate_num/den must be > 0 (got {num}/{den})");
    }
    Ok(())
}

/// Shared `device` check for SDI inputs and outputs.
///
/// The DeckLink shim resolves `device` with an exact `strcmp` against the
/// SDK display name, so no charset rule applies — real names carry spaces and
/// parentheses (`"DeckLink Quad (1)"`). Only the bound is enforceable here:
/// enumeration reads names through a 256-byte buffer, so a longer string
/// cannot name any device that exists.
fn validate_sdi_device(device: &str, ctx: &str) -> Result<()> {
    if device.trim().is_empty() {
        bail!("{ctx}: device must not be empty");
    }
    if device.len() > 256 {
        bail!(
            "{ctx}: device must be at most 256 chars (got {}) — it is the DeckLink \
             SDK display name, e.g. \"DeckLink Quad (1)\"",
            device.len()
        );
    }
    Ok(())
}

fn validate_sdi_input(c: &crate::config::models::SdiInputConfig) -> Result<()> {
    let ctx = format!("SDI input device={:?}", c.device);
    validate_sdi_device(&c.device, &ctx)?;
    // `"auto"` is the card's input-format detection, not a mode; anything else
    // is a literal DeckLink mode FourCC ("Hi50", "Hp25"). A typo reaches the
    // card as an unknown FourCC and comes back as a runtime open failure, so
    // check the shape here — mid-show is a worse place to learn.
    if !c.format.eq_ignore_ascii_case("auto")
        && (c.format.len() != 4 || !c.format.bytes().all(|b| b.is_ascii_graphic() || b == b' '))
    {
        bail!(
            "{ctx}: format must be \"auto\" or a 4-character DeckLink mode FourCC \
             (e.g. \"Hi50\") (got {:?})",
            c.format
        );
    }
    if !matches!(c.audio_channels, 0 | 2 | 8 | 16) {
        bail!("{ctx}: audio_channels must be 0, 2, 8, or 16 (got {})", c.audio_channels);
    }
    if !matches!(c.pixel_format.as_str(), "uyvy422" | "v210") {
        bail!("{ctx}: pixel_format must be uyvy422 or v210 (got {:?})", c.pixel_format);
    }
    // `v210` is 10-bit and `engine::sdi_io` has no 10-bit unpacker yet — it
    // would refuse the flow at runtime with a Critical event. Refuse at config
    // load instead, so an operator finds out before air, not during.
    if c.pixel_format == "v210" {
        bail!(
            "{ctx}: pixel_format=v210 (10-bit) is not implemented yet — use uyvy422"
        );
    }
    if let Some(ref ae) = c.audio_encode {
        reject_ts_signalling(
            ae,
            &ctx,
            "an SDI input's MPEG-TS is built by the shared muxer",
        )?;
    }
    // video_encode is mandatory for SDI — same as MXL video / ST 2110-20.
    validate_video_encode(&c.video_encode, &ctx)?;
    refuse_interlaced_raw_ingest(&c.video_encode, &ctx)?;

    // SDI capture is 8-bit 4:2:2 (`uyvy422`), and `sdi_io::unpack_uyvy422`
    // writes straight into the encoder's plane layout to skip a libswscale
    // pass. The encoder's chroma must therefore be one this unpacker produces.
    //
    // Note this is a constraint of the *capture format*, not of any encoder.
    // Every backend the edge supports — x264 / x265 / NVENC / QSV / VAAPI, and
    // the `h264_auto` / `hevc_auto` resolver — is reachable from SDI at 8-bit.
    // 4:4:4 and 10-bit open up once v210 capture is unpacked.
    let chroma = c.video_encode.chroma.as_deref().unwrap_or("yuv420p");
    if !matches!(chroma, "yuv420p" | "yuv422p") {
        bail!(
            "{ctx}: video_encode.chroma must be yuv420p or yuv422p for SDI \
             (got {chroma:?}) — SDI capture is 8-bit 4:2:2"
        );
    }
    let bit_depth = c.video_encode.bit_depth.unwrap_or(8);
    if bit_depth != 8 {
        bail!(
            "{ctx}: video_encode.bit_depth must be 8 for SDI (got {bit_depth}) — \
             SDI capture is 8-bit 4:2:2 (uyvy422); 10-bit requires v210 capture"
        );
    }
    Ok(())
}

/// SDI playout output (`sdi-decklink` feature). Mirrors [`validate_sdi_input`]
/// where the fields overlap; the key difference is `mode`: playout has
/// nothing to auto-detect from, so an explicit DeckLink mode FourCC is
/// REQUIRED — `"auto"` is rejected here rather than failing at open.
fn validate_sdi_output(c: &crate::config::models::SdiOutputConfig) -> Result<()> {
    let ctx = format!("SDI output '{}'", c.id);
    validate_id(&c.id, "SDI output")?;
    validate_name(&c.name, "SDI output")?;
    validate_sdi_device(&c.device, &ctx)?;
    // DeckLink modes are literal FourCCs ("Hi50", "Hp25"): exactly 4 ASCII
    // printable chars. Rejecting "auto" with a specific message beats the
    // generic length error an operator would otherwise puzzle over.
    if c.mode.eq_ignore_ascii_case("auto") {
        bail!(
            "{ctx}: mode must be an explicit DeckLink mode FourCC (e.g. \"Hi50\") — \
             playout cannot auto-detect a format"
        );
    }
    if c.mode.len() != 4 || !c.mode.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
        bail!(
            "{ctx}: mode must be a 4-character DeckLink mode FourCC (got {:?})",
            c.mode
        );
    }
    if c.pixel_format != "uyvy422" {
        bail!(
            "{ctx}: pixel_format must be uyvy422 (got {:?}) — 10-bit playout is \
             not implemented yet",
            c.pixel_format
        );
    }
    if !matches!(c.audio_channels, 0 | 2 | 8 | 16) {
        bail!(
            "{ctx}: audio_channels must be 0, 2, 8, or 16 (got {})",
            c.audio_channels
        );
    }
    if let Some(p) = c.program_number
        && p == 0 {
            bail!("{ctx}: program_number 0 is reserved for the NIT and never identifies a program");
        }
    if !(-1000..=1000).contains(&c.audio_offset_ms) {
        bail!(
            "{ctx}: audio_offset_ms must be within -1000..=1000 ms (got {})",
            c.audio_offset_ms
        );
    }
    Ok(())
}


fn validate_mxl_video_input(c: &crate::config::models::MxlVideoInputConfig) -> Result<()> {
    let ctx = format!("MXL video input domain={:?} flow={:?}", c.mxl.domain_path, c.mxl.flow_name);
    validate_mxl_domain(&c.mxl, &ctx)?;
    validate_mxl_clock_domain(c.clock_domain, &ctx)?;
    validate_mxl_frame_rate(c.frame_rate_num, c.frame_rate_den, &ctx)?;
    if c.width == 0 || c.height == 0 {
        bail!("{ctx}: width/height must be > 0");
    }
    if c.width > 8192 || c.height > 8192 {
        bail!("{ctx}: width/height must be <= 8192 (got {}x{})", c.width, c.height);
    }
    // video_encode is mandatory for MXL video input at v1.0 — same
    // pattern as ST 2110-20.
    validate_video_encode(&c.video_encode, &ctx)?;
    refuse_interlaced_raw_ingest(&c.video_encode, &ctx)?;
    Ok(())
}

fn validate_mxl_video_output(c: &crate::config::models::MxlVideoOutputConfig) -> Result<()> {
    let ctx = format!("MXL video output '{}'", c.id);
    validate_id(&c.id, "MXL video output")?;
    validate_name(&c.name, "MXL video output")?;
    validate_mxl_domain(&c.mxl, &ctx)?;
    validate_mxl_clock_domain(c.clock_domain, &ctx)?;
    validate_mxl_frame_rate(c.frame_rate_num, c.frame_rate_den, &ctx)?;
    if c.width == 0 || c.height == 0 || c.width > 8192 || c.height > 8192 {
        bail!("{ctx}: width/height must be in (0, 8192] (got {}x{})", c.width, c.height);
    }
    Ok(())
}

fn validate_mxl_audio_input(c: &crate::config::models::MxlAudioInputConfig) -> Result<()> {
    let ctx = format!("MXL audio input domain={:?} flow={:?}", c.mxl.domain_path, c.mxl.flow_name);
    validate_mxl_domain(&c.mxl, &ctx)?;
    validate_mxl_clock_domain(c.clock_domain, &ctx)?;
    validate_mxl_channels(c.channels, &ctx)?;
    validate_mxl_packet_time_us(c.packet_time_us, &ctx)?;
    if let Some(ref ae) = c.audio_encode {
        reject_ts_signalling(
            ae,
            &ctx,
            "an MXL audio input carries PCM; no MPEG-TS audio replacer runs on it",
        )?;
    }
    Ok(())
}

fn validate_mxl_audio_output(c: &crate::config::models::MxlAudioOutputConfig) -> Result<()> {
    let ctx = format!("MXL audio output '{}'", c.id);
    validate_id(&c.id, "MXL audio output")?;
    validate_name(&c.name, "MXL audio output")?;
    validate_mxl_domain(&c.mxl, &ctx)?;
    validate_mxl_clock_domain(c.clock_domain, &ctx)?;
    validate_mxl_channels(c.channels, &ctx)?;
    validate_mxl_packet_time_us(c.packet_time_us, &ctx)?;
    Ok(())
}

fn validate_mxl_anc_input(c: &crate::config::models::MxlAncInputConfig) -> Result<()> {
    let ctx = format!("MXL ANC input domain={:?} flow={:?}", c.mxl.domain_path, c.mxl.flow_name);
    validate_mxl_domain(&c.mxl, &ctx)?;
    validate_mxl_clock_domain(c.clock_domain, &ctx)?;
    Ok(())
}

fn validate_mxl_anc_output(c: &crate::config::models::MxlAncOutputConfig) -> Result<()> {
    let ctx = format!("MXL ANC output '{}'", c.id);
    validate_id(&c.id, "MXL ANC output")?;
    validate_name(&c.name, "MXL ANC output")?;
    validate_mxl_domain(&c.mxl, &ctx)?;
    validate_mxl_clock_domain(c.clock_domain, &ctx)?;
    Ok(())
}

fn is_valid_alsa_device(s: &str) -> bool {
    // ^(hw|plughw|default|sysdefault|pulse)(?::\d+(?:,\d+)?)?$
    let (head, rest) = match s.split_once(':') {
        Some((h, t)) => (h, Some(t)),
        None => (s, None),
    };
    let head_ok = matches!(head, "hw" | "plughw" | "default" | "sysdefault" | "pulse");
    if !head_ok {
        return false;
    }
    let Some(tail) = rest else {
        return true;
    };
    if tail.is_empty() {
        return false;
    }
    let parts: Vec<&str> = tail.split(',').collect();
    if !(1..=2).contains(&parts.len()) {
        return false;
    }
    parts
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Cross-output uniqueness for `display` outputs.
///
/// KMS only lets one master lease a connector at a time, and ALSA only
/// lets one writer hold the PCM device — so two display outputs targeting
/// the same `(device, audio_device)` pair physically cannot run
/// simultaneously. The runtime [`crate::display::claim_registry::DisplayClaimRegistry`]
/// (Linux + `display` feature only) handles this serialisation: the
/// first display output to start wins the slot, and any others park on
/// the registry until the holder releases. Common configurations that
/// rely on this — two redundant flows mapped to the same confidence
/// monitor, with operators flipping which one runs at any given time —
/// must be allowed in the static config.
///
/// We therefore log a `warn!` for the duplicate but do not reject the
/// config. Operators get a heads-up that the pair is double-booked
/// without being forced into a delete-A-then-add-B dance every time
/// they want to swap.
pub(crate) fn validate_display_uniqueness(config: &AppConfig) -> Result<()> {
    use std::collections::HashMap;
    let mut claimed: HashMap<(String, String), String> = HashMap::new();
    for o in &config.outputs {
        if let OutputConfig::Display(d) = o {
            let key = (
                d.device.clone(),
                d.audio_device.clone().unwrap_or_default(),
            );
            if let Some(prev_id) = claimed.insert(key.clone(), d.id.clone()) {
                tracing::warn!(
                    "display output '{}' shares connector '{}' + audio '{}' with '{}'; \
                     both will be allowed but only one can hold the device at a time \
                     (runtime take-over: first to start wins, others park in the \
                     display claim registry until release)",
                    d.id,
                    key.0,
                    if key.1.is_empty() { "<mute>" } else { key.1.as_str() },
                    prev_id,
                );
            }
        }
    }
    Ok(())
}

/// Which handle an SDI entity opens on a DeckLink sub-device.
///
/// A sub-device serves capture and playout independently, so direction is
/// part of the claim identity, not a detail of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SdiDirection {
    Input,
    Output,
}

impl SdiDirection {
    fn as_str(self) -> &'static str {
        match self {
            SdiDirection::Input => "input",
            SdiDirection::Output => "output",
        }
    }
}

/// A second claim on a `(device, direction)` already claimed by `prev_id`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SdiDuplicateClaim<'a> {
    pub device: &'a str,
    pub direction: SdiDirection,
    /// The entity that claimed it first.
    pub prev_id: &'a str,
    /// The entity claiming it again.
    pub id: &'a str,
}

/// Every duplicate `(device, direction)` claim across SDI inputs + outputs.
///
/// Keyed on direction as well as device because a sub-device capturing on its
/// own connector while playing out is verified working — the playout emerges
/// on its pair partner's connector (`bilbycast-decklink-rs/CLAUDE.md`), so an
/// input and an output naming one device are not in conflict.
///
/// `device` is compared verbatim. The shim's `find_device` resolves it with an
/// exact `strcmp` against the SDK display name, so two spellings that differ at
/// all are two different lookups — and a spelling matching no device opens
/// nothing rather than contending with anything.
fn sdi_duplicate_claims(config: &AppConfig) -> Vec<SdiDuplicateClaim<'_>> {
    use std::collections::HashMap;
    let mut claimed: HashMap<(&str, SdiDirection), &str> = HashMap::new();
    let mut dupes = Vec::new();

    for i in &config.inputs {
        if let InputConfig::Sdi(s) = &i.config {
            let key = (s.device.as_str(), SdiDirection::Input);
            if let Some(prev_id) = claimed.insert(key, i.id.as_str()) {
                dupes.push(SdiDuplicateClaim {
                    device: key.0,
                    direction: key.1,
                    prev_id,
                    id: i.id.as_str(),
                });
            }
        }
    }
    for o in &config.outputs {
        if let OutputConfig::Sdi(s) = o {
            let key = (s.device.as_str(), SdiDirection::Output);
            if let Some(prev_id) = claimed.insert(key, s.id.as_str()) {
                dupes.push(SdiDuplicateClaim {
                    device: key.0,
                    direction: key.1,
                    prev_id,
                    id: s.id.as_str(),
                });
            }
        }
    }
    dupes
}

/// Cross-component uniqueness for `sdi` inputs and outputs.
///
/// A DeckLink sub-device serves one capture handle and one playout handle at a
/// time; `dl_open` against a device another handle already holds fails, and
/// `sdi_io::open_capture` then retries on a 500 ms backoff forever. Two SDI
/// inputs naming one device therefore cannot both run.
///
/// They are still a legal config, so this warns rather than rejects, mirroring
/// [`validate_display_uniqueness`]: inputs and outputs are first-class entities
/// that exist independently of any flow, and two flows mapped to one port with
/// only one running at a time is a normal redundancy pattern. Note the inputs
/// of a *single* flow all run at once (passive legs stay warm), so within one
/// flow the duplicate does contend immediately.
///
/// Unlike display there is no claim registry — nothing arbitrates, the loser
/// just retries — which is why the operator needs this at config load: at
/// runtime the contention surfaces only as one `sdi_capture_open_failed`
/// Warning that never names the entity holding the device.
pub(crate) fn validate_sdi_uniqueness(config: &AppConfig) -> Result<()> {
    for d in sdi_duplicate_claims(config) {
        tracing::warn!(
            "SDI {} '{}' claims device '{}' already claimed by '{}'; both will be \
             allowed but only one can hold the device at a time (no arbitration: \
             first to open wins, the other retries until the device is released)",
            d.direction.as_str(),
            d.id,
            d.device,
            d.prev_id,
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_srt_common(
    mode: &SrtMode,
    remote_addr: &Option<String>,
    passphrase: Option<&str>,
    aes_key_len: Option<usize>,
    crypto_mode: Option<&str>,
    max_rexmit_bw: Option<i64>,
    stream_id: Option<&str>,
    packet_filter: Option<&str>,
    max_bw: Option<i64>,
    overhead_bw: Option<i32>,
    flight_flag_size: Option<u32>,
    send_buffer_size: Option<u32>,
    recv_buffer_size: Option<u32>,
    ip_tos: Option<i32>,
    retransmit_algo: Option<&str>,
    send_drop_delay: Option<i32>,
    loss_max_ttl: Option<i32>,
    km_refresh_rate: Option<u32>,
    km_pre_announce: Option<u32>,
    payload_size: Option<u32>,
    mss: Option<u32>,
    ip_ttl: Option<i32>,
    context: &str,
) -> Result<()> {
    match mode {
        SrtMode::Caller | SrtMode::Rendezvous => {
            let addr = remote_addr
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("{context}: remote_addr is required for caller/rendezvous mode"))?;
            validate_socket_addr(addr, &format!("{context} remote_addr"))?;
        }
        SrtMode::Listener => {}
    }

    if let Some(pass) = passphrase
        && (pass.len() < 10 || pass.len() > 79) {
            bail!("{context}: passphrase must be 10-79 characters, got {}", pass.len());
        }

    if let Some(key_len) = aes_key_len
        && key_len != 16 && key_len != 24 && key_len != 32 {
            bail!("{context}: aes_key_len must be 16, 24, or 32, got {key_len}");
        }

    if let Some(cm) = crypto_mode {
        if cm != "aes-ctr" && cm != "aes-gcm" {
            bail!("{context}: crypto_mode must be \"aes-ctr\" or \"aes-gcm\", got \"{cm}\"");
        }
        if cm == "aes-gcm"
            && let Some(24) = aes_key_len {
                bail!("{context}: AES-GCM does not support AES-192 (aes_key_len 24); use 16 or 32");
            }
    }

    if let Some(bw) = max_rexmit_bw
        && bw < -1 {
            bail!("{context}: max_rexmit_bw must be -1 (unlimited), 0 (disable), or > 0 (bytes/sec), got {bw}");
        }

    if let Some(sid) = stream_id
        && sid.len() > 512 {
            bail!("{context}: stream_id must be at most 512 characters (per SRT spec), got {}", sid.len());
        }

    if let Some(pf) = packet_filter {
        if pf.len() > 512 {
            bail!("{context}: packet_filter must be at most 512 characters, got {}", pf.len());
        }
        // libsrt 1.5.5 does not support negotiating the `SRT_CMD_FILTER`
        // extension in rendezvous mode — both peers INDUCTION simultaneously
        // and neither is the leader that advertises filter settings first.
        // The handshake gets rejected with `ERROR:FILTER` and the connection
        // silently loops on retry. Reject the combination at config load so
        // operators don't deploy it unknowingly. (Observed in the 2026-04-20
        // SRT interop run scenario C8; see
        // `testbed/test_reports/srt_full_interop_2026-04-20/`.)
        if matches!(mode, SrtMode::Rendezvous) {
            bail!(
                "{context}: SRT packet_filter (FEC) is not supported in rendezvous mode — libsrt rejects the handshake. Use listener/caller pair instead."
            );
        }

        // FEC layered on top of encryption has a known ordering bug in the
        // pure-Rust SRT backend: parity is computed in a different order
        // than libsrt 1.5.5 expects, so C++ peers fail to recover. The
        // libsrt-rs backend routes through the vendored C library and is
        // interop-safe. Reject the combination only on the pure-Rust
        // backend so existing libsrt deployments are unaffected.
        if passphrase.is_some() && srt_transport::BACKEND_NAME == "pure-rust" {
            bail!(
                "{context}: SRT packet_filter (FEC) combined with passphrase (encryption) is not interop-safe on the pure-Rust SRT backend. \
                 Either remove the passphrase, remove the packet_filter, or switch to the libsrt backend (see bilbycast-edge/Cargo.toml `── SRT backend ──`)."
            );
        }

        match srt_protocol::fec::FecConfig::parse(pf) {
            Ok(fec_cfg) => {
                if fec_cfg.cols == 0 || fec_cfg.cols > 256 {
                    bail!("{context}: FEC cols must be 1-256, got {}", fec_cfg.cols);
                }
                if fec_cfg.rows == 0 || fec_cfg.rows > 256 {
                    bail!("{context}: FEC rows must be 1-256, got {}", fec_cfg.rows);
                }
            }
            Err(e) => {
                bail!("{context}: invalid packet_filter: {e}");
            }
        }
    }

    if let Some(bw) = max_bw
        && bw < 0 {
            bail!("{context}: max_bw must be >= 0 (0 = unlimited), got {bw}");
        }

    if let Some(pct) = overhead_bw
        && !(5..=100).contains(&pct) {
            bail!("{context}: overhead_bw must be 5-100 (percentage), got {pct}");
        }

    if let Some(ffs) = flight_flag_size
        && ffs < 32 {
            bail!("{context}: flight_flag_size must be >= 32 packets, got {ffs}");
        }

    if let Some(s) = send_buffer_size
        && s < 32 {
            bail!("{context}: send_buffer_size must be >= 32 packets, got {s}");
        }

    if let Some(s) = recv_buffer_size
        && s < 32 {
            bail!("{context}: recv_buffer_size must be >= 32 packets, got {s}");
        }

    if let Some(t) = ip_tos
        && !(0..=255).contains(&t) {
            bail!("{context}: ip_tos must be 0-255, got {t}");
        }

    if let Some(algo) = retransmit_algo
        && algo != "default" && algo != "reduced" {
            bail!("{context}: retransmit_algo must be \"default\" or \"reduced\", got \"{algo}\"");
        }

    if let Some(d) = send_drop_delay
        && d < -1 {
            bail!("{context}: send_drop_delay must be >= -1, got {d}");
        }

    if let Some(t) = loss_max_ttl
        && t < 0 {
            bail!("{context}: loss_max_ttl must be >= 0, got {t}");
        }

    if let Some(r) = km_refresh_rate
        && r == 0 {
            bail!("{context}: km_refresh_rate must be > 0");
        }

    if let Some(r) = km_pre_announce
        && r == 0 {
            bail!("{context}: km_pre_announce must be > 0");
        }

    if let Some(s) = payload_size
        && !(188..=1456).contains(&s) {
            bail!("{context}: payload_size must be 188-1456, got {s}");
        }

    if let Some(s) = mss
        && !(76..=9000).contains(&s) {
            bail!("{context}: mss must be 76-9000, got {s}");
        }

    if let Some(t) = ip_ttl
        && !(1..=255).contains(&t) {
            bail!("{context}: ip_ttl must be 1-255, got {t}");
        }

    Ok(())
}

fn validate_srt_bonding(bond: &SrtBondingConfig, mode: &SrtMode, context: &str) -> Result<()> {
    // Rendezvous mode has no socket-group wire handshake in libsrt.
    if matches!(mode, SrtMode::Rendezvous) {
        bail!("{context}: bonding is not supported in rendezvous mode");
    }
    let n = bond.endpoints.len();
    if n < 2 {
        bail!("{context}: bonding requires at least 2 endpoints, got {n}");
    }
    if n > 8 {
        bail!("{context}: bonding supports at most 8 endpoints, got {n}");
    }
    let mut seen = HashSet::new();
    for (i, ep) in bond.endpoints.iter().enumerate() {
        validate_socket_addr(&ep.addr, &format!("{context} bonding endpoint[{i}] addr"))?;
        if !seen.insert(ep.addr.clone()) {
            bail!("{context}: bonding endpoint[{i}] addr {} is a duplicate", ep.addr);
        }
        if let Some(ref la) = ep.local_addr {
            validate_socket_addr(la, &format!("{context} bonding endpoint[{i}] local_addr"))?;
            if matches!(mode, SrtMode::Listener) {
                bail!(
                    "{context}: bonding endpoint[{i}] local_addr is only valid in caller mode"
                );
            }
        }
        if let Some(w) = ep.weight
            && matches!(bond.mode, SrtBondingMode::Broadcast) && w != 0 {
                bail!(
                    "{context}: bonding endpoint[{i}] weight is only meaningful in backup mode"
                );
            }
    }
    Ok(())
}

fn validate_srt_redundancy(red: &SrtRedundancyConfig, context: &str) -> Result<()> {
    match red.mode {
        SrtMode::Listener | SrtMode::Rendezvous => {
            let addr = red.local_addr.as_deref()
                .ok_or_else(|| anyhow::anyhow!("{context} redundancy local_addr is required for {:?} mode", red.mode))?;
            validate_socket_addr(addr, &format!("{context} redundancy local_addr"))?;
        }
        SrtMode::Caller => {
            if let Some(ref addr) = red.local_addr {
                validate_socket_addr(addr, &format!("{context} redundancy local_addr"))?;
                reject_srt_caller_self_connect(
                    addr,
                    red.remote_addr.as_deref(),
                    &format!("{context} redundancy"),
                )?;
            }
        }
    }
    validate_srt_common(
        &red.mode, &red.remote_addr,
        red.passphrase.as_deref(), red.aes_key_len, red.crypto_mode.as_deref(),
        red.max_rexmit_bw, red.stream_id.as_deref(), red.packet_filter.as_deref(),
        red.max_bw, red.overhead_bw, red.flight_flag_size,
        red.send_buffer_size, red.recv_buffer_size, red.ip_tos,
        red.retransmit_algo.as_deref(), red.send_drop_delay, red.loss_max_ttl,
        red.km_refresh_rate, red.km_pre_announce, red.payload_size,
        red.mss, red.ip_ttl,
        &format!("{context} redundancy"),
    )
}

/// Validates a RIST address: must parse as SocketAddr and the port must be
/// even (RIST uses port P for RTP and P+1 for RTCP).
fn validate_rist_addr(addr: &str, context: &str) -> Result<()> {
    validate_socket_addr(addr, context)?;
    let sa: SocketAddr = addr.parse().unwrap();
    if sa.port() != 0 && !sa.port().is_multiple_of(2) {
        bail!(
            "{context}: RIST port must be even (RTCP binds on port+1), got {}",
            sa.port()
        );
    }
    Ok(())
}

fn validate_rist_common_knobs(
    buffer_ms: Option<u32>,
    max_nack_retries: Option<u32>,
    cname: Option<&str>,
    rtcp_interval_ms: Option<u32>,
    context: &str,
) -> Result<()> {
    if let Some(b) = buffer_ms
        && !(50..=30_000).contains(&b) {
            bail!("{context}: buffer_ms must be 50-30000, got {b}");
        }
    if let Some(r) = max_nack_retries
        && r > 50 {
            bail!("{context}: max_nack_retries must be ≤ 50, got {r}");
        }
    if let Some(c) = cname
        && c.len() > 256 {
            bail!("{context}: cname must be at most 256 characters");
        }
    if let Some(i) = rtcp_interval_ms
        && (i == 0 || i > 1000) {
            bail!("{context}: rtcp_interval_ms must be 1-1000 (TR-06-1 prefers ≤100), got {i}");
        }
    Ok(())
}

fn validate_rist_input(rist: &RistInputConfig) -> Result<()> {
    validate_rist_addr(&rist.bind_addr, "RIST input bind_addr")?;
    if let Some(ref ext) = rist.external_address {
        validate_rist_addr(ext, "RIST input external_address")?;
    }
    validate_rist_common_knobs(
        rist.buffer_ms,
        rist.max_nack_retries,
        rist.cname.as_deref(),
        rist.rtcp_interval_ms,
        "RIST input",
    )?;
    if let Some(ref red) = rist.redundancy {
        validate_rist_addr(&red.bind_addr, "RIST input redundancy bind_addr")?;
        if let Some(ref ext) = red.external_address {
            validate_rist_addr(ext, "RIST input redundancy external_address")?;
        }
        if red.bind_addr == rist.bind_addr {
            bail!("RIST input redundancy: leg 2 bind_addr must differ from leg 1");
        }
        let leg1: SocketAddr = rist.bind_addr.parse()?;
        let leg2: SocketAddr = red.bind_addr.parse()?;
        if leg1.is_ipv4() != leg2.is_ipv4() {
            bail!("RIST input redundancy: leg 1 and leg 2 must use the same address family");
        }
    }
    Ok(())
}

fn validate_rist_output(rist: &RistOutputConfig) -> Result<()> {
    validate_id(&rist.id, "RIST output")?;
    validate_name(&rist.name, "RIST output")?;
    validate_output_group(rist.group.as_deref(), &rist.id)?;
    validate_program_number(rist.program_number, &format!("RIST output '{}'", rist.id))?;
    validate_pid_map(rist.pid_map.as_ref(), &format!("RIST output '{}'", rist.id))?;
    validate_rist_addr(&rist.remote_addr, &format!("RIST output '{}' remote_addr", rist.id))?;
    if let Some(ref local) = rist.local_addr {
        validate_rist_addr(local, &format!("RIST output '{}' local_addr", rist.id))?;
    }
    validate_rist_common_knobs(
        rist.buffer_ms,
        None,
        rist.cname.as_deref(),
        rist.rtcp_interval_ms,
        &format!("RIST output '{}'", rist.id),
    )?;
    if let Some(cap) = rist.retransmit_buffer_capacity
        && !(64..=65_536).contains(&cap) {
            bail!(
                "RIST output '{}': retransmit_buffer_capacity must be 64-65536, got {cap}",
                rist.id
            );
        }
    if let Some(ref red) = rist.redundancy {
        validate_rist_addr(
            &red.remote_addr,
            &format!("RIST output '{}' redundancy remote_addr", rist.id),
        )?;
        if red.remote_addr == rist.remote_addr {
            bail!(
                "RIST output '{}': redundancy leg 2 remote_addr must differ from leg 1",
                rist.id
            );
        }
        if let Some(ref local) = red.local_addr {
            validate_rist_addr(
                local,
                &format!("RIST output '{}' redundancy local_addr", rist.id),
            )?;
        }
        let leg1: SocketAddr = rist.remote_addr.parse()?;
        let leg2: SocketAddr = red.remote_addr.parse()?;
        if leg1.is_ipv4() != leg2.is_ipv4() {
            bail!(
                "RIST output '{}': redundancy leg 1 and leg 2 must use the same address family",
                rist.id
            );
        }
    }
    if let Some(ref enc) = rist.audio_encode {
        if rist.redundancy.is_some() {
            bail!(
                "RIST output '{}': audio_encode is not yet supported with SMPTE 2022-7 redundancy",
                rist.id
            );
        }
        validate_audio_encode(
            enc,
            &["aac_lc", "he_aac_v1", "he_aac_v2", "mp2", "ac3"],
            &format!("RIST output '{}'", rist.id),
        )?;
    }
    if let Some(ref tj) = rist.transcode {
        if rist.audio_encode.is_none() {
            bail!(
                "RIST output '{}': transcode has no effect without audio_encode set",
                rist.id
            );
        }
        validate_transcode_block_deferred(
            tj,
            &format!("RIST output '{}' transcode", rist.id),
        )?;
        validate_transcode_aac_layout(rist.audio_encode.as_ref(), tj, &format!("RIST output '{}' transcode", rist.id))?;
    }
    if let Some(ref enc) = rist.video_encode {
        if rist.redundancy.is_some() {
            bail!(
                "RIST output '{}': video_encode is not yet supported with SMPTE 2022-7 redundancy",
                rist.id
            );
        }
        validate_video_encode(enc, &format!("RIST output '{}'", rist.id))?;
    }
    Ok(())
}

/// Validates that the RTP input bind address and interface address use the same address family.
fn validate_rtp_input_addr_family(rtp: &RtpInputConfig) -> Result<()> {
    if let Some(ref iface) = rtp.interface_addr {
        let bind: SocketAddr = rtp.bind_addr.parse()?;
        let iface_ip: std::net::IpAddr = iface.parse()?;
        if bind.is_ipv4() != iface_ip.is_ipv4() {
            bail!(
                "RTP input: bind_addr '{}' and interface_addr '{}' must use the same address family (both IPv4 or both IPv6)",
                rtp.bind_addr, iface
            );
        }
    }
    Ok(())
}

/// Validates a source-specific multicast (SSM, RFC 3678) source address.
///
/// `source_addr` is a no-op when `None`. When `Some`, the bind address must be
/// multicast, the source must parse as an IP, must be unicast (not multicast),
/// and must share the address family of the bind. We deliberately don't enforce
/// the IANA SSM ranges (232.0.0.0/8 / ff3x::/32) — many real broadcast plants
/// run SSM joins on legacy ASM groups and the kernel accepts it.
fn validate_ssm_source(
    bind_addr: &str,
    source_addr: Option<&str>,
    context: &str,
) -> Result<()> {
    let Some(src) = source_addr else { return Ok(()) };
    let bind: SocketAddr = bind_addr
        .parse()
        .map_err(|e| anyhow::anyhow!("{context}: bind_addr '{bind_addr}' is not parseable: {e}"))?;
    let src_ip: std::net::IpAddr = src
        .parse()
        .map_err(|e| anyhow::anyhow!("{context}: source_addr '{src}' is not parseable: {e}"))?;
    if !bind.ip().is_multicast() {
        bail!("{context}: source_addr is only valid when bind_addr is multicast (got bind_addr '{bind_addr}')");
    }
    if src_ip.is_multicast() {
        bail!("{context}: source_addr must be a unicast address (got multicast '{src}')");
    }
    if bind.is_ipv4() != matches!(src_ip, std::net::IpAddr::V4(_)) {
        bail!(
            "{context}: source_addr '{src}' must be the same address family as bind_addr '{bind_addr}'"
        );
    }
    Ok(())
}

/// Validates that the RTP output dest, bind, and interface addresses use consistent address families.
fn validate_rtp_output_addr_family(rtp: &RtpOutputConfig) -> Result<()> {
    let dest: SocketAddr = rtp.dest_addr.parse()?;

    if let Some(ref bind) = rtp.bind_addr {
        let bind_addr: SocketAddr = bind.parse()?;
        if dest.is_ipv4() != bind_addr.is_ipv4() {
            bail!(
                "RTP output '{}': dest_addr '{}' and bind_addr '{}' must use the same address family",
                rtp.id, rtp.dest_addr, bind
            );
        }
    }

    if let Some(ref iface) = rtp.interface_addr {
        let iface_ip: std::net::IpAddr = iface.parse()?;
        if dest.is_ipv4() != iface_ip.is_ipv4() {
            bail!(
                "RTP output '{}': dest_addr '{}' and interface_addr '{}' must use the same address family",
                rtp.id, rtp.dest_addr, iface
            );
        }
    }

    Ok(())
}

/// Validates SMPTE 2022-1 FEC parameters.
///
/// Checks that `columns` (L parameter) is in the range 1..=20 and `rows` (D parameter)
/// is in the range 4..=20.
fn validate_fec(fec: &FecConfig) -> Result<()> {
    if fec.columns < 1 || fec.columns > 20 {
        bail!("FEC columns must be 1-20, got {}", fec.columns);
    }
    if fec.rows < 4 || fec.rows > 20 {
        bail!("FEC rows must be 4-20, got {}", fec.rows);
    }
    Ok(())
}

/// Validates an [`NmosRegistrationConfig`] block.
///
/// Length-bounded URL + token, parseable scheme, supported API version, and
/// sensible heartbeat / timeout ranges. Disabled blocks are still validated so
/// re-enabling at runtime does not surface a fresh error.
pub fn validate_nmos_registration(c: &crate::config::models::NmosRegistrationConfig) -> Result<()> {
    if c.registry_url.is_empty() {
        bail!("nmos_registration.registry_url cannot be empty");
    }
    if c.registry_url.len() > 2048 {
        bail!("nmos_registration.registry_url must be at most 2048 characters");
    }
    if !(c.registry_url.starts_with("http://") || c.registry_url.starts_with("https://")) {
        bail!(
            "nmos_registration.registry_url must start with http:// or https:// (got {:?})",
            c.registry_url
        );
    }
    // Reject trailing slashes / explicit path components — the client owns the
    // `/x-nmos/registration/<api_version>/...` suffix.
    if c.registry_url.trim_end_matches('/').contains("/x-nmos") {
        bail!(
            "nmos_registration.registry_url should be the registry's base URL (scheme://host[:port]); \
             do not include /x-nmos/... — got {:?}",
            c.registry_url
        );
    }
    match c.api_version.as_str() {
        "v1.3" => {}
        other => bail!(
            "nmos_registration.api_version: only 'v1.3' is supported in this release (got {:?})",
            other
        ),
    }
    if !(1..=60).contains(&c.heartbeat_interval_secs) {
        bail!(
            "nmos_registration.heartbeat_interval_secs must be between 1 and 60 (got {})",
            c.heartbeat_interval_secs
        );
    }
    if !(1..=30).contains(&c.request_timeout_secs) {
        bail!(
            "nmos_registration.request_timeout_secs must be between 1 and 30 (got {})",
            c.request_timeout_secs
        );
    }
    if let Some(ref t) = c.bearer_token {
        if t.len() > 4096 {
            bail!("nmos_registration.bearer_token must be at most 4096 characters");
        }
        if t.is_empty() {
            bail!(
                "nmos_registration.bearer_token must be omitted (or null) when not in use, not empty"
            );
        }
    }
    Ok(())
}

/// Validate the remote-upgrade configuration block.
///
/// Sanity-checks operator-supplied scheduling fields (channel allowlist
/// contents, version floor parses, install root is absolute, watchdog
/// windows in sane ranges). Trust roots (Fulcio, Rekor, identity allowlist)
/// are compiled into the binary — there is nothing to validate at the
/// config layer for them.
pub fn validate_upgrade_config(c: &crate::config::models::UpgradeConfig) -> Result<()> {
    if c.allowed_channels.is_empty() {
        bail!(
            "upgrades.allowed_channels cannot be empty when an upgrades block is present. \
             Use [\"stable\"] for a typical production node."
        );
    }
    if c.allowed_channels.len() > 8 {
        bail!(
            "upgrades.allowed_channels has {} entries; cap is 8. Sigstore-allowed release \
             channels today are stable / nightly / beta — extra entries are ignored.",
            c.allowed_channels.len()
        );
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for (i, ch) in c.allowed_channels.iter().enumerate() {
        if ch.is_empty() {
            bail!("upgrades.allowed_channels[{i}] is empty");
        }
        if ch.len() > 32 {
            bail!("upgrades.allowed_channels[{i}] = {ch:?} must be ≤ 32 chars");
        }
        if !ch.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            bail!(
                "upgrades.allowed_channels[{i}] = {ch:?} must be alphanumeric (with - / _)"
            );
        }
        if !seen.insert(ch.as_str()) {
            bail!("upgrades.allowed_channels[{i}] = {ch:?} is a duplicate");
        }
    }
    if let Some(ref v) = c.min_version {
        semver::Version::parse(v).map_err(|e| {
            anyhow::anyhow!(
                "upgrades.min_version = {v:?} is not a valid semver: {e}"
            )
        })?;
    }
    if c.rollback_grace > 100 {
        bail!(
            "upgrades.rollback_grace = {} is implausibly large (cap 100). \
             Typical production value is 1.",
            c.rollback_grace
        );
    }
    if !c.install_root.is_absolute() {
        bail!(
            "upgrades.install_root = {:?} must be an absolute path; the upgrade \
             machinery rejects relative paths to protect against `cwd`-shifted writes.",
            c.install_root
        );
    }
    let install_root_str = c.install_root.to_string_lossy();
    if install_root_str.len() > 4096 {
        bail!(
            "upgrades.install_root path must be ≤ 4096 characters (got {})",
            install_root_str.len()
        );
    }
    if !(10..=86_400).contains(&c.boot_health_window_secs) {
        bail!(
            "upgrades.boot_health_window_secs = {} must be between 10 and 86400 \
             (default 120)",
            c.boot_health_window_secs
        );
    }
    if !(1..=10).contains(&c.max_boot_attempts) {
        bail!(
            "upgrades.max_boot_attempts = {} must be between 1 and 10 (default 3)",
            c.max_boot_attempts
        );
    }
    Ok(())
}

/// Validates that `addr` is a parseable `ip:port` socket address.
///
/// Uses [`std::net::SocketAddr`] parsing, which accepts both IPv4 and IPv6 formats.
/// The `context` parameter is included in the error message to identify which config
/// field failed validation.
fn validate_socket_addr(addr: &str, context: &str) -> Result<()> {
    addr.parse::<SocketAddr>()
        .map_err(|e| anyhow::anyhow!("{context}: invalid socket address '{addr}': {e}"))?;
    Ok(())
}

/// Validate a dial endpoint shaped as `host:port`. Accepts either:
///   - IPv4 / IPv6 literal `host:port` (e.g. `54.1.2.3:4433`, `[2001:db8::1]:4433`)
///   - DNS-name `host:port` (e.g. `relay.example.com:4433`)
///
/// Rejects: empty input, length >256, unspecified IP literals
/// (`0.0.0.0:N`, `[::]:N`), port 0, malformed hostnames. DNS resolution
/// is NOT performed here — that happens at dial time via
/// `tokio::net::lookup_host` so IP changes are picked up without a
/// tunnel reconfig.
///
/// Returned `Ok(())` only guarantees syntactic validity. A name that
/// fails to resolve later surfaces as a connect error, not a config
/// rejection.
pub(crate) fn validate_dialable_host_port(raw: &str, context: &str) -> Result<()> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("{context}: must not be empty");
    }
    if s.len() > 256 {
        bail!("{context}: too long (max 256 chars)");
    }
    if let Ok(sa) = s.parse::<SocketAddr>() {
        if sa.ip().is_unspecified() {
            bail!(
                "{context}: '{s}' is an unspecified (listen-only) address; \
                 use the address remote peers actually dial"
            );
        }
        if sa.port() == 0 {
            bail!("{context}: port must be non-zero");
        }
        return Ok(());
    }
    let (host, port_str) = s
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("{context}: '{s}' must be host:port"))?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow::anyhow!("{context}: invalid port '{port_str}'"))?;
    if port == 0 {
        bail!("{context}: port must be non-zero");
    }
    if host.is_empty() || host.len() > 253 {
        bail!("{context}: host '{host}' length must be 1..=253");
    }
    let label_ok = |label: &str| -> bool {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if !host.split('.').all(label_ok) {
        bail!(
            "{context}: host '{host}' is not a valid IPv4/IPv6 literal or DNS name"
        );
    }
    Ok(())
}

/// Parse and validate a list of bind-address strings (e.g. `["0.0.0.0", "[::]"]`)
/// into [`std::net::IpAddr`] values. Strips surrounding `[...]` brackets on v6
/// entries so URL-style spelling is accepted. Rejects empty lists, duplicate
/// entries, and malformed addresses.
pub fn parse_listen_addrs(entries: &[String], context: &str) -> Result<Vec<std::net::IpAddr>> {
    let mut out = Vec::new();
    for raw in entries {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let stripped = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(trimmed);
        let addr: std::net::IpAddr = stripped
            .parse()
            .map_err(|e| anyhow::anyhow!("{context}: invalid bind address '{trimmed}': {e}"))?;
        if out.contains(&addr) {
            anyhow::bail!("{context}: duplicate bind address '{trimmed}'");
        }
        out.push(addr);
    }
    if out.is_empty() {
        anyhow::bail!("{context}: bind address list must not be empty");
    }
    Ok(out)
}

/// Validate a list of browser origins (RFC 6454 serialisation: `scheme://host`
/// with an optional `:port`, no path, no trailing slash, no wildcard).
///
/// These are compared verbatim against a request's `Origin` header, so a
/// trailing slash or an embedded path would silently never match — accepting
/// one would be a config field that looks applied and does nothing, which is
/// precisely the trap this surface must not repeat.
pub fn validate_browser_origins(entries: &[String], context: &str) -> Result<()> {
    const MAX_ORIGINS: usize = 16;
    if entries.len() > MAX_ORIGINS {
        bail!("{context}: at most {MAX_ORIGINS} origins may be listed, got {}", entries.len());
    }
    for raw in entries {
        if raw.trim() != raw {
            bail!("{context}: origin '{raw}' has leading or trailing whitespace");
        }
        if raw.is_empty() || raw.len() > 255 {
            bail!("{context}: origin must be 1..=255 characters, got {}", raw.len());
        }
        if raw.contains('*') {
            bail!(
                "{context}: origin '{raw}' must name one exact origin — a wildcard \
                 would readmit every web page the operator loads"
            );
        }
        let Some((scheme, authority)) = raw.split_once("://") else {
            bail!("{context}: origin '{raw}' must be of the form 'https://host[:port]'");
        };
        if scheme != "http" && scheme != "https" {
            bail!("{context}: origin '{raw}': scheme must be 'http' or 'https'");
        }
        if authority.is_empty() || authority.contains('/') {
            bail!(
                "{context}: origin '{raw}' must carry a host and no path — a browser \
                 sends only 'scheme://host[:port]' in Origin, so anything more never matches"
            );
        }
    }
    Ok(())
}

/// Validate an `InterfaceBinding`.
///
/// `name` must satisfy the Linux `IFNAMSIZ` constraint (1..=15 bytes,
/// alphanumeric + `._-`). `strict` is checked at bind time against the
/// runtime `interface-binding-strict` capability — config-load only
/// rejects names that can never be valid (length / character set).
pub fn validate_interface_binding(
    binding: &crate::config::models::InterfaceBinding,
    context: &str,
) -> Result<()> {
    validate_interface_name(binding.name.as_str(), context)
}

/// Validate a Linux network-interface name against the kernel `IFNAMSIZ`
/// constraint (1..=15 bytes; alphanumeric + `.` / `_` / `-`). Shared by
/// [`validate_interface_binding`] and the cellular `wake_uplink` command.
pub fn validate_interface_name(name: &str, context: &str) -> Result<()> {
    if name.is_empty() || name.len() > 15 {
        anyhow::bail!(
            "{context}: interface name must be 1..=15 bytes (Linux IFNAMSIZ); got {} bytes",
            name.len()
        );
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-') {
        anyhow::bail!(
            "{context}: interface name '{name}' contains invalid characters \
             (allowed: alphanumeric, '.', '_', '-')"
        );
    }
    Ok(())
}

/// Validate an operator-supplied cellular data APN (e.g. on the `wake_uplink`
/// command). APNs are short host-label-style identifiers; the constrained
/// character set is also a hard injection guard — the value flows into the host
/// keeper's newline-delimited request file and into its
/// `mmcli --simple-connect="apn=<apn>,ip-type=..."` argument, so a comma,
/// newline, quote, space, or control char could corrupt the request or inject
/// extra connect parameters. Reject all of them.
pub fn validate_apn(apn: &str, context: &str) -> Result<()> {
    if apn.is_empty() || apn.len() > 100 {
        anyhow::bail!("{context}: APN must be 1..=100 chars; got {}", apn.len());
    }
    if !apn.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_') {
        anyhow::bail!(
            "{context}: APN '{apn}' contains invalid characters \
             (allowed: alphanumeric, '.', '_', '-')"
        );
    }
    Ok(())
}

/// Validate the structured-JSON log shipper configuration.
///
/// Per-target rules:
/// * `file` — `path` non-empty, ≤ 4096 chars, no NUL bytes; `max_size_mb`
///   must be in `1..=4096`; `max_backups` must be ≤ 100.
/// * `syslog` — `addr` must parse as a `host:port` socket address.
/// * `stdout` — no extra checks.
pub fn validate_logging_config(logging: &LoggingConfig) -> Result<()> {
    let Some(ref target) = logging.json_target else {
        return Ok(());
    };
    match target {
        JsonLogTarget::Stdout { .. } => Ok(()),
        JsonLogTarget::File {
            path,
            max_size_mb,
            max_backups,
            ..
        } => {
            if path.is_empty() {
                bail!("logging.json_target file: path cannot be empty");
            }
            if path.len() > 4096 {
                bail!("logging.json_target file: path too long (max 4096 chars)");
            }
            if path.contains('\0') {
                bail!("logging.json_target file: path must not contain NUL bytes");
            }
            if !(1..=4096).contains(max_size_mb) {
                bail!(
                    "logging.json_target file: max_size_mb must be in 1..=4096 (got {})",
                    max_size_mb
                );
            }
            if *max_backups > 100 {
                bail!(
                    "logging.json_target file: max_backups must be ≤ 100 (got {})",
                    max_backups
                );
            }
            Ok(())
        }
        JsonLogTarget::Syslog { addr, .. } => {
            validate_socket_addr(addr, "logging.json_target syslog addr")
        }
    }
}

/// Validates that `addr` is a parseable IP address (without port).
///
/// Uses [`std::net::IpAddr`] parsing, which accepts both IPv4 and IPv6 formats.
/// The `context` parameter is included in the error message to identify which config
/// field failed validation.
fn validate_ip_addr(addr: &str, context: &str) -> Result<()> {
    addr.parse::<std::net::IpAddr>()
        .map_err(|e| anyhow::anyhow!("{context}: invalid IP address '{addr}': {e}"))?;
    Ok(())
}

/// What a write route holds a tunnel it adds or changes to:
/// [`validate_tunnel`], and a direct tunnel's `tunnel_psk`
/// (`TunnelConfig::require_direct_psk`), without which neither direct start
/// path starts it. `POST /api/v1/tunnels` and WS `create_tunnel` apply it
/// after keeping the secrets of the tunnel they replace
/// (`TunnelConfig::keep_held_secrets`), and `PUT /api/v1/config` and WS
/// `update_config` to each tunnel the config adds or changes
/// ([`validate_changed_tunnels`]). The load does not, so a node holding a
/// tunnel it refuses still boots.
pub fn validate_tunnel_write(tunnel: &crate::tunnel::TunnelConfig) -> Result<()> {
    validate_tunnel(tunnel)?;
    tunnel.require_direct_psk()
}

/// Hold every tunnel a whole config adds or changes to
/// [`validate_tunnel_write`], as `POST /api/v1/tunnels` holds it, once the
/// node's secrets are back in it (`SecretsConfig::merge_into`): on
/// `PUT /api/v1/config` and WS `update_config`. Neither may leave a tunnel
/// that will not start, since a changed tunnel is torn down before its new
/// definition starts, or that crosses a relay unencrypted — a `null` on a
/// relay tunnel's `tunnel_encryption_key` (`forget_nulled`) is refused.
///
/// A tunnel the config holds as it runs is not checked: `validate_config`
/// does not run these rules, since it is also the boot gate, so a node may
/// hold a tunnel they refuse, and refusing it here would refuse every edit
/// put back around it.
pub fn validate_changed_tunnels(
    old: &[crate::tunnel::TunnelConfig],
    new: &[crate::tunnel::TunnelConfig],
) -> Result<()> {
    for tunnel in new.iter().filter(|t| !old.contains(t)) {
        validate_tunnel_write(tunnel)?;
    }
    Ok(())
}

/// Validates a tunnel configuration.
pub fn validate_tunnel(tunnel: &crate::tunnel::TunnelConfig) -> Result<()> {
    validate_id(&tunnel.id, "Tunnel")?;
    // Tunnel IDs must be valid UUIDs to prevent predictable v5 derivation
    if uuid::Uuid::parse_str(&tunnel.id).is_err() {
        bail!(
            "Tunnel '{}': id must be a valid UUID (e.g., '550e8400-e29b-41d4-a716-446655440000')",
            tunnel.id
        );
    }
    validate_name(&tunnel.name, "Tunnel")?;

    // Validate local address
    validate_socket_addr(&tunnel.local_addr, "Tunnel local_addr")?;

    // The native plain-UDP transport (no QUIC) only carries UDP media
    // (SRT/RIST). TCP tunnels require QUIC's reliable streams.
    if tunnel.transport == crate::tunnel::config::TunnelTransport::Udp
        && tunnel.protocol != crate::tunnel::config::TunnelProtocol::Udp
    {
        bail!(
            "Tunnel '{}': transport=udp (native, no QUIC) requires protocol=udp — \
             TCP tunnels must use the QUIC transport",
            tunnel.id
        );
    }

    // Mode-specific validation
    match tunnel.mode {
        crate::tunnel::config::TunnelMode::Relay => {
            let relays = tunnel.effective_relays();
            if relays.is_empty() {
                bail!(
                    "Tunnel '{}': at least one relay address is required for relay mode (set `relay_addrs`)",
                    tunnel.id
                );
            }
            if relays.len() > crate::tunnel::config::MAX_RELAY_ADDRS {
                bail!(
                    "Tunnel '{}': at most {} relay addresses are allowed (primary + backup), got {}",
                    tunnel.id,
                    crate::tunnel::config::MAX_RELAY_ADDRS,
                    relays.len()
                );
            }
            // Dedup on the normalised string form. Two different DNS
            // names can resolve to the same IP — that's not a config
            // duplicate. DNS is case-insensitive so lowercase before
            // comparing.
            let mut seen: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for (idx, addr) in relays.iter().enumerate() {
                let ctx = format!("Tunnel '{}': relay_addrs[{}]", tunnel.id, idx);
                validate_dialable_host_port(addr, &ctx)?;
                let key = addr.trim().to_ascii_lowercase();
                if !seen.insert(key) {
                    bail!(
                        "Tunnel '{}': relay_addrs contains duplicate address '{}'",
                        tunnel.id,
                        addr
                    );
                }
            }

            // Failback RTT gate: only meaningful with a backup relay, and must
            // be a sensible value (0..=5000 ms).
            if let Some(gate) = tunnel.max_rtt_failback_increase_ms
                && gate > 5000
            {
                bail!(
                    "Tunnel '{}': max_rtt_failback_increase_ms must be <= 5000 (got {})",
                    tunnel.id,
                    gate
                );
            }
        }
        crate::tunnel::config::TunnelMode::Direct => {
            match tunnel.direction {
                crate::tunnel::config::TunnelDirection::Egress => {
                    if tunnel.peer_addr.is_none() {
                        bail!("Tunnel '{}': peer_addr is required for direct egress", tunnel.id);
                    }
                }
                crate::tunnel::config::TunnelDirection::Ingress => {
                    if tunnel.direct_listen_addr.is_none() {
                        bail!("Tunnel '{}': direct_listen_addr is required for direct ingress", tunnel.id);
                    }
                }
            }
        }
    }

    // Validate tunnel encryption key
    if let Some(ref key) = tunnel.tunnel_encryption_key {
        if key.len() != 64 {
            bail!(
                "Tunnel '{}': tunnel_encryption_key must be exactly 64 hex characters (32 bytes), got {} chars",
                tunnel.id, key.len()
            );
        }
        if !key.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("Tunnel '{}': tunnel_encryption_key must contain only hex characters", tunnel.id);
        }
    } else if tunnel.mode == crate::tunnel::config::TunnelMode::Relay {
        bail!(
            "Tunnel '{}': tunnel_encryption_key is required for relay mode (end-to-end encryption)",
            tunnel.id
        );
    }

    // Validate tunnel bind secret (relay authentication)
    if let Some(ref key) = tunnel.tunnel_bind_secret {
        if key.len() != 64 {
            bail!(
                "Tunnel '{}': tunnel_bind_secret must be exactly 64 hex characters (32 bytes), got {} chars",
                tunnel.id, key.len()
            );
        }
        if !key.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("Tunnel '{}': tunnel_bind_secret must contain only hex characters", tunnel.id);
        }
    }

    // Validate optional string field lengths
    if let Some(ref s) = tunnel.tunnel_psk
        && s.len() > 256 {
            bail!("Tunnel '{}': tunnel_psk must be at most 256 characters", tunnel.id);
        }
    if let Some(ref addr) = tunnel.peer_addr
        && addr.len() > 256 {
            bail!("Tunnel '{}': peer_addr must be at most 256 characters", tunnel.id);
        }
    if let Some(ref addr) = tunnel.direct_listen_addr {
        validate_socket_addr(addr, &format!("Tunnel '{}' direct_listen_addr", tunnel.id))?;
    }

    // ── Per-tunnel uplink (NIC) pinning ──────────────────────────────────
    // Honoured only on the native plain-UDP carrier — the QUIC carrier has no
    // per-socket pin, so accepting these there would be a silent no-op.
    let has_pin =
        tunnel.interface.is_some() || tunnel.source.is_some() || tunnel.gateway.is_some();
    if has_pin && tunnel.transport != crate::tunnel::config::TunnelTransport::Udp {
        bail!(
            "Tunnel '{}': interface/source/gateway uplink pinning is only supported on \
             transport=udp (the native plain-UDP carrier); the QUIC carrier has no per-socket pin",
            tunnel.id
        );
    }
    // A direct ingress (listener) tunnel never applies the pin: the Ingress arm
    // of run_native_direct_tunnel binds a listener on the host default route, so
    // a pin here would be a silent no-op. Reject it loudly. Relay mode (both
    // directions) and direct egress DO apply the pin, so leave those untouched.
    if has_pin
        && tunnel.mode == crate::tunnel::config::TunnelMode::Direct
        && tunnel.direction == crate::tunnel::config::TunnelDirection::Ingress
    {
        bail!(
            "Tunnel '{}': interface/source/gateway are not honoured on a direct ingress (listener) \
             tunnel — the listener uses the host default route; pin the egress/source side instead",
            tunnel.id
        );
    }
    // Mirror the bonded UDP leg rules (BondPathTransportConfig::Udp).
    if let Some(iface) = &tunnel.interface {
        // IFNAMSIZ is 16 on Linux (15 chars + NUL). Portable limit so configs
        // validate identically on every platform.
        if iface.is_empty() || iface.len() > 15 {
            bail!("Tunnel '{}': interface name must be 1..=15 chars", tunnel.id);
        }
        if iface.contains('\0') {
            bail!("Tunnel '{}': interface must not contain NUL", tunnel.id);
        }
    }
    if let Some(gw) = &tunnel.gateway {
        let gw_ip: std::net::IpAddr = gw
            .parse()
            .map_err(|_| anyhow::anyhow!("Tunnel '{}': invalid gateway IP '{gw}'", tunnel.id))?;
        let src = tunnel.source.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "Tunnel '{}': `gateway` mode requires `source` (this box's address in the \
                 gateway's subnet, e.g. 192.168.10.2/24)",
                tunnel.id
            )
        })?;
        let src_net = crate::engine::bond_routing::SourceNet::parse(src)
            .map_err(|e| anyhow::anyhow!("Tunnel '{}': {e}", tunnel.id))?;
        if src_net.addr.is_ipv4() != gw_ip.is_ipv4() {
            bail!(
                "Tunnel '{}': gateway and source must be the same IP family",
                tunnel.id
            );
        }
        if !same_subnet(src_net.addr, gw_ip, src_net.prefix) {
            bail!(
                "Tunnel '{}': gateway {gw} is not inside the source subnet {src}/{} — it would be unreachable",
                tunnel.id,
                src_net.prefix
            );
        }
        if tunnel.interface.is_none() {
            bail!(
                "Tunnel '{}': `gateway` mode requires `interface` (the NIC the routers are reachable on)",
                tunnel.id
            );
        }
    } else if let Some(src) = &tunnel.source {
        // Source-only: pins the egress source IP without policy routing. Must parse.
        crate::engine::bond_routing::SourceNet::parse(src)
            .map_err(|e| anyhow::anyhow!("Tunnel '{}': {e}", tunnel.id))?;
    }

    Ok(())
}

// ── Port conflict detection ──────────────────────────────────────────

/// Protocol family for port conflict grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proto {
    Tcp,
    Udp,
}

impl std::fmt::Display for Proto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Proto::Tcp => write!(f, "TCP"),
            Proto::Udp => write!(f, "UDP"),
        }
    }
}

/// A port that a component intends to bind.
struct BoundPort {
    port: u16,
    proto: Proto,
    /// True when bound to 0.0.0.0 / :: (conflicts with any specific IP on same port).
    wildcard: bool,
    ip: std::net::IpAddr,
    label: String,
}

/// Check whether two bound-port entries conflict.
///
/// Two entries conflict when they share the same port and protocol AND either
/// one is a wildcard bind or both specify the same IP.
fn ports_conflict(a: &BoundPort, b: &BoundPort) -> bool {
    a.port == b.port
        && a.proto == b.proto
        && (a.wildcard || b.wildcard || a.ip == b.ip)
}

/// Human-readable role of an SRT endpoint's `local_addr` bind, for
/// port-conflict messages. A caller binds `local_addr` as its *source*
/// socket (bind-then-connect); listener/rendezvous bind it as the listen
/// address. Used only to label registered binds.
fn srt_bind_role(mode: SrtMode) -> &'static str {
    match mode {
        SrtMode::Caller => "caller source bind",
        SrtMode::Listener => "listener",
        SrtMode::Rendezvous => "rendezvous",
    }
}

/// Reject the self-connect config: a caller binds `local_addr` as its source
/// socket and then connects to `remote_addr`, so identical values make it dial
/// itself — the classic `connecting 127.0.0.1:9001 -> 127.0.0.1:9001` with no
/// usable output (`bitrate_bps: 0`) and an endless reconnect loop. Only a
/// caller can hit this (listener/rendezvous don't connect outbound from
/// `local_addr`). Port *collisions* against other local binds (a co-located
/// egress tunnel, another caller's pinned source port) are caught separately
/// by [`validate_port_conflicts`]; this guard is the exact-equality net.
fn reject_srt_caller_self_connect(
    local_addr: &str,
    remote_addr: Option<&str>,
    context: &str,
) -> Result<()> {
    let Some(remote) = remote_addr else {
        return Ok(());
    };
    if let (Ok(local_sa), Ok(remote_sa)) = (
        local_addr.parse::<SocketAddr>(),
        remote.parse::<SocketAddr>(),
    ) && local_sa == remote_sa
    {
        bail!(
            "{context}: local_addr ({local_addr}) must not equal remote_addr — a caller \
             binds local_addr as its source socket and connects to remote_addr, so identical \
             values make it dial itself and produce no output. For a caller, local_addr is the \
             source socket: leave it ephemeral (0.0.0.0:0) unless you must pin a source \
             interface/port, and never set it to the destination."
        );
    }
    Ok(())
}

/// Cross-entity port-conflict check for a **prospective** config: `config`
/// with `input` substituted (replacing any entry of the same id, otherwise
/// appended).
///
/// [`validate_config`] runs the same check at load, but the hot-add paths
/// (`create_input` / `update_input` / `add_input` over the manager WS, and
/// the local REST mirrors) validate only the entity in isolation. A live
/// edit could therefore introduce a clash the *running* process tolerates —
/// the new listener simply fails to bind, or the entity is inert — which
/// then becomes a hard startup failure on the next restart. The node runs
/// happily for days and refuses to boot at the worst possible moment.
/// Hardware-confirmed on bilby-z440: a manager-side edit put an SRT output
/// on the same UDP port as an egress tunnel, and the box crash-looped ten
/// times into the systemd restart limit after an unrelated reboot.
pub fn validate_port_conflicts_with_input(
    config: &AppConfig,
    input: &InputDefinition,
) -> Result<()> {
    let mut probe = config.clone();
    probe.inputs.retain(|i| i.id != input.id);
    probe.inputs.push(input.clone());
    validate_port_conflicts(&probe)
}

/// Whether two input definitions bind a local address in common, as
/// [`validate_port_conflicts`] judges two inputs of one config: one protocol
/// and port, on one address or with either on the wildcard. Multicast and
/// ephemeral (port 0) binds share nothing. An input that conflicts with
/// itself, which no valid config holds, shares one with any. For
/// `update_config`, which reconciles a flow letting an address go ahead of a
/// flow taking it on.
pub fn inputs_share_a_bind(a: &InputDefinition, b: &InputDefinition) -> bool {
    let mut probe = AppConfig::default();
    // The two inputs alone: port 0 is passed over, so the API binds nothing.
    probe.server.listen_port = 0;
    probe.monitor = None;
    probe.tunnels.clear();
    probe.outputs.clear();
    probe.inputs = vec![a.clone(), b.clone()];
    validate_port_conflicts(&probe).is_err()
}

/// Output twin of [`validate_port_conflicts_with_input`].
pub fn validate_port_conflicts_with_output(
    config: &AppConfig,
    output: &OutputConfig,
) -> Result<()> {
    let mut probe = config.clone();
    let id = output.id().to_string();
    probe.outputs.retain(|o| o.id() != id);
    probe.outputs.push(output.clone());
    validate_port_conflicts(&probe)
}

/// Tunnel twin of [`validate_port_conflicts_with_input`].
pub fn validate_port_conflicts_with_tunnel(
    config: &AppConfig,
    tunnel: &crate::tunnel::TunnelConfig,
) -> Result<()> {
    let mut probe = config.clone();
    probe.tunnels.retain(|t| t.id != tunnel.id);
    probe.tunnels.push(tunnel.clone());
    validate_port_conflicts(&probe)
}

/// Validates that no two components in the config try to bind the same local
/// port.  Called at the end of [`validate_config`] after individual component
/// validation has already passed.
fn validate_port_conflicts(config: &AppConfig) -> Result<()> {
    let mut ports: Vec<BoundPort> = Vec::new();

    // Helper: parse a socket address and register it, checking for conflicts.
    let mut register = |addr_str: &str, proto: Proto, label: String| -> Result<()> {
        let addr: SocketAddr = match addr_str.parse() {
            Ok(a) => a,
            Err(_) => return Ok(()), // unparseable addresses are caught by other validators
        };

        // Skip ephemeral ports (port 0) — the OS picks a random port at bind time.
        if addr.port() == 0 {
            return Ok(());
        }

        // Skip multicast addresses — multiple binds with SO_REUSEADDR are valid.
        if addr.ip().is_multicast() {
            return Ok(());
        }

        let entry = BoundPort {
            port: addr.port(),
            proto,
            wildcard: addr.ip().is_unspecified(),
            ip: addr.ip(),
            label,
        };

        for existing in &ports {
            if ports_conflict(existing, &entry) {
                bail!(
                    "Port conflict: {} and {} both bind {} port {}. \
                     Change one of their addresses to avoid the conflict.",
                    existing.label,
                    entry.label,
                    proto,
                    addr.port()
                );
            }
        }

        ports.push(entry);
        Ok(())
    };

    // ── Edge API server ──
    let server_addr = format!("{}:{}", config.server.listen_addr, config.server.listen_port);
    register(&server_addr, Proto::Tcp, "Edge API server".to_string())?;

    // ── Monitor dashboard ──
    if let Some(ref monitor) = config.monitor {
        let monitor_addr = format!("{}:{}", monitor.listen_addr, monitor.listen_port);
        register(&monitor_addr, Proto::Tcp, "Monitor dashboard".to_string())?;
    }

    // ── Tunnels ──
    for tunnel in &config.tunnels {
        if !tunnel.enabled {
            continue;
        }
        let proto = match tunnel.protocol {
            crate::tunnel::config::TunnelProtocol::Tcp => Proto::Tcp,
            crate::tunnel::config::TunnelProtocol::Udp => Proto::Udp,
        };
        // Egress tunnels bind local_addr to listen for local traffic.
        // Ingress tunnels use local_addr as a forward destination (no local bind).
        if tunnel.direction == crate::tunnel::config::TunnelDirection::Egress {
            register(
                &tunnel.local_addr,
                proto,
                format!("Tunnel '{}' ({} egress)", tunnel.name, proto),
            )?;
        }
        // Direct mode ingress binds a QUIC listener on direct_listen_addr.
        if tunnel.mode == crate::tunnel::config::TunnelMode::Direct
            && tunnel.direction == crate::tunnel::config::TunnelDirection::Ingress
            && let Some(ref addr) = tunnel.direct_listen_addr {
                register(
                    addr,
                    Proto::Udp, // QUIC runs over UDP
                    format!("Tunnel '{}' (direct QUIC listener)", tunnel.name),
                )?;
            }
    }

    // ── Inputs ──
    for input in &config.inputs {
        let label_prefix = format!("Input '{}' [{}]", input.name, input.id);
        match &input.config {
            // Binds no socket — its sources are other inputs on this node, and
            // each of those registers its own bind.
            #[cfg(feature = "multiviewer")]
            InputConfig::Mosaic(_) => {}
            InputConfig::Rtp(cfg) => {
                register(&cfg.bind_addr, Proto::Udp, format!("{label_prefix} (RTP)"))?;
                if let Some(ref red) = cfg.redundancy {
                    register(
                        &red.bind_addr,
                        Proto::Udp,
                        format!("{label_prefix} (RTP redundancy leg 2)"),
                    )?;
                }
            }
            InputConfig::Udp(cfg) => {
                register(&cfg.bind_addr, Proto::Udp, format!("{label_prefix} (UDP)"))?;
            }
            InputConfig::Srt(cfg) => {
                // Every mode binds local_addr: listener/rendezvous bind the
                // listen port; a caller binds its *source* socket too (defaults
                // to ephemeral 0.0.0.0:0, which `register` skips). Register
                // whatever is pinned so a caller's pinned source port colliding
                // with a co-located egress tunnel is caught here, not at runtime
                // as an endless reconnect with no output.
                if let Some(ref addr) = cfg.local_addr {
                    register(
                        addr,
                        Proto::Udp,
                        format!("{label_prefix} (SRT {})", srt_bind_role(cfg.mode)),
                    )?;
                }
                if let Some(ref red) = cfg.redundancy
                    && let Some(ref addr) = red.local_addr {
                        register(
                            addr,
                            Proto::Udp,
                            format!("{label_prefix} (SRT redundancy leg 2)"),
                        )?;
                    }
            }
            InputConfig::Rist(cfg) => {
                // RIST binds RTP on the even port and RTCP on port+1. Register
                // both so a clashing input is caught at config load time.
                register(&cfg.bind_addr, Proto::Udp, format!("{label_prefix} (RIST RTP)"))?;
                if let Ok(sa) = cfg.bind_addr.parse::<SocketAddr>() {
                    let rtcp = SocketAddr::new(sa.ip(), sa.port().wrapping_add(1));
                    register(&rtcp.to_string(), Proto::Udp, format!("{label_prefix} (RIST RTCP)"))?;
                }
                if let Some(ref red) = cfg.redundancy {
                    register(
                        &red.bind_addr,
                        Proto::Udp,
                        format!("{label_prefix} (RIST leg 2 RTP)"),
                    )?;
                    if let Ok(sa) = red.bind_addr.parse::<SocketAddr>() {
                        let rtcp = SocketAddr::new(sa.ip(), sa.port().wrapping_add(1));
                        register(
                            &rtcp.to_string(),
                            Proto::Udp,
                            format!("{label_prefix} (RIST leg 2 RTCP)"),
                        )?;
                    }
                }
            }
            InputConfig::Rtmp(cfg) => {
                register(
                    &cfg.listen_addr,
                    Proto::Tcp,
                    format!("{label_prefix} (RTMP server)"),
                )?;
            }
            InputConfig::St2110_30(cfg) | InputConfig::St2110_31(cfg) => {
                register(&cfg.bind_addr, Proto::Udp, format!("{label_prefix} (ST 2110)"))?;
                if let Some(ref red) = cfg.redundancy {
                    register(
                        &red.addr,
                        Proto::Udp,
                        format!("{label_prefix} (ST 2110 redundancy leg 2)"),
                    )?;
                }
            }
            InputConfig::St2110_40(cfg) => {
                register(
                    &cfg.bind_addr,
                    Proto::Udp,
                    format!("{label_prefix} (ST 2110-40)"),
                )?;
                if let Some(ref red) = cfg.redundancy {
                    register(
                        &red.addr,
                        Proto::Udp,
                        format!("{label_prefix} (ST 2110-40 redundancy leg 2)"),
                    )?;
                }
            }
            InputConfig::RtpAudio(cfg) => {
                register(
                    &cfg.bind_addr,
                    Proto::Udp,
                    format!("{label_prefix} (RTP audio)"),
                )?;
                if let Some(ref red) = cfg.redundancy {
                    register(
                        &red.addr,
                        Proto::Udp,
                        format!("{label_prefix} (RTP audio redundancy leg 2)"),
                    )?;
                }
            }
            InputConfig::St2110_20(cfg) => {
                register(&cfg.bind_addr, Proto::Udp, format!("{label_prefix} (ST 2110-20)"))?;
                if let Some(ref red) = cfg.redundancy {
                    register(&red.addr, Proto::Udp, format!("{label_prefix} (ST 2110-20 leg 2)"))?;
                }
            }
            InputConfig::St2110_23(cfg) => {
                for (i, s) in cfg.sub_streams.iter().enumerate() {
                    register(
                        &s.bind_addr,
                        Proto::Udp,
                        format!("{label_prefix} (ST 2110-23 sub_streams[{i}])"),
                    )?;
                    if let Some(ref red) = s.redundancy {
                        register(
                            &red.addr,
                            Proto::Udp,
                            format!("{label_prefix} (ST 2110-23 sub_streams[{i}] leg 2)"),
                        )?;
                    }
                }
            }
            // WebRTC WHIP-server input binds `bind_addr` (its ICE/UDP socket).
            // A pinned port can collide with a co-located tunnel, so register
            // it. The unset/default case binds 0.0.0.0:0 — `register` skips
            // ephemeral. WHEP (client pull) and RTSP (client pull) dial out and
            // don't pin a local port.
            InputConfig::Webrtc(cfg) => {
                if let Some(ref addr) = cfg.bind_addr {
                    register(addr, Proto::Udp, format!("{label_prefix} (WebRTC WHIP)"))?;
                }
            }
            InputConfig::Rtsp(_) | InputConfig::Whep(_) => {}
            // Bonded inputs bind per-path — register each receiver-role
            // path's local port. Client / sender-role paths don't
            // occupy a specific local port so there's nothing to
            // pre-register for conflict detection.
            InputConfig::Bonded(cfg) => {
                for (i, p) in cfg.paths.iter().enumerate() {
                    if let Some(bind) = bond_path_bind_addr(&p.transport, /* sender_mode */ false) {
                        register(
                            &bind,
                            Proto::Udp,
                            format!("{label_prefix} (bonded path[{i}] {})", p.name),
                        )?;
                    }
                }
            }
            // Synthetic input doesn't bind a socket.
            InputConfig::TestPattern(_) => {}
            // Media player reads from local disk — no socket bind.
            InputConfig::MediaPlayer(_) => {}
            // Replay reads from the local replay store — no socket bind.
            InputConfig::Replay(_) => {}
            // MXL inputs attach to a shared-memory domain — no socket bind.
            InputConfig::MxlVideo(_) | InputConfig::MxlAudio(_) | InputConfig::MxlAnc(_) | InputConfig::Sdi(_) => {}
        }
    }

    // ── Outputs (only those that bind specific local ports) ──
    //
    // Outputs that don't accept a `bind_addr` (push-style: RTMP/HLS/CMAF/WebRTC)
    // and outputs whose bind is left ephemeral (`bind_addr` unset, defaulting to
    // `0.0.0.0:0`) are skipped — they cannot collide because the OS picks a
    // free port. When the operator pins `bind_addr` to a specific port we DO
    // register it so a collision with another input/output/server is caught.
    for output in &config.outputs {
        let label_prefix = format!("Output '{}' [{}]", output.name(), output.id());
        match output {
            OutputConfig::Srt(cfg) => {
                // Register local_addr for every mode — a caller binds its
                // *source* socket too (ephemeral 0.0.0.0:0 is skipped by
                // `register`; only a pinned source port is checked), so a caller
                // colliding with a co-located egress tunnel is caught here. The
                // local==remote self-connect case is rejected separately in the
                // SRT output validator (reject_srt_caller_self_connect).
                if let Some(ref addr) = cfg.local_addr {
                    register(
                        addr,
                        Proto::Udp,
                        format!("{label_prefix} (SRT {})", srt_bind_role(cfg.mode)),
                    )?;
                }
                if let Some(ref red) = cfg.redundancy
                    && let Some(ref addr) = red.local_addr
                {
                    register(
                        addr,
                        Proto::Udp,
                        format!("{label_prefix} (SRT redundancy leg 2)"),
                    )?;
                }
            }
            OutputConfig::Rtp(cfg) => {
                if let Some(ref addr) = cfg.bind_addr {
                    register(addr, Proto::Udp, format!("{label_prefix} (RTP source bind)"))?;
                }
                if let Some(ref red) = cfg.redundancy
                    && let Some(ref addr) = red.bind_addr
                {
                    register(
                        addr,
                        Proto::Udp,
                        format!("{label_prefix} (RTP source bind, redundancy leg 2)"),
                    )?;
                }
            }
            OutputConfig::Udp(cfg) => {
                if let Some(ref addr) = cfg.bind_addr {
                    register(addr, Proto::Udp, format!("{label_prefix} (UDP source bind)"))?;
                }
            }
            OutputConfig::Rist(cfg) => {
                // RIST sender binds RTP on even port P, RTCP on P+1. When the
                // operator pins `local_addr`, both sockets matter for collision
                // detection.
                if let Some(ref addr) = cfg.local_addr {
                    register(addr, Proto::Udp, format!("{label_prefix} (RIST RTP source bind)"))?;
                    if let Ok(sa) = addr.parse::<SocketAddr>() {
                        let rtcp = SocketAddr::new(sa.ip(), sa.port().wrapping_add(1));
                        register(
                            &rtcp.to_string(),
                            Proto::Udp,
                            format!("{label_prefix} (RIST RTCP source bind)"),
                        )?;
                    }
                }
                if let Some(ref red) = cfg.redundancy
                    && let Some(ref addr) = red.local_addr
                {
                    register(
                        addr,
                        Proto::Udp,
                        format!("{label_prefix} (RIST RTP source bind, leg 2)"),
                    )?;
                    if let Ok(sa) = addr.parse::<SocketAddr>() {
                        let rtcp = SocketAddr::new(sa.ip(), sa.port().wrapping_add(1));
                        register(
                            &rtcp.to_string(),
                            Proto::Udp,
                            format!("{label_prefix} (RIST RTCP source bind, leg 2)"),
                        )?;
                    }
                }
            }
            OutputConfig::St2110_30(cfg) | OutputConfig::St2110_31(cfg) => {
                if let Some(ref addr) = cfg.bind_addr {
                    register(addr, Proto::Udp, format!("{label_prefix} (ST 2110 audio source bind)"))?;
                }
            }
            OutputConfig::St2110_40(cfg) => {
                if let Some(ref addr) = cfg.bind_addr {
                    register(addr, Proto::Udp, format!("{label_prefix} (ST 2110-40 source bind)"))?;
                }
            }
            OutputConfig::St2110_20(cfg) => {
                if let Some(ref addr) = cfg.bind_addr {
                    register(addr, Proto::Udp, format!("{label_prefix} (ST 2110-20 source bind)"))?;
                }
            }
            OutputConfig::St2110_23(cfg) => {
                for (i, s) in cfg.sub_streams.iter().enumerate() {
                    if let Some(ref addr) = s.bind_addr {
                        register(
                            addr,
                            Proto::Udp,
                            format!("{label_prefix} (ST 2110-23 sub_streams[{i}] source bind)"),
                        )?;
                    }
                }
            }
            OutputConfig::RtpAudio(cfg) => {
                if let Some(ref addr) = cfg.bind_addr {
                    register(addr, Proto::Udp, format!("{label_prefix} (RTP audio source bind)"))?;
                }
            }
            OutputConfig::Bonded(cfg) => {
                for (i, p) in cfg.paths.iter().enumerate() {
                    if let Some(bind) = bond_path_bind_addr(&p.transport, /* sender_mode */ true) {
                        register(
                            &bind,
                            Proto::Udp,
                            format!("{label_prefix} (bonded path[{i}] {})", p.name),
                        )?;
                    }
                }
            }
            // Push-style and physical-sink outputs don't bind a local port:
            // RTMP / HLS / CMAF / WebRTC are HTTP-push, Display is a local KMS sink.
            OutputConfig::Rtmp(_)
            | OutputConfig::Hls(_)
            | OutputConfig::Cmaf(_)
            | OutputConfig::Webrtc(_)
            | OutputConfig::Display(_)
            // SDI playout renders to a local DeckLink connector — no socket.
            | OutputConfig::Sdi(_) => {}
            // MXL outputs publish onto a shared-memory bus — no socket bind.
            OutputConfig::MxlVideo(_)
            | OutputConfig::MxlAudio(_)
            | OutputConfig::MxlAnc(_) => {}
        }
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {

    /// A CMAF output must name a backend its own re-encoder can open.
    ///
    /// The general codec validator accepts `h264_auto`, but the CMAF
    /// re-encoder does not resolve it — so the config used to pass, fail at
    /// flow start, and leave the output publishing the source encoding under a
    /// config that says it is being re-encoded.
    #[test]
    fn validate_output_cmaf_refuses_an_unresolvable_auto_codec() {
        use crate::config::models::OutputConfig;
        let out = |codec: &str| -> OutputConfig {
            serde_json::from_str(&format!(
                r#"{{"type":"cmaf","id":"c","name":"c","ingest_url":"https://h/o",
                    "manifests":["hls"],"video_encode":{{"codec":"{codec}","bitrate_kbps":4000}}}}"#
            ))
            .expect("CMAF output should deserialize")
        };
        for bad in ["h264_auto", "hevc_auto", "auto"] {
            let err = validate_output(&out(bad))
                .expect_err(&format!("{bad} must be refused on a CMAF output"));
            assert!(err.to_string().contains("explicit backend"), "{err}");
        }
        // An explicit backend gets past THIS check. Whether it then passes
        // depends on the Cargo features this build carries, which is a
        // different refusal with a different message.
        if let Err(e) = validate_output(&out("x264")) {
            assert!(
                e.to_string().contains("Cargo feature"),
                "x264 must only ever be refused for not being compiled in: {e}"
            );
        }
    }

    /// An encrypted low-latency output would put its media on the wire in the
    /// clear: the chunk builder writes no senc/saiz/saio and applies no CENC
    /// transform, while `state.cenc` is initialised and every surface reports
    /// the output as encrypted. Refused, not warned.
    #[test]
    fn validate_output_cmaf_refuses_encryption_on_the_low_latency_path() {
        use crate::config::models::OutputConfig;
        let cenc = r#","encryption":{"scheme":"cenc","key_id":"0123456789abcdef0123456789abcdef","key":"fedcba9876543210fedcba9876543210"}"#;
        let out = |extra: &str| -> OutputConfig {
            serde_json::from_str(&format!(
                r#"{{"type":"cmaf","id":"c","name":"c","ingest_url":"https://h/o","manifests":["hls"]{extra}}}"#
            ))
            .expect("CMAF output should deserialize")
        };

        // Encrypted whole-segment output: fine, that path really does encrypt.
        assert!(validate_output(&out(cenc)).is_ok());
        // Low latency without encryption: fine.
        assert!(
            validate_output(&out(r#","low_latency":true,"chunk_duration_ms":500"#)).is_ok()
        );
        // Both: refused, and the message has to name why.
        let err = validate_output(&out(&format!(
            r#","low_latency":true,"chunk_duration_ms":500{cenc}"#
        )))
        .expect_err("encryption on the low-latency path must be refused");
        let msg = err.to_string();
        assert!(msg.contains("low-latency"), "{msg}");
        assert!(msg.contains("unencrypted"), "{msg}");
    }

    /// A thumbnail sheet must stay inside the texture size a phone will
    /// decode.
    ///
    /// Sheets are ten frames wide, so the frame width sets the sheet width.
    /// Past roughly 4096 px many mobile GPUs refuse the image outright — and
    /// a refused image is a scrub preview that shows nothing, with no error
    /// the player or the operator can see. Catching it here means an
    /// unusable width is a config error at push time rather than a blank
    /// preview discovered on a tablet.
    #[test]
    fn validate_output_cmaf_thumbnail_bounds() {
        use crate::config::models::OutputConfig;
        // A window wide enough that the sheet-lag rule (tested separately in
        // `validate_output_cmaf_thumbnail_lag_must_fit_the_window`) never
        // fires here — this test is about the per-field and texture bounds.
        let out = |thumbs: &str| -> OutputConfig {
            serde_json::from_str(&format!(
                r#"{{"type":"cmaf","id":"c","name":"c","ingest_url":"https://h/o","manifests":["hls"],"dvr_window_secs":3600.0,"thumbnails":{thumbs}}}"#
            ))
            .expect("CMAF output should deserialize")
        };

        // Defaults: 160 px frames, a 1600 px sheet.
        assert!(validate_output(&out("{}")).is_ok());
        assert!(validate_output(&out(r#"{"width":409,"height":230}"#)).is_ok());

        // 410 px frames make a 4100 px sheet — over the line.
        let err = validate_output(&out(r#"{"width":410,"height":230}"#))
            .expect_err("an unusable sheet width must be refused");
        assert!(
            format!("{err}").contains("4100"),
            "the error should name the sheet width that fails: {err}"
        );

        // Cadence and packing bounds.
        assert!(validate_output(&out(r#"{"interval_secs":0}"#)).is_err());
        assert!(validate_output(&out(r#"{"interval_secs":31}"#)).is_err());
        assert!(validate_output(&out(r#"{"frames_per_sheet":0}"#)).is_err());
        assert!(validate_output(&out(r#"{"frames_per_sheet":201}"#)).is_err());

        // A tall sheet hits the same texture limit as a wide one, and is the
        // easier of the two to reach by accident: it grows with
        // `frames_per_sheet`, which is not named in pixels. 200 frames is 20
        // rows, and at the maximum 360 px that is a 7200 px sheet.
        let err = validate_output(&out(r#"{"frames_per_sheet":200,"height":360}"#))
            .expect_err("an unusable sheet height must be refused");
        assert!(format!("{err}").contains("7200"), "{err}");
    }

    /// The preview must describe segments the playlist still lists.
    ///
    /// A sheet is published only once it is full, so the newest
    /// `interval_secs * frames_per_sheet` of the window has no picture. Let
    /// that reach the window length and no sheet ever describes a segment the
    /// player can still seek to — the config validates, the output runs, and
    /// the scrub bar shows a preview nowhere, which is precisely the symptom
    /// the thumbnail track exists to remove. It is refused rather than
    /// warned because there is no operator-visible failure to warn on.
    #[test]
    fn validate_output_cmaf_thumbnail_lag_must_fit_the_window() {
        use crate::config::models::OutputConfig;
        let out = |extra: &str, thumbs: &str| -> OutputConfig {
            serde_json::from_str(&format!(
                r#"{{"type":"cmaf","id":"c","name":"c","ingest_url":"https://h/o",
                    "manifests":["hls"]{extra},"thumbnails":{thumbs}}}"#
            ))
            .expect("CMAF output should deserialize")
        };

        // Defaults: 5 segments x 2 s is a 10 s window, and the default sheet
        // is 2 s x 20 frames = 40 s of lag.
        let err = validate_output(&out("", "{}"))
            .expect_err("a sheet slower than the window must be refused");
        let msg = err.to_string();
        assert!(msg.contains("40"), "the error must name the lag: {msg}");
        assert!(msg.contains("10"), "the error must name the window: {msg}");

        // A window long enough to hold the lag is fine.
        assert!(validate_output(&out(r#","dvr_window_secs":300.0"#, "{}")).is_ok());
        // So is a sheet packed small enough for a short window.
        assert!(
            validate_output(&out("", r#"{"interval_secs":1,"frames_per_sheet":5}"#)).is_ok()
        );

        // The manager provisions 2 s x 20 frames against a window whose
        // schema floor is 60 s. That combination must stay accepted, or
        // activating a DVR session at the shortest window it allows would be
        // refused by the node it was just pushed to.
        assert!(
            validate_output(&out(
                r#","dvr_window_secs":60.0"#,
                r#"{"interval_secs":2,"frames_per_sheet":20}"#
            ))
            .is_ok(),
            "the manager's own provisioning no longer validates"
        );
    }

    /// `dvr_window_secs` is bounded by the *derived* entry count, not the raw
    /// window: a long window made of long segments is cheap to advertise, and
    /// it is the per-segment refetch of a huge playlist that actually hurts.
    #[test]
    fn validate_output_cmaf_dvr_window_bounds() {
        use crate::config::models::OutputConfig;
        let out = |extra: &str| -> OutputConfig {
            serde_json::from_str(&format!(
                r#"{{"type":"cmaf","id":"c","name":"c","ingest_url":"https://h/o","manifests":["hls"]{extra}}}"#
            ))
            .expect("CMAF output should deserialize")
        };

        // 60 min of 1 s segments: 3600 entries, well under the cap.
        assert!(
            validate_output(&out(
                r#","segment_duration_secs":1.0,"dvr_window_secs":3600.0"#
            ))
            .is_ok()
        );

        // Absent is still fine — max_segments keeps working.
        assert!(validate_output(&out("")).is_ok());

        // Below the floor.
        assert!(validate_output(&out(r#","dvr_window_secs":0.5"#)).is_err());

        // Same 6 h window: rejected at 1 s segments, accepted at 10 s, because
        // only the entry count differs.
        assert!(
            validate_output(&out(
                r#","segment_duration_secs":1.0,"dvr_window_secs":86400.0"#
            ))
            .is_err()
        );
        assert!(
            validate_output(&out(
                r#","segment_duration_secs":10.0,"dvr_window_secs":86400.0"#
            ))
            .is_ok()
        );
    }
    use super::*;
    use crate::config::models::{
        AssembledProgram, AssembledStream, AssemblyKind, EssenceKind, FlowAssembly, HitlessMode,
        PcrSource, SlotSource, TsPidOverridesEntry, TsPidOverridesMap,
    };

    /// `server.nmos_browser_control` entries are compared verbatim against a
    /// browser's `Origin` header, which is always `scheme://host[:port]` and
    /// nothing else. Anything with a path, a trailing slash or a wildcard
    /// could therefore never match — accepting one would be a config field
    /// that looks applied and silently does nothing, and it would leave the
    /// operator believing their controller is authorised when it is not.
    #[test]
    fn browser_origins_must_be_an_exact_scheme_and_authority() {
        let ok = |o: &str| validate_browser_origins(&[o.to_string()], "ctx").is_ok();

        assert!(ok("https://nmos-js.example.tv"));
        assert!(ok("http://10.0.0.5:8080"));
        assert!(validate_browser_origins(&[], "ctx").is_ok());

        assert!(!ok("https://nmos-js.example.tv/"), "trailing slash never matches");
        assert!(!ok("https://nmos-js.example.tv/ui"), "path never matches");
        assert!(!ok("nmos-js.example.tv"), "scheme is mandatory");
        assert!(!ok("ftp://nmos-js.example.tv"), "http/https only");
        assert!(!ok("https://"), "authority is mandatory");
        assert!(!ok("*"), "a wildcard would readmit every page");
        assert!(!ok("https://*.example.tv"), "no wildcard subdomains");
        assert!(!ok(" https://nmos-js.example.tv"), "whitespace never matches");
        assert!(!ok(""));

        let too_many: Vec<String> = (0..17).map(|i| format!("https://h{i}.example")).collect();
        assert!(validate_browser_origins(&too_many, "ctx").is_err());
    }

    #[test]
    fn starlink_uplinks_multi_dish_collision_rules() {
        use crate::config::models::StarlinkUplinkConfig;
        let mk = |iface: &str, addr: &str, src: Option<&str>| StarlinkUplinkConfig {
            interface: iface.into(),
            address: addr.into(),
            source_address: src.map(|s| s.into()),
            gateway: None,
        };
        // Single dish, default address, no source bind → OK (the common case).
        assert!(validate_starlink_uplinks(&[mk("wlo5", "192.168.100.1:9200", None)]).is_ok());
        // Two dishes at the same address, each with a distinct source IP → OK.
        assert!(
            validate_starlink_uplinks(&[
                mk("wlo5", "192.168.100.1:9200", Some("192.168.4.102")),
                mk("eth2", "192.168.100.1:9200", Some("192.168.5.102")),
            ])
            .is_ok()
        );
        // Same address, one leg missing source_address → collision, rejected.
        assert!(
            validate_starlink_uplinks(&[
                mk("wlo5", "192.168.100.1:9200", Some("192.168.4.102")),
                mk("eth2", "192.168.100.1:9200", None),
            ])
            .is_err()
        );
        // Same address with duplicate source_address → rejected.
        assert!(
            validate_starlink_uplinks(&[
                mk("wlo5", "192.168.100.1:9200", Some("192.168.4.102")),
                mk("eth2", "192.168.100.1:9200", Some("192.168.4.102")),
            ])
            .is_err()
        );
        // Distinct addresses don't need source binding.
        assert!(
            validate_starlink_uplinks(&[
                mk("wlo5", "192.168.100.1:9200", None),
                mk("eth2", "10.9.9.1:9200", None),
            ])
            .is_ok()
        );
        // Invalid source IP → rejected.
        assert!(
            validate_starlink_uplinks(&[mk("wlo5", "192.168.100.1:9200", Some("nope"))]).is_err()
        );
    }

    #[test]
    fn apn_validation_accepts_real_apns_rejects_injection() {
        // Real-world APNs.
        for ok in ["connect", "telstra.internet", "truphone.com", "iot_4g", "3g-data"] {
            assert!(validate_apn(ok, "t").is_ok(), "should accept {ok}");
        }
        // Empty / too long.
        assert!(validate_apn("", "t").is_err());
        assert!(validate_apn(&"a".repeat(101), "t").is_err());
        // Injection vectors that must be rejected (reach the keeper's request
        // file + mmcli --simple-connect arg): comma, newline, space, quotes,
        // shell metachars.
        for bad in [
            "connect,allow-roaming=yes", // simple-connect param injection
            "connect\nnonce=evil",        // request-file line injection
            "a b",
            "a\"b",
            "a'b",
            "a;rm -rf /",
            "a$(touch x)",
        ] {
            assert!(validate_apn(bad, "t").is_err(), "should reject {bad:?}");
        }
    }

    /// The customer-scenario adaptive-bond testbed configs (SRT in →
    /// adaptive bonded over 4x LTE + 2x Starlink → SRT out) must parse
    /// and validate — exercises `scheduler: adaptive`, per-path
    /// `max_bitrate_bps`, and the bond `encryption_key` end to end.
    #[test]
    fn testbed_adaptive_contribution_configs_validate() {
        for path in [
            "../testbed/configs/bonded-adaptive-contribution-sender.json",
            "../testbed/configs/bonded-adaptive-contribution-receiver.json",
        ] {
            // The `testbed/` fixtures live outside the edge repo and are not
            // checked out in CI (only bilbycast-edge + its dependency siblings
            // are), so a missing file is "skip", not "fail" — matching
            // `models::tests::pid_bus_testbed_configs_roundtrip_exactly`. When
            // the fixtures ARE present (developer full-workspace checkout) the
            // parse/validate assertions below still run and still catch drift.
            let s = match std::fs::read_to_string(path) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let cfg: AppConfig =
                serde_json::from_str(&s).unwrap_or_else(|e| panic!("parse {path}: {e}"));
            validate_config(&cfg).unwrap_or_else(|e| panic!("validate {path}: {e}"));
        }
    }

    /// Adaptive-scheduler evidence-bound knobs (`probe_cap_mult` +
    /// `rtt_min_window_ms`): in-range accepted, out-of-range rejected,
    /// absent = library default.
    #[test]
    fn bond_congestion_probe_cap_and_rtt_window_bounds() {
        use crate::config::models::BondCongestionConfig;
        fn cfg(probe: Option<f64>, window: Option<u64>) -> Option<BondCongestionConfig> {
            Some(BondCongestionConfig {
                probe_cap_mult: probe,
                rtt_min_window_ms: window,
                ..Default::default()
            })
        }
        assert!(validate_bond_congestion(&None, "ctx").is_ok());
        assert!(validate_bond_congestion(&cfg(None, None), "ctx").is_ok());
        // Range edges (contract: [1.1, 10.0] / [1000, 120000]).
        assert!(validate_bond_congestion(&cfg(Some(1.1), Some(1_000)), "ctx").is_ok());
        assert!(validate_bond_congestion(&cfg(Some(10.0), Some(120_000)), "ctx").is_ok());
        assert!(validate_bond_congestion(&cfg(Some(2.0), Some(10_000)), "ctx").is_ok());
        // Out of range / NaN.
        assert!(validate_bond_congestion(&cfg(Some(1.0), None), "ctx").is_err());
        assert!(validate_bond_congestion(&cfg(Some(10.5), None), "ctx").is_err());
        assert!(validate_bond_congestion(&cfg(Some(f64::NAN), None), "ctx").is_err());
        assert!(validate_bond_congestion(&cfg(None, Some(999)), "ctx").is_err());
        assert!(validate_bond_congestion(&cfg(None, Some(120_001)), "ctx").is_err());
    }

    #[test]
    fn per_leg_fec_bounds_and_mutual_exclusion() {
        use crate::config::models::{BondFecConfig, BondPathConfig, BondPathTransportConfig};
        let path = |fec: Option<BondFecConfig>| BondPathConfig {
            id: 0,
            name: "starlink".into(),
            weight_hint: 1,
            max_bitrate_bps: None,
            fec,
            transport: BondPathTransportConfig::Udp {
                bind: None,
                remote: Some("203.0.113.9:7400".into()),
                interface: None,
                gateway: None,
                source: None,
            },
        };
        // Per-leg geometry is bounded exactly like combined FEC.
        assert!(validate_bond_path_common(&path(Some(BondFecConfig { columns: 8, rows: 4, algorithm: None, parity_max: None })), "ctx").is_ok());
        assert!(validate_bond_path_common(&path(Some(BondFecConfig { columns: 0, rows: 4, algorithm: None, parity_max: None })), "ctx").is_err());
        assert!(validate_bond_path_common(&path(Some(BondFecConfig { columns: 8, rows: 1, algorithm: None, parity_max: None })), "ctx").is_err());
        assert!(validate_bond_path_common(&path(None), "ctx").is_ok());

        // Combined `fec` and any per-leg `path.fec` are mutually exclusive.
        let combined = Some(BondFecConfig { columns: 10, rows: 10, algorithm: None, parity_max: None });
        let leg = vec![path(Some(BondFecConfig { columns: 8, rows: 4, algorithm: None, parity_max: None }))];
        let plain = vec![path(None)];
        assert!(validate_bond_fec_exclusive(&None, &plain, "ctx").is_ok());
        assert!(validate_bond_fec_exclusive(&combined, &plain, "ctx").is_ok(), "combined alone ok");
        assert!(validate_bond_fec_exclusive(&None, &leg, "ctx").is_ok(), "per-leg alone ok");
        assert!(validate_bond_fec_exclusive(&combined, &leg, "ctx").is_err(), "both → reject");
    }

    #[test]
    fn per_leg_reed_solomon_validation() {
        use crate::config::models::{BondFecAlgorithm, BondFecConfig};
        let rs = |k: u16, m: u16| {
            Some(BondFecConfig {
                columns: k,
                rows: m,
                algorithm: Some(BondFecAlgorithm::ReedSolomon),
                parity_max: None,
            })
        };
        // RS is valid per-leg, with data+parity ≤ 256 and parity ≥ 1.
        assert!(validate_bond_fec_inner(&rs(8, 4), "ctx", true).is_ok());
        assert!(validate_bond_fec_inner(&rs(64, 64), "ctx", true).is_ok());
        assert!(validate_bond_fec_inner(&rs(8, 1), "ctx", true).is_ok(), "m=1 ok for RS");
        assert!(validate_bond_fec_inner(&rs(0, 4), "ctx", true).is_err(), "k=0 rejected");
        // RS rejected for the combined (bond-wide) FEC.
        assert!(validate_bond_fec_inner(&rs(8, 4), "ctx", false).is_err(), "RS combined rejected");
        // Combined XOR still validates either way.
        let xor = Some(BondFecConfig { columns: 10, rows: 10, algorithm: None, parity_max: None });
        assert!(validate_bond_fec_inner(&xor, "ctx", false).is_ok());
        // parity_max is a per-leg RS-only knob: silently ignored on the combined
        // bond-wide XOR before, now rejected so it can't read as a no-op.
        let xor_pm =
            Some(BondFecConfig { columns: 10, rows: 10, algorithm: None, parity_max: Some(20) });
        assert!(
            validate_bond_fec_inner(&xor_pm, "ctx", false).is_err(),
            "parity_max on combined XOR rejected"
        );
        // ...but parity_max is fine on a per-leg leg (allow_rs = true) where XOR
        // ignores it without harm (RS uses it).
        assert!(validate_bond_fec_inner(&xor_pm, "ctx", true).is_ok());
    }

    #[test]
    fn bonded_quic_role_is_optional_and_side_authoritative() {
        use crate::config::models::OutputConfig;
        // A bonded OUTPUT (sender) QUIC leg with NO `role` field — it must
        // deserialize (serde default) and validate; the side makes it a client.
        let no_role = r#"{
            "type": "bonded", "id": "bo1", "name": "bond",
            "bond_flow_id": 1,
            "paths": [{ "id": 0, "name": "q", "transport": {
                "type": "quic", "addr": "203.0.113.9:9000",
                "server_name": "peer", "tls": { "mode": "self_signed" }
            }}]
        }"#;
        let out: OutputConfig = serde_json::from_str(no_role).expect("deserialize without role");
        assert!(validate_output(&out).is_ok(), "QUIC leg with omitted role validates");

        // A bonded output leg that still carries the *wrong* role ("server")
        // no longer errors — the side is authoritative and overrides it.
        let wrong_role = r#"{
            "type": "bonded", "id": "bo2", "name": "bond",
            "bond_flow_id": 1,
            "paths": [{ "id": 0, "name": "q", "transport": {
                "type": "quic", "role": "server", "addr": "203.0.113.9:9000",
                "server_name": "peer", "tls": { "mode": "self_signed" }
            }}]
        }"#;
        let out: OutputConfig = serde_json::from_str(wrong_role).expect("deserialize wrong role");
        assert!(validate_output(&out).is_ok(), "stale wrong role no longer rejected");
    }

    #[test]
    fn bond_redundancy_replicas_bounds() {
        use crate::config::models::{BondRedundancyConfig, BondRedundancyMode};
        let r = |replicas: Option<u8>| {
            Some(BondRedundancyConfig {
                mode: BondRedundancyMode::All,
                min_priority: None,
                replicas,
            })
        };
        assert!(validate_bond_redundancy(&None, "ctx").is_ok());
        assert!(validate_bond_redundancy(&r(None), "ctx").is_ok());
        assert!(validate_bond_redundancy(&r(Some(2)), "ctx").is_ok());
        assert!(validate_bond_redundancy(&r(Some(8)), "ctx").is_ok());
        assert!(validate_bond_redundancy(&r(Some(1)), "ctx").is_err(), "replicas < 2 rejected");
        assert!(validate_bond_redundancy(&r(Some(9)), "ctx").is_err(), "replicas > 8 rejected");
    }

    /// Helper: build a single-program map for tests.
    fn one_prog(entry: TsPidOverridesEntry) -> TsPidOverridesMap {
        let mut m = TsPidOverridesMap::new();
        m.insert(1, entry);
        m
    }

    #[test]
    fn pid_overrides_accepts_unset_and_in_range_values() {
        // None — empty map — must validate.
        assert!(validate_pid_overrides(None, "test", false).is_ok());
        assert!(validate_pid_overrides(Some(&TsPidOverridesMap::new()), "test", false).is_ok());

        let m = one_prog(TsPidOverridesEntry {
            pmt_pid: Some(0x1234),
            video_pid: Some(0x0250),
            audio_pid: Some(0x0260),
            pcr_pid: Some(0x0250),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "test", false).is_ok());
    }

    /// `pcr_pid` must name a PID the muxer actually writes PCR onto.
    ///
    /// Found by broadcast gate 10: an audio-only ST 2110-30 → AAC flow with
    /// `pcr_pid` pointing at an unused PID produced a capture whose PMT
    /// declared PCR PID 0x0200 and which carried **zero** PCR packets — no
    /// receiver can clock that. The muxer only ever writes PCR into a video or
    /// audio PES adaptation field; it never synthesises PCR-only packets.
    #[test]
    fn pid_overrides_rejects_pcr_pid_that_rides_no_elementary_stream() {
        // Names neither the video nor the audio PID → rejected.
        let m = one_prog(TsPidOverridesEntry {
            video_pid: Some(0x0100),
            audio_pid: Some(0x0101),
            pcr_pid: Some(0x0200),
            ..Default::default()
        });
        let err = validate_pid_overrides(Some(&m), "ctx", false).unwrap_err().to_string();
        assert!(err.contains("pcr_pid"), "{err}");
        assert!(err.contains("PCR_error"), "error must name the consequence: {err}");

        // Aliasing video or audio is the legitimate pattern — still accepted.
        for pcr in [0x0100u16, 0x0101u16] {
            let m = one_prog(TsPidOverridesEntry {
                video_pid: Some(0x0100),
                audio_pid: Some(0x0101),
                pcr_pid: Some(pcr),
                ..Default::default()
            });
            assert!(validate_pid_overrides(Some(&m), "ctx", false).is_ok());
        }

        // Unspecified ES slots fall back to the muxer defaults, so a pcr_pid
        // naming a default PID is fine even with no explicit video/audio.
        let m = one_prog(TsPidOverridesEntry {
            pcr_pid: Some(crate::engine::rtmp::ts_mux::DEFAULT_AUDIO_PID),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_ok());

        // A multi-audio target is a real ES and may carry PCR.
        let mut audio_pids = std::collections::BTreeMap::new();
        audio_pids.insert(0x0101u16, 0x0300u16);
        let m = one_prog(TsPidOverridesEntry {
            audio_pids: Some(audio_pids),
            pcr_pid: Some(0x0300),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_ok());
    }

    #[test]
    fn pid_overrides_rejects_reserved_pids() {
        // 0x0000 (PAT) — reserved.
        let m = one_prog(TsPidOverridesEntry { pmt_pid: Some(0x0000), ..Default::default() });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());

        // 0x0001 in the reserved system block.
        let m = one_prog(TsPidOverridesEntry { video_pid: Some(0x0001), ..Default::default() });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());

        // 0x000F — last reserved system PID.
        let m = one_prog(TsPidOverridesEntry { audio_pid: Some(0x000F), ..Default::default() });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());

        // 0x1FFF — NULL padding.
        let m = one_prog(TsPidOverridesEntry { pmt_pid: Some(0x1FFF), ..Default::default() });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());
    }

    #[test]
    fn egress_buffer_requires_servo_pacing() {
        // The de-jitter cushion only exists in servo mode — accepting
        // `egress_buffer_ms` under forward/pcr would be a silent no-op
        // (the trap this rule exists to prevent).
        fn rtp(pacing: Option<EgressPacingMode>, buf: Option<u32>) -> OutputConfig {
            OutputConfig::Rtp(RtpOutputConfig {
                active: true,
                group: None,
                id: "out-eb".to_string(),
                name: "Out EB".to_string(),
                dest_addr: "127.0.0.1:6000".to_string(),
                bind_addr: None,
                interface_addr: None,
                fec_encode: None,
                dscp: 46,
                redundancy: None,
                program_number: None,
                pid_map: None,
                delay: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
                egress_pacing: pacing,
                egress_buffer_ms: buf,
                epoch_lock: None,
            })
        }
        // No knobs / pacing alone (any mode, no buffer) → ok.
        assert!(validate_output_egress_buffer(&rtp(None, None)).is_ok());
        for mode in [EgressPacingMode::Forward, EgressPacingMode::Pcr, EgressPacingMode::Servo] {
            assert!(validate_output_egress_buffer(&rtp(Some(mode), None)).is_ok());
        }
        // Buffer without servo → rejected.
        assert!(validate_output_egress_buffer(&rtp(None, Some(60))).is_err());
        assert!(
            validate_output_egress_buffer(&rtp(Some(EgressPacingMode::Forward), Some(60))).is_err()
        );
        assert!(
            validate_output_egress_buffer(&rtp(Some(EgressPacingMode::Pcr), Some(60))).is_err()
        );
        // Buffer with servo → ok; bounds still enforced.
        assert!(
            validate_output_egress_buffer(&rtp(Some(EgressPacingMode::Servo), Some(60))).is_ok()
        );
        assert!(
            validate_output_egress_buffer(&rtp(Some(EgressPacingMode::Servo), Some(5))).is_err()
        );
        assert!(
            validate_output_egress_buffer(&rtp(Some(EgressPacingMode::Servo), Some(3000)))
                .is_err()
        );
    }

    #[test]
    fn epoch_lock_requires_explicit_pcr_pacing_and_sane_bounds() {
        // Epoch lock only actuates under PCR pacing. Accepting it in any
        // other mode would be a silent no-op that is indistinguishable
        // from success until someone measures two nodes against each
        // other — the whole reason this rule exists.
        fn rtp(pacing: Option<EgressPacingMode>, offset_ms: Option<u32>) -> OutputConfig {
            OutputConfig::Rtp(RtpOutputConfig {
                active: true,
                group: None,
                id: "out-el".to_string(),
                name: "Out EL".to_string(),
                dest_addr: "127.0.0.1:6000".to_string(),
                bind_addr: None,
                interface_addr: None,
                fec_encode: None,
                dscp: 46,
                redundancy: None,
                program_number: None,
                pid_map: None,
                delay: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
                egress_pacing: pacing,
                egress_buffer_ms: None,
                epoch_lock: offset_ms.map(|ms| EpochLockConfig {
                    egress_offset_ms: ms,
                    group_label: None,
                    source_anchor: None,
                    pcr_pid: Some(0x0100),
                }),
            })
        }

        // No epoch_lock block → every pacing mode is fine.
        for mode in [None, Some(EgressPacingMode::Forward), Some(EgressPacingMode::Pcr)] {
            assert!(validate_output_epoch_lock(&rtp(mode, None)).is_ok());
        }

        // With epoch_lock, anything but an explicit `pcr` is rejected —
        // including unset, which resolves to `pcr` only for bonded-input
        // flows and would otherwise make alignment depend on flow shape.
        assert!(validate_output_epoch_lock(&rtp(None, Some(200))).is_err());
        assert!(
            validate_output_epoch_lock(&rtp(Some(EgressPacingMode::Forward), Some(200))).is_err()
        );
        assert!(
            validate_output_epoch_lock(&rtp(Some(EgressPacingMode::Servo), Some(200))).is_err()
        );
        assert!(validate_output_epoch_lock(&rtp(Some(EgressPacingMode::Pcr), Some(200))).is_ok());

        // Offset bounds.
        let pcr = Some(EgressPacingMode::Pcr);
        assert!(validate_output_epoch_lock(&rtp(pcr, Some(MIN_EPOCH_LOCK_OFFSET_MS))).is_ok());
        assert!(validate_output_epoch_lock(&rtp(pcr, Some(MAX_EPOCH_LOCK_OFFSET_MS))).is_ok());
        assert!(
            validate_output_epoch_lock(&rtp(pcr, Some(MIN_EPOCH_LOCK_OFFSET_MS - 1))).is_err()
        );
        assert!(
            validate_output_epoch_lock(&rtp(pcr, Some(MAX_EPOCH_LOCK_OFFSET_MS + 1))).is_err()
        );
    }

    // ── Epoch-locked egress: shared fixtures ────────────────────────────

    fn el_srt_input(id: &str, passthrough: Option<bool>) -> InputDefinition {
        InputDefinition {
            id: id.to_string(),
            name: id.to_string(),
            active: true,
            group: None,
            config: InputConfig::Srt(SrtInputConfig {
                mode: SrtMode::Caller,
                local_addr: Some("0.0.0.0:9000".to_string()),
                external_address: None, remote_addr: None,
                latency_ms: 120, peer_idle_timeout_secs: 30,
                recv_latency_ms: None, peer_latency_ms: None,
                passphrase: None, aes_key_len: None, crypto_mode: None,
                max_rexmit_bw: None, stream_id: None, packet_filter: None,
                max_bw: None, input_bw: None, overhead_bw: None,
                enforced_encryption: None, connect_timeout_secs: None,
                flight_flag_size: None, send_buffer_size: None, recv_buffer_size: None,
                ip_tos: None, retransmit_algo: None, send_drop_delay: None,
                loss_max_ttl: None, km_refresh_rate: None, km_pre_announce: None,
                payload_size: None, mss: None, tlpkt_drop: None, ip_ttl: None,
                redundancy: None, bonding: None, transport_mode: None,
                audio_encode: None, transcode: None, video_encode: None,
                program_number: None, pid_map: None, pid_overrides: None,
                interface_binding: None, ingress_delay_ms: None,
                passthrough_clock: passthrough,
            }),
        }
    }

    fn el_udp_out(mutate: impl FnOnce(&mut UdpOutputConfig)) -> OutputConfig {
        let mut c = UdpOutputConfig {
            id: "out-el".to_string(), name: "Out EL".to_string(),
            active: true, group: None,
            dest_addr: "127.0.0.1:6000".to_string(),
            bind_addr: None, interface_addr: None, dscp: 46,
            program_number: Some(1), pid_map: None, transport_mode: None,
            delay: None, audio_encode: None, transcode: None,
            video_encode: None, cbr_pad_to_kbps: None, pid_overrides: None,
            interface_binding: None,
            egress_pacing: Some(EgressPacingMode::Pcr),
            egress_buffer_ms: None,
            epoch_lock: Some(EpochLockConfig {
                egress_offset_ms: 250, group_label: None,
                source_anchor: None, pcr_pid: None,
            }),
        };
        mutate(&mut c);
        OutputConfig::Udp(c)
    }

    fn el_flow(input_ids: &[&str]) -> FlowConfig {
        FlowConfig {
            id: "f-el".to_string(), name: "Flow EL".to_string(),
            enabled: true, media_analysis: false, thumbnail: false,
            thumbnail_program_number: None, thumbnail_interval_secs: None,
            bandwidth_limit: None, flow_group_id: None, clock_domain: None,
            input_ids: input_ids.iter().map(|s| s.to_string()).collect(),
            output_ids: vec!["out-el".to_string()],
            assembly: None, content_analysis: None, recording: None,
            master_clock: None, bandwidth_profile: None,
        }
    }

    /// The precondition that actually matters, and the one PR #83 had
    /// backwards: the PCR reaching the emitter must be **content-invariant**.
    ///
    /// `master_clock.kind` is deliberately NOT part of this predicate. The
    /// original rule demanded `ptp`, which forces muxer mode on — and muxer
    /// mode is precisely what destroys content-invariance, because
    /// `ts_pts_rewriter` seeds its anchor from this node's own wall clock at
    /// its own first PCR and free-runs on source deltas thereafter.
    #[test]
    fn epoch_lock_requires_a_content_invariant_pcr_path() {
        let o = el_udp_out(|_| {});
        let outs = vec![&o];
        let f = el_flow(&["in-1"]);

        // passthrough_clock: true -> source PCR reaches the wire unchanged.
        let good = el_srt_input("in-1", Some(true));
        assert!(validate_flow_epoch_lock(&f, &[&good], &outs).is_ok());

        // Default muxer mode -> node-variant PCR. This is exactly the case
        // the old rule actively *required*.
        for p in [None, Some(false)] {
            let bad = el_srt_input("in-1", p);
            let err = validate_flow_epoch_lock(&f, &[&bad], &outs)
                .expect_err("muxer mode must be rejected");
            assert!(
                err.to_string().contains("passthrough_clock"),
                "error must name the knob the operator has to change: {err}"
            );
        }

        // A Take re-anchors the source timeline, and two members cannot be
        // relied on to Take the same content at the same moment.
        let a = el_srt_input("in-1", Some(true));
        let b = el_srt_input("in-2", Some(true));
        assert!(validate_flow_epoch_lock(&el_flow(&["in-1", "in-2"]), &[&a, &b], &outs).is_err());

        // The assembler re-stamps PCR from its own per-node anchor.
        let mut assembled = f.clone();
        assembled.assembly = Some(FlowAssembly {
            kind: AssemblyKind::Spts,
            pcr_source: None,
            programs: Vec::new(),
        });
        assert!(validate_flow_epoch_lock(&assembled, &[&good], &outs).is_err());

        // No epoch_lock on any output -> the predicate is inert, whatever
        // the inputs look like.
        let plain = el_udp_out(|c| {
            c.id = "out-plain".to_string();
            c.epoch_lock = None;
        });
        let muxer = el_srt_input("in-1", None);
        assert!(validate_flow_epoch_lock(&f, &[&muxer], &[&plain]).is_ok());
    }

    /// Two independent encoders do not produce the same bitstream, so
    /// aligned release timing cannot make transcoded outputs
    /// interchangeable. Rejected rather than left silently useless.
    #[test]
    fn epoch_lock_rejects_transcoding_and_cbr_padding() {
        let good = el_srt_input("in-1", Some(true));
        let f = el_flow(&["in-1"]);

        let clean = el_udp_out(|_| {});
        assert!(validate_flow_epoch_lock(&f, &[&good], &[&clean]).is_ok());

        // Null padding is budgeted against each node's own clock, so the
        // inter-PCR byte streams diverge even when every PCR lands together.
        let padded = el_udp_out(|c| c.cbr_pad_to_kbps = Some(8_000));
        let err = validate_flow_epoch_lock(&f, &[&good], &[&padded])
            .expect_err("cbr padding must be rejected");
        assert!(err.to_string().contains("cbr_pad_to_kbps"), "{err}");
    }

    /// The offset bounds are *derived* from the wire-emit residence cap and
    /// the PCR pre-roll, not picked — so this really asserts that the
    /// constants cannot drift apart unnoticed.
    #[test]
    fn epoch_lock_offset_bounds_stay_inside_the_residence_cap() {
        const {
            assert!(
                MAX_EPOCH_LOCK_OFFSET_MS < 1_000,
                "max offset must stay below the 1000 ms residence cap that \
                 `DejitterConfig::lossless` pins under pcr pacing"
            )
        };
        const {
            assert!(
                MIN_EPOCH_LOCK_OFFSET_MS > 80,
                "min offset must clear the 80 ms PCR pre-roll"
            )
        };
        const { assert!(MIN_EPOCH_LOCK_OFFSET_MS < MAX_EPOCH_LOCK_OFFSET_MS) };
    }

    #[test]
    fn pid_overrides_rejects_pmt_video_audio_collisions() {
        let m = one_prog(TsPidOverridesEntry {
            pmt_pid: Some(0x0100),
            video_pid: Some(0x0100),
            audio_pid: None,
            pcr_pid: None,
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());

        let m = one_prog(TsPidOverridesEntry {
            pmt_pid: None,
            video_pid: Some(0x0100),
            audio_pid: Some(0x0100),
            pcr_pid: None,
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());

        // PCR aliasing video / audio is allowed (the standard pattern).
        let m = one_prog(TsPidOverridesEntry {
            pmt_pid: Some(0x1000),
            video_pid: Some(0x0100),
            audio_pid: Some(0x0101),
            pcr_pid: Some(0x0100),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_ok());

        // PCR == PMT is invalid (PCR must ride an ES).
        let m = one_prog(TsPidOverridesEntry {
            pmt_pid: Some(0x1000),
            video_pid: Some(0x0100),
            audio_pid: None,
            pcr_pid: Some(0x1000),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());
    }

    /// Synthetic-TS-only inputs (RTMP/RTSP/WebRTC/test-pattern/...) must
    /// reject any program key other than 1, since their TsMuxer output
    /// only ever advertises program 1.
    #[test]
    fn pid_overrides_synthetic_ts_only_rejects_non_program_1() {
        let mut m = TsPidOverridesMap::new();
        m.insert(2, TsPidOverridesEntry { audio_pid: Some(0x101), ..Default::default() });
        assert!(validate_pid_overrides(Some(&m), "ctx", true).is_err());

        // The same map is fine on a non-synthetic-TS input.
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_ok());

        // Program 1 alone is always allowed.
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { audio_pid: Some(0x101), ..Default::default() });
        assert!(validate_pid_overrides(Some(&m), "ctx", true).is_ok());
    }

    /// Per-program walk: each program's entry is validated independently.
    /// One bad entry fails the whole map.
    #[test]
    fn pid_overrides_per_program_walk() {
        let mut m = TsPidOverridesMap::new();
        m.insert(1, TsPidOverridesEntry { audio_pid: Some(0x101), ..Default::default() });
        m.insert(2, TsPidOverridesEntry { audio_pid: Some(0x0001), ..Default::default() });
        // program 2's audio PID is in the reserved range — should fail
        // even though program 1 is fine.
        let err = validate_pid_overrides(Some(&m), "ctx", false).unwrap_err();
        assert!(err.to_string().contains("program=2"));
    }

    /// Program key 0 is the NIT — never a real program, so reject it
    /// regardless of the synthetic-TS flag.
    #[test]
    fn pid_overrides_rejects_program_zero() {
        let mut m = TsPidOverridesMap::new();
        m.insert(0, TsPidOverridesEntry { audio_pid: Some(0x101), ..Default::default() });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());
        assert!(validate_pid_overrides(Some(&m), "ctx", true).is_err());
    }

    /// Pins the serde-tagged-enum round-trip bug fixed by
    /// `crate::config::pid_overrides_serde`. Before the fix, deserialising
    /// an `OutputConfig` (internally-tagged enum) carrying `pid_overrides`
    /// failed with `invalid type: string "3928", expected u16` because
    /// serde_json's tagged-enum `Content` intermediate keeps map keys as
    /// strings. Top-level `TsPidOverridesMap` round-trips were fine, so
    /// the bug only surfaced when the operator saved an input/output edit
    /// from the manager UI.
    #[test]
    fn pid_overrides_round_trips_inside_tagged_enum() {
        use crate::config::models::{InputConfig, OutputConfig};

        let json_out = serde_json::json!({
            "type": "udp",
            "id": "test-out",
            "name": "test-out",
            "dest_addr": "239.0.0.1:5000",
            "pid_overrides": {
                "3928": { "pmt_pid": 1000, "video_pid": 100, "audio_pid": 101 }
            }
        });
        let out: OutputConfig = serde_json::from_value(json_out.clone())
            .expect("OutputConfig::Udp with pid_overrides must deserialise");
        if let OutputConfig::Udp(cfg) = &out {
            let map = cfg.pid_overrides.as_ref().expect("pid_overrides set");
            let entry = map.get(&3928).expect("program 3928 key");
            assert_eq!(entry.pmt_pid, Some(1000));
            assert_eq!(entry.video_pid, Some(100));
            assert_eq!(entry.audio_pid, Some(101));
        } else {
            panic!("expected Udp variant");
        }
        // Serialise back and re-deserialise to pin the symmetric path.
        let round: OutputConfig =
            serde_json::from_value(serde_json::to_value(&out).unwrap()).unwrap();
        if let OutputConfig::Udp(cfg) = round {
            assert!(cfg.pid_overrides.unwrap().contains_key(&3928));
        } else {
            panic!("round-trip variant lost");
        }

        // Same shape on the InputConfig side — the media_player variant
        // carries pid_overrides and was the second user-reported path.
        let json_in = serde_json::json!({
            "type": "media_player",
            "id": "test-in",
            "name": "test-in",
            "sources": [],
            "pid_overrides": {
                "1591": { "pmt_pid": 1000, "video_pid": 100, "audio_pid": 101 }
            }
        });
        let inp: InputConfig = serde_json::from_value(json_in)
            .expect("InputConfig::MediaPlayer with pid_overrides must deserialise");
        if let InputConfig::MediaPlayer(cfg) = inp {
            assert!(cfg.pid_overrides.unwrap().contains_key(&1591));
        } else {
            panic!("expected MediaPlayer variant");
        }
    }

    /// Same regression but for the nested `audio_pids` map inside
    /// `TsPidOverridesEntry`. The outer `pid_overrides` map already takes
    /// the tagged-enum hit and its values flow through the `Content`
    /// intermediate — without `crate::config::audio_pids_serde`, the
    /// inner `BTreeMap<u16, u16>` would fail the same way the outer one
    /// did before its helper landed.
    #[test]
    fn audio_pids_round_trips_inside_tagged_enum() {
        use crate::config::models::OutputConfig;

        let json_out = serde_json::json!({
            "type": "udp",
            "id": "test-out",
            "name": "test-out",
            "dest_addr": "239.0.0.1:5000",
            "pid_overrides": {
                "1": {
                    "audio_pid": 0x101,
                    "audio_pids": {
                        "260": 0x201,
                        "261": 0x202
                    }
                }
            }
        });
        let out: OutputConfig = serde_json::from_value(json_out.clone())
            .expect("OutputConfig::Udp with audio_pids must deserialise");
        if let OutputConfig::Udp(cfg) = &out {
            let map = cfg.pid_overrides.as_ref().expect("pid_overrides set");
            let entry = map.get(&1).expect("program 1");
            assert_eq!(entry.audio_pid, Some(0x101));
            let audio = entry.audio_pids.as_ref().expect("audio_pids set");
            assert_eq!(audio.get(&260), Some(&0x201));
            assert_eq!(audio.get(&261), Some(&0x202));
        } else {
            panic!("expected Udp variant");
        }
        // Symmetric: serialise back and re-deserialise.
        let round: OutputConfig =
            serde_json::from_value(serde_json::to_value(&out).unwrap()).unwrap();
        if let OutputConfig::Udp(cfg) = round {
            let entry = cfg.pid_overrides.unwrap().remove(&1).unwrap();
            assert_eq!(entry.audio_pids.unwrap().len(), 2);
        } else {
            panic!("round-trip variant lost");
        }
    }

    /// Range check for `audio_pids` entries — both keys (source) and
    /// values (target) must fall in 0x0010..=0x1FFE.
    #[test]
    fn audio_pids_rejects_reserved_pids() {
        use std::collections::BTreeMap;
        let mut audio = BTreeMap::new();
        audio.insert(0x0001u16, 0x0202u16); // source in system-reserved
        let m = one_prog(TsPidOverridesEntry {
            audio_pids: Some(audio),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());

        let mut audio = BTreeMap::new();
        audio.insert(0x0260u16, 0x1FFFu16); // target on NULL PID
        let m = one_prog(TsPidOverridesEntry {
            audio_pids: Some(audio),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());
    }

    /// Duplicate target PIDs and target/pmt or target/video collisions
    /// inside a single program's entry are rejected.
    #[test]
    fn audio_pids_rejects_target_collisions() {
        use std::collections::BTreeMap;
        // Two sources mapping to the same target — disallowed.
        let mut audio = BTreeMap::new();
        audio.insert(0x0260u16, 0x0301u16);
        audio.insert(0x0261u16, 0x0301u16);
        let m = one_prog(TsPidOverridesEntry {
            audio_pids: Some(audio),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());

        // Target collides with video_pid.
        let mut audio = BTreeMap::new();
        audio.insert(0x0260u16, 0x0100u16);
        let m = one_prog(TsPidOverridesEntry {
            video_pid: Some(0x0100),
            audio_pids: Some(audio),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_err());

        // Distinct targets — accepted.
        let mut audio = BTreeMap::new();
        audio.insert(0x0260u16, 0x0301u16);
        audio.insert(0x0261u16, 0x0302u16);
        let m = one_prog(TsPidOverridesEntry {
            video_pid: Some(0x0100),
            audio_pids: Some(audio),
            ..Default::default()
        });
        assert!(validate_pid_overrides(Some(&m), "ctx", false).is_ok());
    }

    fn spts_assembly(input_id: &str) -> FlowAssembly {
        FlowAssembly {
            kind: AssemblyKind::Spts,
            pcr_source: Some(PcrSource {
                input_id: input_id.to_string(),
                pid: 0x100,
            }),
            programs: vec![AssembledProgram {
                program_number: 1,
                service_name: None,
                pmt_pid: 0x1000,
                pcr_source: None,
                streams: vec![AssembledStream {
                    source: SlotSource::Pid {
                        input_id: input_id.to_string(),
                        source_pid: 0x100,
                    },
                    out_pid: 0x100,
                    stream_type: 0x1B,
                    label: None,
                }],
            }],
        }
    }

    /// `spts_assembly`, widened to `programs` programs of `streams` streams.
    fn wide_assembly(programs: u16, streams: u16) -> FlowAssembly {
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Mpts;
        let template = a.programs[0].clone();
        a.programs = (0..programs)
            .map(|p| {
                let mut program = template.clone();
                program.program_number = p + 1;
                program.pmt_pid = 0x1000 + p;
                program.streams = (0..streams)
                    .map(|i| {
                        let mut stream = template.streams[0].clone();
                        stream.source = SlotSource::Pid { input_id: "in-a".into(), source_pid: 0x100 + i };
                        stream.out_pid = 0x100 + 0x40 * p + i;
                        stream
                    })
                    .collect();
                program
            })
            .collect();
        a
    }

    /// 42 programs and 33 streams a program fit the one packet the assembler
    /// sends a PAT and each PMT in; 43 and 34 are refused, naming
    /// `pid_bus_psi_too_large` and the count. The schema rules, which config
    /// load runs, take both: a `config.json` holding one boots the node, and
    /// only that flow is refused, at its start.
    #[test]
    fn an_assembly_past_one_psi_packet_is_refused_by_the_routes_not_at_load() {
        for (programs, streams) in [(42, 1), (1, 33), (2, 33)] {
            let a = wide_assembly(programs, streams);
            validate_written_assembly(Some(&a), None, "Flow 'f'").expect("fits");
        }
        validate_written_assembly(None, None, "Flow 'f'").expect("no assembly");
        for (programs, streams, what) in
            [(43, 1, "the assembly has 43 programs"), (2, 34, "program 1 has 34 streams")]
        {
            let a = wide_assembly(programs, streams);
            let err = validate_written_assembly(Some(&a), None, "Flow 'f'").expect_err("refused").to_string();
            assert!(err.starts_with("Flow 'f': "), "{err}");
            assert!(err.contains(what) && err.contains("(pid_bus_psi_too_large)"), "{err}");
            validate_flow_assembly(&a, &["in-a".into()], "test").expect("load takes it");
            validate_assembly_for_hotswap(&a, "test").expect("its schema");
        }
    }

    /// A whole config, or an edit of one flow, is refused an assembly past
    /// the limit that it adds or changes, and takes one it holds unchanged,
    /// as the load does.
    #[test]
    fn a_whole_config_is_refused_only_what_it_brings_past_the_limit() {
        let flow = |id: &str, assembly: FlowAssembly| -> FlowConfig {
            let mut flow: FlowConfig = serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "input_ids": ["in-a"], "output_ids": []
            }))
            .expect("flow fixture");
            flow.assembly = Some(assembly);
            flow
        };
        let old = AppConfig { flows: vec![flow("held", wide_assembly(1, 34))], ..Default::default() };
        let mut new = old.clone();
        validate_changed_assemblies(&old, &new).expect("held unchanged");
        new.flows.push(flow("ok", wide_assembly(1, 33)));
        validate_changed_assemblies(&old, &new).expect("a new one that fits");
        new.flows.push(flow("wide", wide_assembly(43, 1)));
        let err = validate_changed_assemblies(&old, &new).expect_err("a new one past it");
        assert!(err.to_string().starts_with("Flow 'wide': the assembly has 43 programs"), "{err}");
        new.flows.pop();
        new.flows[0].assembly = Some(wide_assembly(1, 35));
        let err = validate_changed_assemblies(&old, &new).expect_err("a changed one past it");
        assert!(err.to_string().contains("program 1 has 35 streams"), "{err}");
        new.flows[0].assembly = Some(wide_assembly(1, 33));
        validate_changed_assemblies(&old, &new).expect("brought within it");

        // One flow's edit, against the flow of its id the node holds.
        let held = &old.flows[0];
        let mut edited = held.clone();
        edited.name = "renamed".into();
        edited.enabled = false;
        validate_changed_assembly(Some(held), &edited).expect("its assembly left alone");
        validate_changed_assembly(None, &edited).expect_err("a flow the node does not hold");
        edited.assembly = Some(wide_assembly(1, 35));
        let err = validate_changed_assembly(Some(held), &edited).expect_err("its assembly changed");
        assert!(err.to_string().starts_with("Flow 'held': program 1 has 35 streams"), "{err}");
        edited.assembly = None;
        validate_changed_assembly(Some(held), &edited).expect("its assembly taken off");
    }

    /// One program on PMT PID 0x1000 whose slots read `sources` (JSON), out
    /// PIDs 0x200 up, the assembly's PCR source on PID 0x100 of `pcr_input`.
    fn assembly_of(pcr_input: &str, sources: &[serde_json::Value]) -> FlowAssembly {
        let streams: Vec<_> = sources
            .iter()
            .enumerate()
            .map(|(i, source)| serde_json::json!({ "source": source, "out_pid": 0x200 + i, "stream_type": 0x1B }))
            .collect();
        serde_json::from_value(serde_json::json!({
            "kind": "spts",
            "pcr_source": { "input_id": pcr_input, "pid": 0x100 },
            "programs": [{ "program_number": 1, "pmt_pid": 0x1000, "streams": streams }]
        }))
        .expect("assembly fixture")
    }

    fn pid_slot(input: &str, pid: u16) -> serde_json::Value {
        serde_json::json!({ "type": "pid", "input_id": input, "source_pid": pid })
    }

    fn essence_slot(input: &str) -> serde_json::Value {
        serde_json::json!({ "type": "essence", "input_id": input, "kind": "video" })
    }

    fn hitless_slot(primary: serde_json::Value, backup: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "type": "hitless", "primary": primary, "backup": backup })
    }

    /// A Switch slot over `legs`, starting on the first one's input.
    fn switch_slot(legs: &[serde_json::Value]) -> serde_json::Value {
        serde_json::json!({ "type": "switch", "initial_input_id": legs[0]["input_id"], "legs": legs })
    }

    /// A Hitless slot with an essence leg, a Switch slot with two legs on one
    /// input and a PCR source only a Hitless slot's leg reads are refused by
    /// the routes, with the engine's own code — word for word what
    /// bilbycast-manager's `device_edge::validation` answers, whose tests pin
    /// the same strings — and taken at load, as every release took them. The
    /// engine refuses the first and third at the flow's start with a
    /// Critical; the second it starts, and up to v0.119.0 played both legs of
    /// on the slot's PID at once.
    #[test]
    fn the_routes_refuse_what_the_engine_cannot_play_with_its_code_not_at_load() {
        let inputs: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let cases = [
            (
                assembly_of("a", &[hitless_slot(pid_slot("a", 0x100), essence_slot("b"))]),
                "pid_bus_hitless_leg_not_pid",
                "program 1 slot 0x0200: the Hitless slot's backup leg is an essence leg, and a \
                 Hitless leg must name its PID (pid_bus_hitless_leg_not_pid)",
            ),
            (
                assembly_of("a", &[hitless_slot(essence_slot("a"), pid_slot("b", 0x100))]),
                "pid_bus_hitless_leg_not_pid",
                "program 1 slot 0x0200: the Hitless slot's primary leg is an essence leg, and a \
                 Hitless leg must name its PID (pid_bus_hitless_leg_not_pid)",
            ),
            (
                assembly_of(
                    "a",
                    &[switch_slot(&[pid_slot("a", 0x100), pid_slot("b", 0x100), pid_slot("a", 0x101)])],
                ),
                "pid_bus_switch_legs_share_input",
                "program 1 slot 0x0200 has 2 Switch legs on input 'a'; a Take names an input, not \
                 a leg, so a Switch slot may have only one leg an input \
                 (pid_bus_switch_legs_share_input)",
            ),
            (
                assembly_of(
                    "a",
                    &[
                        pid_slot("a", 0x100),
                        switch_slot(&[pid_slot("a", 0x101), pid_slot("b", 0x101), essence_slot("b"), pid_slot("b", 0x102)]),
                    ],
                ),
                "pid_bus_switch_legs_share_input",
                "program 1 slot 0x0201 has 3 Switch legs on input 'b'; a Take names an input, not \
                 a leg, so a Switch slot may have only one leg an input \
                 (pid_bus_switch_legs_share_input)",
            ),
            (
                assembly_of("a", &[hitless_slot(pid_slot("a", 0x100), pid_slot("b", 0x100)), pid_slot("c", 0x101)]),
                "pid_bus_pcr_source_unresolved",
                "program 1: pcr_source input 'a' is read only as a leg of the Hitless slot 0x0200, \
                 which carries its merger's output rather than its legs, so the PCR source resolves \
                 to no slot of the program (pid_bus_pcr_source_unresolved)",
            ),
            (
                assembly_of("b", &[pid_slot("c", 0x101), hitless_slot(pid_slot("a", 0x100), pid_slot("b", 0x100))]),
                "pid_bus_pcr_source_unresolved",
                "program 1: pcr_source input 'b' is read only as a leg of the Hitless slot 0x0201, \
                 which carries its merger's output rather than its legs, so the PCR source resolves \
                 to no slot of the program (pid_bus_pcr_source_unresolved)",
            ),
        ];
        for (assembly, code, message) in cases {
            validate_flow_assembly(&assembly, &inputs, "test").expect("load takes it");
            validate_assembly_for_hotswap(&assembly, "test").expect("its schema");
            assert_eq!(
                AssemblyRefusal::over(None, &assembly),
                Some(AssemblyRefusal { code, message: message.to_string() })
            );
            let err = validate_written_assembly(Some(&assembly), None, "Flow 'f'").expect_err("refused");
            assert_eq!(err.code, code);
            assert_eq!(err.to_string(), format!("Flow 'f': {message}"));
        }
    }

    /// What the engine plays is not refused: a PCR source a Hitless slot's
    /// leg names that another slot of the program reads as well (the engine
    /// takes its PCR from that slot), a program's own PCR source past an
    /// assembly's that names a Hitless leg, Hitless legs that name PIDs and a
    /// Switch slot with one leg an input.
    #[test]
    fn what_the_engine_plays_is_not_refused() {
        let hitless = || hitless_slot(pid_slot("a", 0x100), pid_slot("b", 0x100));
        for assembly in [
            assembly_of("a", &[hitless(), pid_slot("a", 0x101)]),
            assembly_of("a", &[hitless(), essence_slot("a")]),
            assembly_of("a", &[hitless(), switch_slot(&[pid_slot("c", 0x101), essence_slot("a")])]),
            assembly_of("c", &[hitless(), switch_slot(&[pid_slot("c", 0x100), essence_slot("a")])]),
        ] {
            assert_eq!(AssemblyRefusal::over(None, &assembly), None, "{assembly:?}");
        }
        let mut own_pcr = assembly_of("a", &[hitless(), pid_slot("c", 0x101)]);
        own_pcr.programs[0].pcr_source = Some(PcrSource { input_id: "c".into(), pid: 0x101 });
        assert_eq!(AssemblyRefusal::over(None, &own_pcr), None);
        own_pcr.programs[0].pcr_source = None;
        assert_eq!(
            AssemblyRefusal::over(None, &own_pcr).map(|r| r.code),
            Some("pid_bus_pcr_source_unresolved"),
            "the assembly's PCR source is the program's fallback"
        );
        // The size of the tables is judged first.
        let mut wide = wide_assembly(43, 1);
        wide.programs[0].streams[0].source = serde_json::from_value(hitless_slot(essence_slot("a"), pid_slot("b", 1)))
            .expect("slot fixture");
        assert_eq!(AssemblyRefusal::over(None, &wide).map(|r| r.code), Some("pid_bus_psi_too_large"));
    }

    /// A whole config, or an edit of one flow, is refused such a shape where
    /// it adds or changes the assembly, and takes one the node holds
    /// unchanged, as the load does.
    #[test]
    fn a_whole_config_is_refused_only_the_unplayable_assembly_it_brings() {
        let flow = |id: &str, assembly: FlowAssembly| -> FlowConfig {
            let mut flow: FlowConfig = serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "input_ids": ["a", "b"], "output_ids": []
            }))
            .expect("flow fixture");
            flow.assembly = Some(assembly);
            flow
        };
        let shared = assembly_of("a", &[switch_slot(&[pid_slot("a", 0x100), pid_slot("a", 0x101)])]);
        let old = AppConfig { flows: vec![flow("held", shared.clone())], ..Default::default() };
        let mut new = old.clone();
        new.device_name = Some("renamed".into());
        validate_changed_assemblies(&old, &new).expect("held unchanged");
        new.flows.push(flow("new", assembly_of("a", &[hitless_slot(pid_slot("a", 0x100), essence_slot("b"))])));
        let err = validate_changed_assemblies(&old, &new).expect_err("a new one");
        assert_eq!(err.code, "pid_bus_hitless_leg_not_pid");
        assert!(err.to_string().starts_with("Flow 'new': program 1 slot 0x0200"), "{err}");
        new.flows.pop();
        new.flows[0].assembly =
            Some(assembly_of("a", &[switch_slot(&[pid_slot("a", 0x100), pid_slot("a", 0x102)])]));
        let err = validate_changed_assemblies(&old, &new).expect_err("a changed one");
        assert_eq!(err.code, "pid_bus_switch_legs_share_input");

        let held = &old.flows[0];
        let mut edited = held.clone();
        edited.name = "renamed".into();
        validate_changed_assembly(Some(held), &edited).expect("its assembly left alone");
        let err = validate_changed_assembly(None, &edited).expect_err("a flow the node does not hold");
        assert_eq!(err.code, "pid_bus_switch_legs_share_input");
        edited.assembly = Some(assembly_of("a", &[switch_slot(&[pid_slot("a", 0x100), pid_slot("b", 0x100)])]));
        validate_changed_assembly(Some(held), &edited).expect("changed to one it can play");
    }

    /// A Switch slot with two legs on one input that the flow holds already,
    /// with the same legs on the same program and out_pid, is not judged
    /// again by an edit or a swap that changes another slot: the engine
    /// starts such a flow, and refusing the slot refused every re-point of
    /// another program of it. One the write changes, moves or brings is
    /// judged, and so is every other shape beside it.
    #[test]
    fn a_switch_slot_held_with_two_legs_on_one_input_is_not_judged_again() {
        let shared = || switch_slot(&[pid_slot("a", 0x100), pid_slot("a", 0x101)]);
        let held = assembly_of("a", &[shared(), pid_slot("b", 0x101)]);
        let code = |r: Option<AssemblyRefusal>| r.map(|r| r.code);
        let repointed = assembly_of("a", &[shared(), pid_slot("c", 0x101)]);
        assert_eq!(code(AssemblyRefusal::over(None, &repointed)), Some("pid_bus_switch_legs_share_input"), "new");
        assert_eq!(AssemblyRefusal::over(Some(&held), &repointed), None, "the other slot re-pointed");
        validate_written_assembly(Some(&repointed), Some(&held), "Flow 'f'").expect("a swap of the other slot");

        let reordered = assembly_of("a", &[switch_slot(&[pid_slot("a", 0x101), pid_slot("a", 0x100)])]);
        let mut moved = repointed.clone();
        moved.programs[0].streams[0].out_pid = 0x202;
        let mut renumbered = repointed.clone();
        renumbered.programs[0].program_number = 2;
        let another = assembly_of(
            "a",
            &[shared(), switch_slot(&[pid_slot("b", 0x100), pid_slot("c", 0x100), pid_slot("c", 0x101)])],
        );
        for (changed, message) in [
            (&reordered, "program 1 slot 0x0200 has 2 Switch legs on input 'a'"),
            (&moved, "program 1 slot 0x0202 has 2 Switch legs on input 'a'"),
            (&renumbered, "program 2 slot 0x0200 has 2 Switch legs on input 'a'"),
            (&another, "program 1 slot 0x0201 has 2 Switch legs on input 'c'"),
        ] {
            let err = validate_written_assembly(Some(changed), Some(&held), "Flow 'f'").expect_err(message);
            assert_eq!(err.code, "pid_bus_switch_legs_share_input");
            assert!(err.to_string().starts_with(&format!("Flow 'f': {message};")), "{err}");
        }
        let beside = assembly_of("a", &[shared(), hitless_slot(pid_slot("b", 0x100), essence_slot("c"))]);
        assert_eq!(code(AssemblyRefusal::over(Some(&held), &beside)), Some("pid_bus_hitless_leg_not_pid"));

        // An edit of the flow, and a whole config, judge over the plan the
        // node holds for it.
        let flow = |assembly: FlowAssembly| -> FlowConfig {
            let mut flow: FlowConfig = serde_json::from_value(serde_json::json!({
                "id": "f", "name": "f", "input_ids": ["a", "b"], "output_ids": []
            }))
            .expect("flow fixture");
            flow.assembly = Some(assembly);
            flow
        };
        let old = AppConfig { flows: vec![flow(held.clone())], ..Default::default() };
        let mut new = old.clone();
        new.flows[0].assembly = Some(repointed.clone());
        validate_changed_assembly(Some(&old.flows[0]), &new.flows[0]).expect("an edit of the other slot");
        validate_changed_assemblies(&old, &new).expect("a whole config");
        new.flows[0].assembly = Some(reordered);
        assert_eq!(validate_changed_assemblies(&old, &new).map_err(|e| e.code), Err("pid_bus_switch_legs_share_input"));
    }

    #[test]
    fn assembly_passthrough_rejects_non_empty_programs() {
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Passthrough;
        let err = validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect_err("must reject passthrough with programs");
        assert!(err.to_string().contains("passthrough"));
    }

    #[test]
    fn assembly_spts_requires_pcr_source() {
        let mut a = spts_assembly("in-a");
        a.pcr_source = None;
        let err = validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect_err("must reject without pcr_source");
        assert!(err.to_string().contains("pcr_source"));
    }

    #[test]
    fn assembly_rejects_duplicate_program_numbers() {
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Mpts;
        a.programs.push(a.programs[0].clone()); // same program_number
        a.programs[1].pmt_pid = 0x1001;
        let err = validate_flow_assembly(&a, &["in-a".into()], "test").unwrap_err();
        assert!(err.to_string().contains("duplicate program_number"));
    }

    #[test]
    fn assembly_rejects_duplicate_pmt_pid() {
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Mpts;
        let mut p2 = a.programs[0].clone();
        p2.program_number = 2;
        a.programs.push(p2); // same pmt_pid
        let err = validate_flow_assembly(&a, &["in-a".into()], "test").unwrap_err();
        assert!(err.to_string().contains("duplicate pmt_pid"));
    }

    #[test]
    fn assembly_accepts_foreign_input_id() {
        // PES Switch Phase 2.1c Stage 3 (May 2026) dropped the
        // `assembly.input_ids ⊆ flow.input_ids` membership check —
        // cross-flow assembly references are now legal so an operator
        // can route ES from one flow's input into another flow's
        // assembly via the Node Bus Matrix. The cross-clock guard
        // (`check_assembly_clock_compatibility`) at resolve time judges
        // a flow's own inputs only; runtime closes surface as the
        // `pid_bus_slot_source_closed` Warning when the foreign input's
        // owning flow stops. Foreign refs to inputs that never resolve
        // degrade gracefully (the slot just stays silent) — they are no
        // longer rejected at validation time.
        let a = spts_assembly("in-foreign");
        validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect("foreign input_id is accepted post-PES-Switch");
    }

    #[test]
    fn assembly_rejects_out_pid_colliding_with_pmt_pid() {
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].out_pid = 0x1000;
        let err = validate_flow_assembly(&a, &["in-a".into()], "test").unwrap_err();
        assert!(err.to_string().contains("collides with pmt_pid"));
    }

    #[test]
    fn assembly_rejects_out_pid_colliding_with_sibling_programs_pmt_pid() {
        // PIDs are global per mux: the manager's PMT-PID allocator and
        // out_pid allocator share the 0x100 base, so '+ Add program'
        // can mint a pmt_pid equal to a sibling program's ES out_pid.
        // Pre-fix, both validators only checked a stream's out_pid
        // against its OWN program's pmt_pid and this corrupt MPTS
        // passed clean.
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Mpts;
        let mut p2 = a.programs[0].clone();
        p2.program_number = 2;
        p2.pmt_pid = 0x100; // == program 1's ES out_pid
        p2.streams[0].out_pid = 0x300;
        p2.streams[0].source = SlotSource::Pid {
            input_id: "in-a".into(),
            source_pid: 0x300,
        };
        p2.pcr_source = Some(PcrSource {
            input_id: "in-a".into(),
            pid: 0x300,
        });
        a.programs.push(p2);
        let err = validate_flow_assembly(&a, &["in-a".into()], "test").unwrap_err();
        assert!(
            err.to_string().contains("collides with pmt_pid of program"),
            "got: {err}"
        );
    }

    /// No PID is twice in an assembly that is accepted, on the flow's own
    /// routes or the hot swap's, as an ES or a PMT PID of any of its programs,
    /// and no program number: what the assembler keys a slot and a program by.
    /// Every way to give two programs and three slots one of five PIDs each.
    #[test]
    fn an_accepted_assembly_has_no_pid_or_number_twice() {
        let mut accepted = 0;
        for pick in 0..5usize.pow(5) {
            let pid = |i: u32| 0x100 + (pick / 5usize.pow(i) % 5) as u16;
            let pids: Vec<u16> = (0..5).map(pid).collect();
            let distinct =
                pids.iter().collect::<std::collections::HashSet<_>>().len() == pids.len();
            for (numbers, spts) in [([1, 2], false), ([3, 3], false), ([1, 2], true)] {
                let mut a = spts_assembly("in-a");
                if !spts {
                    a.kind = AssemblyKind::Mpts;
                }
                let mut second = a.programs[0].clone();
                let mut third = a.programs[0].streams[0].clone();
                (a.programs[0].program_number, second.program_number) = (numbers[0], numbers[1]);
                (a.programs[0].pmt_pid, second.pmt_pid) = (pids[0], pids[1]);
                (a.programs[0].streams[0].out_pid, third.out_pid) = (pids[2], pids[3]);
                second.streams[0].out_pid = pids[4];
                a.programs[0].streams.push(third);
                a.programs.push(second);
                let right = distinct && numbers[0] != numbers[1] && !spts;
                let flow = validate_flow_assembly(&a, &["in-a".into()], "test");
                let swap = validate_assembly_for_hotswap(&a, "test");
                assert_eq!((flow.is_ok(), swap.is_ok()), (right, right), "{pids:X?} {numbers:?}");
                accepted += usize::from(right);
            }
        }
        assert_eq!(accepted, 120, "the five PIDs in every order");
    }

    #[test]
    fn assembly_rejects_duplicate_out_pid_across_programs() {
        // Cross-program out_pid duplicates were invisible pre-fix: the
        // uniqueness set was scoped per program, but the assembler
        // stamps independent CC sequences from both sources onto one
        // PID — a corrupt mux.
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Mpts;
        let mut p2 = a.programs[0].clone();
        p2.program_number = 2;
        p2.pmt_pid = 0x1001;
        // streams[0].out_pid stays 0x100 — same as program 1's.
        a.programs.push(p2);
        let err = validate_flow_assembly(&a, &["in-a".into()], "test").unwrap_err();
        assert!(
            err.to_string().contains("duplicated across programs"),
            "got: {err}"
        );
    }

    #[test]
    fn assembly_accepts_disjoint_mpts_pids() {
        // Sanity: a well-formed two-program MPTS with disjoint PMT and
        // ES PIDs still validates after the mux-wide checks.
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Mpts;
        let mut p2 = a.programs[0].clone();
        p2.program_number = 2;
        p2.pmt_pid = 0x1001;
        p2.streams[0].out_pid = 0x300;
        p2.streams[0].source = SlotSource::Pid {
            input_id: "in-a".into(),
            source_pid: 0x300,
        };
        p2.pcr_source = Some(PcrSource {
            input_id: "in-a".into(),
            pid: 0x300,
        });
        a.programs.push(p2);
        validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect("disjoint MPTS PIDs must pass");
    }

    #[test]
    fn assembly_rejects_nested_hitless() {
        let inner = SlotSource::Hitless {
            primary: Box::new(SlotSource::Pid {
                input_id: "in-a".into(),
                source_pid: 0x100,
            }),
            backup: Box::new(SlotSource::Essence {
                input_id: "in-a".into(),
                kind: EssenceKind::Video,
            }),
            mode: Default::default(),
            stall_ms: None,
            reorder_window: None,
            path_differential_ms: None,
        };
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Hitless {
            primary: Box::new(inner),
            backup: Box::new(SlotSource::Pid {
                input_id: "in-a".into(),
                source_pid: 0x101,
            }),
            mode: Default::default(),
            stall_ms: None,
            reorder_window: None,
            path_differential_ms: None,
        };
        let err = validate_flow_assembly(&a, &["in-a".into()], "test").unwrap_err();
        assert!(err.to_string().contains("nest"));
    }

    fn hitless_assembly(mode: HitlessMode, reorder_window: Option<u16>) -> FlowAssembly {
        let pid = |input_id: &str| {
            Box::new(SlotSource::Pid { input_id: input_id.into(), source_pid: 0x100 })
        };
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Hitless {
            primary: pid("in-a"),
            backup: pid("in-b"),
            mode,
            stall_ms: None,
            reorder_window,
            path_differential_ms: None,
        };
        a
    }

    /// The window sizes the seq-aware merger, any multiple of 64 in range;
    /// the primary-preference merger has none to size.
    #[test]
    fn assembly_hitless_reorder_window_is_seq_aware_only() {
        let inputs = ["in-a".to_string(), "in-b".to_string()];
        for w in [64, 192, 1024, 4096] {
            validate_flow_assembly(&hitless_assembly(HitlessMode::SeqAware, Some(w)), &inputs, "t")
                .unwrap_or_else(|e| panic!("{w}: {e}"));
        }
        for w in [0, 100, 4160] {
            let err = validate_flow_assembly(
                &hitless_assembly(HitlessMode::SeqAware, Some(w)),
                &inputs,
                "t",
            )
            .unwrap_err();
            assert!(err.to_string().contains("multiple of 64"), "{w}: {err}");
        }
        let err = validate_flow_assembly(
            &hitless_assembly(HitlessMode::PrimaryPreference, Some(1024)),
            &inputs,
            "t",
        )
        .unwrap_err();
        assert!(err.to_string().contains("only to mode \"seq_aware\""), "{err}");
        validate_flow_assembly(&hitless_assembly(HitlessMode::PrimaryPreference, None), &inputs, "t")
            .expect("no window, no refusal");
    }

    /// A window persisted on a primary-preference slot, by a release that
    /// accepted it and applied it nowhere, is dropped at load rather than
    /// failing the boot; a seq-aware slot keeps its own.
    #[test]
    fn a_persisted_primary_preference_reorder_window_is_repaired_at_load() {
        let flow = |id: &str, assembly: FlowAssembly| -> FlowConfig {
            let mut f: FlowConfig = serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "input_ids": ["in-a", "in-b"], "output_ids": []
            }))
            .expect("flow fixture");
            f.assembly = Some(assembly);
            f
        };
        let mut config = AppConfig {
            flows: vec![
                flow("stale", hitless_assembly(HitlessMode::PrimaryPreference, Some(512))),
                flow("sized", hitless_assembly(HitlessMode::SeqAware, Some(512))),
            ],
            ..Default::default()
        };
        assert_eq!(repair_hitless_reorder_windows(&mut config), vec!["stale".to_string()]);
        let window = |f: &FlowConfig| match &f.assembly.as_ref().unwrap().programs[0].streams[0].source {
            SlotSource::Hitless { reorder_window, .. } => *reorder_window,
            _ => unreachable!(),
        };
        assert_eq!(window(&config.flows[0]), None);
        assert_eq!(window(&config.flows[1]), Some(512));
        assert!(repair_hitless_reorder_windows(&mut config).is_empty(), "nothing left to repair");
    }

    /// A seq-aware Hitless slot over legs `a` and `b` on assembled flow
    /// "f", whose inputs are `own`, beside `others` flows; every input in
    /// `inputs`.
    fn seq_aware_config(
        own: &[&str],
        inputs: Vec<serde_json::Value>,
        others: Vec<serde_json::Value>,
    ) -> AppConfig {
        let mut flow: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "f", "name": "f", "input_ids": own, "output_ids": []
        }))
        .expect("flow fixture");
        flow.assembly = Some(hitless_assembly(HitlessMode::SeqAware, Some(512)));
        let mut flows = vec![flow];
        for other in others {
            flows.push(serde_json::from_value(other).expect("flow fixture"));
        }
        AppConfig {
            inputs: inputs
                .into_iter()
                .map(|i| serde_json::from_value(i).expect("input fixture"))
                .collect(),
            flows,
            ..Default::default()
        }
    }

    fn rtp_leg(id: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut leg = serde_json::json!({
            "id": id, "name": id, "type": "rtp", "bind_addr": "127.0.0.1:5000"
        });
        leg.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        leg
    }

    /// A seq-aware Hitless slot merges on each leg's upstream sequence
    /// number, so each leg must reach the bus with one: an RTP or RIST
    /// input (a FEC-decoded one included) that no ingress transcode or
    /// post-process stage rewrites — the runtime's own rule, its stages'
    /// `would_run`, not the input type. Validation accepted any leg: with an
    /// unsequenced primary both legs reached the output, every packet
    /// twice; with an unsequenced backup the slot never failed over.
    #[test]
    fn a_seq_aware_hitless_leg_must_carry_a_sequence_number() {
        use serde_json::json;
        let both = ["in-a", "in-b"];
        let ok = |inputs: Vec<serde_json::Value>, own: &[&str], others: Vec<serde_json::Value>| {
            let config = seq_aware_config(own, inputs, others);
            validate_hitless_seq_aware_legs(config.flows[0].assembly.as_ref().unwrap(), "f", &config)
        };
        let refused = |inputs, own: &[&str], others, needle: &str| {
            let err = ok(inputs, own, others).expect_err(needle);
            let text = err.to_string();
            assert!(text.contains(needle), "{needle}: {text}");
            assert!(text.contains("hitless_seq_aware_leg_unsequenced"), "{text}");
        };
        let plain = || vec![rtp_leg("in-a", json!({})), rtp_leg("in-b", json!({}))];
        ok(plain(), &both, vec![]).expect("two plain RTP legs");
        ok(
            vec![
                rtp_leg("in-a", json!({ "fec_decode": { "columns": 5, "rows": 5 } })),
                json!({ "id": "in-b", "name": "in-b", "type": "rist", "bind_addr": "127.0.0.1:6000" }),
            ],
            &both,
            vec![],
        )
        .expect("FEC-decoded RTP, and RIST");
        refused(
            vec![
                rtp_leg("in-a", json!({})),
                json!({ "id": "in-b", "name": "in-b", "type": "srt", "mode": "listener",
                        "local_addr": "127.0.0.1:9000" }),
            ],
            &both,
            vec![],
            "backup leg",
        );
        refused(
            vec![rtp_leg("in-a", json!({ "program_number": 1 })), rtp_leg("in-b", json!({}))],
            &both,
            vec![],
            "`program_number`",
        );
        refused(
            vec![rtp_leg("in-a", json!({ "audio_encode": { "codec": "aac_lc" } })), rtp_leg("in-b", json!({}))],
            &both,
            vec![],
            "ingress transcode",
        );
        refused(
            vec![rtp_leg("in-a", json!({ "pid_map": { "256": 512 } })), rtp_leg("in-b", json!({}))],
            &both,
            vec![],
            "`pid_map`",
        );
        // A leg owned by a passthrough host flow has its clock regenerated
        // there, unless it passes its clock through.
        let host = || json!({ "id": "host", "name": "host", "input_ids": ["in-a"], "output_ids": [] });
        refused(plain(), &["in-b"], vec![host()], "`passthrough_clock: true`");
        ok(
            vec![rtp_leg("in-a", json!({ "passthrough_clock": true })), rtp_leg("in-b", json!({}))],
            &["in-b"],
            vec![host()],
        )
        .expect("a host-flow leg that passes its clock through");
        // A primary-preference slot merges on nothing.
        let mut config = seq_aware_config(&both, plain(), vec![]);
        config.inputs[1] = serde_json::from_value(json!({
            "id": "in-b", "name": "in-b", "type": "srt", "mode": "listener", "local_addr": "127.0.0.1:9000"
        }))
        .unwrap();
        config.flows[0].assembly = Some(hitless_assembly(HitlessMode::PrimaryPreference, None));
        validate_hitless_seq_aware_legs(config.flows[0].assembly.as_ref().unwrap(), "f", &config)
            .expect("primary preference");
    }

    /// The routes that validate a flow or an input alone — create / update
    /// flow, update input — refuse one that would leave a seq-aware leg
    /// with no sequence number.
    #[test]
    fn a_flow_or_input_edit_cannot_unsequence_a_seq_aware_leg() {
        use serde_json::json;
        let config = seq_aware_config(
            &["in-a", "in-b"],
            vec![rtp_leg("in-a", json!({})), rtp_leg("in-b", json!({}))],
            vec![],
        );
        let edited: InputDefinition =
            serde_json::from_value(rtp_leg("in-a", json!({ "program_number": 3 }))).unwrap();
        let err = validate_input_hitless_legs(&edited, &config).unwrap_err();
        assert!(err.to_string().contains("`program_number`"), "{err}");
        let untouched: InputDefinition = serde_json::from_value(rtp_leg("in-a", json!({}))).unwrap();
        validate_input_hitless_legs(&untouched, &config).expect("an edit that keeps the seq");
        // The flow's legs moved onto a passthrough host flow's input, its
        // own assembly dropped: its clock is regenerated.
        let host: FlowConfig = serde_json::from_value(json!({
            "id": "host", "name": "host", "input_ids": ["in-a", "in-b"], "output_ids": []
        }))
        .unwrap();
        let mut f = config.flows[0].clone();
        f.input_ids.clear();
        let mut both = config.clone();
        both.flows.push(host);
        let err = validate_flow_hitless_legs(&f, &both).unwrap_err();
        assert!(err.to_string().contains("`passthrough_clock: true`"), "{err}");
    }

    /// A leg's owning flow decides whether its clock is regenerated, so a
    /// flow create or update is judged on every flow's seq-aware slots, not
    /// only its own: a host flow that drops its `assembly`, or a passthrough
    /// flow created on a leg input no flow owned, unsequences another
    /// flow's legs. Both were accepted — only the edited flow's own
    /// assembly was read, and a flow without one passed outright.
    #[test]
    fn a_flow_edit_cannot_unsequence_another_flows_seq_aware_leg() {
        use serde_json::json;
        // "host" owns both legs and assembles them itself; "f"'s seq-aware
        // slot reads them across flows.
        let host = || -> FlowConfig {
            let mut host: FlowConfig = serde_json::from_value(json!({
                "id": "host", "name": "host", "input_ids": ["in-a", "in-b"], "output_ids": []
            }))
            .unwrap();
            host.assembly = Some(spts_assembly("in-a"));
            host
        };
        let legs = || vec![rtp_leg("in-a", json!({})), rtp_leg("in-b", json!({}))];
        let mut config = seq_aware_config(&[], legs(), vec![]);
        config.flows.push(host());
        validate_flow_hitless_legs(&host(), &config).expect("an assembled host claims their clock");
        let mut passthrough = host();
        passthrough.assembly = None;
        let err = validate_flow_hitless_legs(&passthrough, &config).unwrap_err().to_string();
        assert!(err.starts_with("Flow 'f'"), "{err}");
        assert!(err.contains("primary leg") && err.contains("`passthrough_clock: true`"), "{err}");

        // A passthrough flow created on a leg input no flow owns.
        let mut config = seq_aware_config(&[], legs(), vec![]);
        let new: FlowConfig = serde_json::from_value(json!({
            "id": "new", "name": "new", "input_ids": ["in-b"], "output_ids": []
        }))
        .unwrap();
        let err = validate_flow_hitless_legs(&new, &config).unwrap_err().to_string();
        assert!(err.starts_with("Flow 'f'") && err.contains("backup leg"), "{err}");
        config.inputs[1] =
            serde_json::from_value(rtp_leg("in-b", json!({ "passthrough_clock": true }))).unwrap();
        validate_flow_hitless_legs(&new, &config).expect("a leg that passes its clock through");
    }

    /// An input hot-added to a flow (`add_input`) is judged on its own
    /// definition and on the flow that takes it on, like an input edit and a
    /// flow edit together. Nothing judged it: it was spawned as sent.
    #[test]
    fn a_hot_added_input_cannot_unsequence_a_seq_aware_leg() {
        use serde_json::json;
        // "f"'s slot reads its own in-a and in-b, which no flow owns yet;
        // "p" is a passthrough flow, "asm" an assembled one.
        let mut asm: FlowConfig = serde_json::from_value(json!({
            "id": "asm", "name": "asm", "input_ids": [], "output_ids": []
        }))
        .unwrap();
        asm.assembly = Some(spts_assembly("in-a"));
        let mut config = seq_aware_config(
            &["in-a"],
            vec![rtp_leg("in-a", json!({})), rtp_leg("in-b", json!({}))],
            vec![json!({ "id": "p", "name": "p", "input_ids": [], "output_ids": [] })],
        );
        config.flows.push(asm);
        let in_b = |extra| serde_json::from_value::<InputDefinition>(rtp_leg("in-b", extra)).unwrap();
        validate_add_input_hitless_legs("asm", &in_b(json!({})), &config)
            .expect("an assembled flow claims its clock");
        let err = validate_add_input_hitless_legs("p", &in_b(json!({})), &config).unwrap_err().to_string();
        assert!(err.starts_with("Flow 'f'") && err.contains("`passthrough_clock: true`"), "{err}");
        let err = validate_add_input_hitless_legs("asm", &in_b(json!({ "program_number": 2 })), &config)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`program_number`"), "{err}");
        let other: InputDefinition = serde_json::from_value(rtp_leg("in-c", json!({}))).unwrap();
        validate_add_input_hitless_legs("p", &other, &config).expect("no leg");
    }

    /// A targeted edit is refused over the seq-aware legs it involves only:
    /// a slot already unsequenced elsewhere on the node blocked every edit,
    /// with an error naming a flow the edit never touched. It is judged on an
    /// edit to its own flow or legs.
    #[test]
    fn a_targeted_edit_is_judged_only_on_the_legs_it_involves() {
        use serde_json::json;
        // "f"'s backup is SRT: unsequenced already. "g" owns in-c, no leg.
        let config = seq_aware_config(
            &["in-a", "in-b"],
            vec![
                rtp_leg("in-a", json!({})),
                json!({ "id": "in-b", "name": "in-b", "type": "srt", "mode": "listener",
                        "local_addr": "127.0.0.1:9000" }),
                rtp_leg("in-c", json!({})),
            ],
            vec![json!({ "id": "g", "name": "g", "input_ids": ["in-c"], "output_ids": [] })],
        );
        let in_c: InputDefinition =
            serde_json::from_value(rtp_leg("in-c", json!({ "program_number": 4 }))).unwrap();
        validate_input_hitless_legs(&in_c, &config).expect("an input that is no leg");
        let mut g = config.flows[1].clone();
        g.name = "renamed".into();
        validate_flow_hitless_legs(&g, &config).expect("a flow that owns no leg");
        let in_d: InputDefinition = serde_json::from_value(rtp_leg("in-d", json!({}))).unwrap();
        validate_add_input_hitless_legs("g", &in_d, &config).expect("an input that is no leg");
        let err = validate_flow_hitless_legs(&config.flows[0], &config).unwrap_err().to_string();
        assert!(err.contains("backup leg"), "the slot's own flow: {err}");
        let err = validate_input_hitless_legs(&config.inputs[1], &config).unwrap_err().to_string();
        assert!(err.contains("backup leg"), "the leg itself: {err}");
    }

    /// Such a slot persisted by a release that accepted it is switched to
    /// primary preference at load — its seq-aware-only fields dropped —
    /// rather than failing the boot.
    #[test]
    fn a_persisted_unsequenced_seq_aware_slot_is_repaired_at_load() {
        use serde_json::json;
        let mut config = seq_aware_config(
            &["in-a", "in-b"],
            vec![
                rtp_leg("in-a", json!({})),
                json!({ "id": "in-b", "name": "in-b", "type": "srt", "mode": "listener",
                        "local_addr": "127.0.0.1:9000" }),
            ],
            vec![],
        );
        if let Some(SlotSource::Hitless { path_differential_ms, .. }) =
            config.flows[0].assembly.as_mut().map(|a| &mut a.programs[0].streams[0].source)
        {
            *path_differential_ms = Some(50);
        }
        let repaired = repair_hitless_seq_aware_legs(&mut config);
        assert_eq!(repaired.len(), 1);
        assert_eq!((repaired[0].flow_id.as_str(), repaired[0].leg, repaired[0].input_id.as_str()), ("f", "backup", "in-b"));
        match &config.flows[0].assembly.as_ref().unwrap().programs[0].streams[0].source {
            SlotSource::Hitless { mode, reorder_window, path_differential_ms, .. } => {
                assert_eq!(*mode, HitlessMode::PrimaryPreference);
                assert_eq!((*reorder_window, *path_differential_ms), (None, None));
            }
            other => panic!("{other:?}"),
        }
        validate_hitless_seq_aware_legs(config.flows[0].assembly.as_ref().unwrap(), "f", &config)
            .expect("nothing left to refuse");
        assert!(repair_hitless_seq_aware_legs(&mut config).is_empty(), "nothing left to repair");
    }

    /// Every route that takes a whole config runs `repair_hitless_slots`:
    /// both refusals earlier releases knew nothing of are repaired —
    /// a seq-aware slot with an unsequenced leg switched to primary
    /// preference, a primary-preference slot's `reorder_window` dropped —
    /// the result validates, and each seq-aware slot is reported as a
    /// Warning `config` event naming its flow. Only the load repaired them;
    /// a reload, `PUT /api/v1/config` or a manager push of such a config was
    /// refused whole.
    #[test]
    fn a_whole_config_has_its_hitless_slots_repaired_and_reported() {
        use serde_json::json;
        let mut config = seq_aware_config(
            &["in-a", "in-b"],
            vec![
                rtp_leg("in-a", json!({})),
                json!({ "id": "in-b", "name": "in-b", "type": "srt", "mode": "listener",
                        "local_addr": "127.0.0.1:9000" }),
            ],
            vec![json!({ "id": "g", "name": "g", "input_ids": [], "output_ids": [] })],
        );
        config.flows[1].assembly = Some(hitless_assembly(HitlessMode::PrimaryPreference, Some(1024)));
        let repairs = repair_hitless_slots(&mut config);
        assert_eq!(repairs.reorder_windows, ["g"]);
        assert_eq!(repairs.seq_aware.len(), 1);
        for flow in &config.flows {
            let assembly = flow.assembly.as_ref().unwrap();
            validate_hitless_seq_aware_legs(assembly, &flow.id, &config).expect("nothing to refuse");
            validate_flow_assembly(assembly, &["in-a".into(), "in-b".into()], &flow.id)
                .expect("no reorder_window left on primary preference");
        }

        let (sender, mut events) = crate::manager::events::event_channel();
        repairs.report(&sender);
        let reported: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(reported.len(), 1, "one event per seq-aware slot");
        let event = &reported[0];
        assert_eq!(event.category, "config");
        assert_eq!(event.flow_id.as_deref(), Some("f"));
        let details = event.details.as_ref().unwrap();
        assert_eq!(details["error_code"], "hitless_seq_aware_leg_unsequenced");
        assert_eq!(details["repaired_to"], "primary_preference");
        assert_eq!((details["leg"].as_str(), details["input_id"].as_str()), (Some("backup"), Some("in-b")));
        assert!(repair_hitless_slots(&mut config).is_empty(), "nothing left to repair");
    }

    /// An AAC channel count the encoder has no mode for — `audio_encode`'s
    /// 7 with `aac_lc`, a `transcode` block's 7 or 9-16 beside AAC, or other
    /// than 2 beside HE-AAC v2 — passed validation before this release,
    /// whose refusal of it at load took the whole node down at boot (every
    /// flow off, no manager link to fix it over). Every route that takes a
    /// whole config repairs it instead, on inputs and outputs alike, to a
    /// count the encoder has (7 to 6, 9-16 to 8, HE-AAC v2 to 2), and reports
    /// each as a Warning `config` event naming the entity; counts the
    /// encoder takes are left alone, and a repaired config validates.
    #[test]
    fn a_whole_config_has_its_aac_channel_counts_repaired_and_reported() {
        use serde_json::json;
        let mut config = AppConfig {
            inputs: vec![
                serde_json::from_value(json!({
                    "id": "in-srt", "name": "in-srt", "type": "srt", "mode": "listener",
                    "local_addr": "127.0.0.1:9000",
                    "audio_encode": { "codec": "he_aac_v1" }, "transcode": { "channels": 7 }
                }))
                .unwrap(),
                serde_json::from_value(json!({
                    "id": "in-ok", "name": "in-ok", "type": "udp", "bind_addr": "127.0.0.1:41880",
                    "audio_encode": { "codec": "aac_lc", "channels": 8 }, "transcode": { "channels": 6 }
                }))
                .unwrap(),
            ],
            outputs: vec![
                serde_json::from_value(json!({
                    "type": "udp", "id": "o-seven", "name": "o", "dest_addr": "239.0.0.1:5000",
                    "audio_encode": { "codec": "aac_lc", "channels": 7 }
                }))
                .unwrap(),
                serde_json::from_value(json!({
                    "type": "udp", "id": "o-nine", "name": "o", "dest_addr": "239.0.0.1:5002",
                    "audio_encode": { "codec": "aac_lc" }, "transcode": { "channels": 9 }
                }))
                .unwrap(),
                serde_json::from_value(json!({
                    "type": "rtmp", "id": "o-ps", "name": "o", "dest_url": "rtmp://127.0.0.1/live", "stream_key": "k",
                    "audio_encode": { "codec": "he_aac_v2" }, "transcode": { "channels": 1 }
                }))
                .unwrap(),
                serde_json::from_value(json!({
                    "type": "udp", "id": "o-ac3", "name": "o", "dest_addr": "239.0.0.1:5004",
                    "audio_encode": { "codec": "ac3" }, "transcode": { "channels": 7 }
                }))
                .unwrap(),
            ],
            ..Default::default()
        };
        assert!(validate_config(&config).is_err(), "refused as it stands");
        let untouched = (config.inputs[1].clone(), config.outputs[3].clone());
        let repairs = repair_aac_channel_counts(&mut config);
        validate_config(&config).expect("a repaired config validates");
        let got: Vec<_> =
            repairs.0.iter().map(|r| (r.kind, r.id.as_str(), r.field, r.codec.as_str(), r.was, r.now)).collect();
        assert_eq!(
            got,
            [
                ("input", "in-srt", "transcode.channels", "he_aac_v1", 7, 6),
                ("output", "o-seven", "audio_encode.channels", "aac_lc", 7, 6),
                ("output", "o-nine", "transcode.channels", "aac_lc", 9, 8),
                ("output", "o-ps", "transcode.channels", "he_aac_v2", 1, 2),
            ]
        );
        assert_eq!((config.inputs[1].clone(), config.outputs[3].clone()), untouched, "counts the encoder takes");
        let json = serde_json::to_value(&config.outputs[0]).unwrap();
        assert_eq!(json["audio_encode"]["channels"], 6);
        assert_eq!(json["dest_addr"], "239.0.0.1:5000", "the rest of the output as it was");

        let (sender, mut events) = crate::manager::events::event_channel();
        repairs.report(&sender);
        let reported: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(reported.len(), 4, "one event per repair");
        assert_eq!(reported[0].input_id.as_deref(), Some("in-srt"));
        assert_eq!(reported[1].output_id.as_deref(), Some("o-seven"));
        for e in &reported {
            assert_eq!((e.severity, e.category.as_str()), (crate::manager::events::EventSeverity::Warning, "config"));
            assert_eq!(e.details.as_ref().unwrap()["error_code"], "aac_channels_repaired");
        }
        assert!(repair_aac_channel_counts(&mut config).is_empty(), "nothing left to repair");
    }

    /// An input id that takes the Hitless mergers' key prefix is refused a
    /// new input, but a whole config holding one — an earlier release
    /// accepted it — validates, and is reported, as a Warning `config` event
    /// naming the input, rather than refused or left unsaid; nothing is
    /// repaired, so nothing is written back.
    #[test]
    fn a_reserved_input_id_is_refused_new_and_warned_of_in_a_whole_config() {
        let err = validate_new_input_id("hitless:cam1").expect_err("a reserved id");
        assert!(err.to_string().contains("input_id_reserved"), "{err}");
        validate_new_input_id("cam1").expect("any other id");

        let mut config = crate::config::models::AppConfig {
            inputs: vec![serde_json::from_value(serde_json::json!({
                "id": "hitless:cam1", "name": "cam1", "type": "udp", "bind_addr": "127.0.0.1:41879"
            }))
            .expect("input fixture")],
            ..Default::default()
        };
        let repairs = repair_hitless_slots(&mut config);
        validate_config(&config).expect("a whole config keeps it");
        assert_eq!(repairs.reserved_input_ids, ["hitless:cam1"]);
        assert!(repairs.is_empty(), "nothing repaired, nothing to write back");

        let (sender, mut events) = crate::manager::events::event_channel();
        repairs.report(&sender);
        let reported: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(reported.len(), 1);
        let event = &reported[0];
        assert_eq!(event.severity, crate::manager::events::EventSeverity::Warning);
        assert_eq!(event.category, "config");
        assert_eq!(event.input_id.as_deref(), Some("hitless:cam1"));
        assert_eq!(event.details.as_ref().unwrap()["error_code"], "input_id_reserved");
    }

    #[test]
    fn assembly_valid_spts_passes() {
        let a = spts_assembly("in-a");
        validate_flow_assembly(&a, &["in-a".into()], "test").expect("valid");
    }

    #[test]
    fn assembly_rejects_pcr_source_not_on_any_slot() {
        let mut a = spts_assembly("in-a");
        // Keep the one slot on PID 0x100, but point PCR at a different PID
        // on the same input — no slot carries it, so resolution must fail.
        a.pcr_source = Some(PcrSource {
            input_id: "in-a".into(),
            pid: 0x200,
        });
        let err = validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect_err("must reject unresolved pcr_source");
        let msg = err.to_string();
        assert!(msg.contains("pcr_source"), "message was: {msg}");
        assert!(msg.contains("does not resolve"), "message was: {msg}");
    }

    #[test]
    fn assembly_mpts_rejects_program_without_pcr_source() {
        // Two programs; no flow-level pcr, no per-program pcr on program 2.
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Mpts;
        a.pcr_source = None;
        a.programs[0].pcr_source = Some(PcrSource { input_id: "in-a".into(), pid: 0x100 });
        let mut p2 = a.programs[0].clone();
        p2.program_number = 2;
        p2.pmt_pid = 0x1001;
        p2.pcr_source = None; // missing — no flow-level fallback either
        a.programs.push(p2);
        let err = validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect_err("must reject MPTS program without pcr_source");
        assert!(err.to_string().contains("mpts program 2"));
    }

    #[test]
    fn assembly_mpts_flow_level_pcr_applies_as_fallback() {
        let mut a = spts_assembly("in-a");
        a.kind = AssemblyKind::Mpts;
        // Flow-level pcr already set by spts_assembly(). Program 2 has no
        // per-program override and must inherit from the flow level.
        // (Distinct out_pid — out_pids are unique mux-wide; the PCR
        // fallback cross-check keys on the slot's SOURCE pid, which
        // stays in-a/0x100.)
        let mut p2 = a.programs[0].clone();
        p2.program_number = 2;
        p2.pmt_pid = 0x1001;
        p2.pcr_source = None;
        p2.streams[0].out_pid = 0x300;
        a.programs.push(p2);
        validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect("MPTS with flow-level pcr fallback must pass");
    }

    #[test]
    fn assembly_spts_accepts_per_program_pcr_only() {
        // Per-program pcr_source is enough for SPTS — flow-level not
        // required when the single program carries its own.
        let mut a = spts_assembly("in-a");
        a.pcr_source = None;
        a.programs[0].pcr_source = Some(PcrSource { input_id: "in-a".into(), pid: 0x100 });
        validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect("SPTS with program-level pcr must pass");
    }

    #[test]
    fn assembly_accepts_pcr_source_on_essence_slot() {
        // PCR points at a specific PID, but the slot is Essence — resolution
        // is deferred to runtime, so validation must accept it.
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Essence {
            input_id: "in-a".into(),
            kind: EssenceKind::Video,
        };
        a.pcr_source = Some(PcrSource {
            input_id: "in-a".into(),
            pid: 0x321,
        });
        validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect("essence slot defers pcr resolution to runtime");
    }

    #[test]
    fn assembly_switch_slot_two_pid_legs_passes() {
        use crate::config::models::SwitchLeg;
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Switch {
            legs: vec![
                SwitchLeg::Pid { input_id: "in-a".into(), source_pid: 0x100 },
                SwitchLeg::Pid { input_id: "in-b".into(), source_pid: 0x100 },
            ],
            initial_input_id: "in-a".into(),
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        validate_flow_assembly(&a, &["in-a".into(), "in-b".into()], "test")
            .expect("two Pid legs with valid initial must pass");
    }

    #[test]
    fn assembly_switch_slot_initial_not_in_legs_rejected() {
        use crate::config::models::SwitchLeg;
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Switch {
            legs: vec![
                SwitchLeg::Pid { input_id: "in-a".into(), source_pid: 0x100 },
                SwitchLeg::Pid { input_id: "in-b".into(), source_pid: 0x100 },
            ],
            initial_input_id: "in-c".into(),
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        let err = validate_flow_assembly(&a, &["in-a".into(), "in-b".into()], "test")
            .expect_err("initial_input_id not in legs must be rejected");
        assert!(err.to_string().contains("pid_bus_switch_initial_leg_unknown"));
    }

    #[test]
    fn assembly_switch_slot_empty_legs_rejected() {
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Switch {
            legs: vec![],
            initial_input_id: "in-a".into(),
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        let err = validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect_err("empty legs must be rejected");
        assert!(err.to_string().contains("pid_bus_switch_empty_legs"));
    }

    #[test]
    fn assembly_switch_slot_duplicate_leg_rejected() {
        use crate::config::models::SwitchLeg;
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Switch {
            legs: vec![
                SwitchLeg::Pid { input_id: "in-a".into(), source_pid: 0x100 },
                SwitchLeg::Pid { input_id: "in-a".into(), source_pid: 0x100 },
            ],
            initial_input_id: "in-a".into(),
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        let err = validate_flow_assembly(&a, &["in-a".into()], "test")
            .expect_err("duplicate (input_id, pid) leg must be rejected");
        assert!(err.to_string().contains("pid_bus_switch_duplicate_leg"));
    }

    #[test]
    fn assembly_switch_slot_essence_kind_mismatch_rejected() {
        use crate::config::models::SwitchLeg;
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Switch {
            legs: vec![
                SwitchLeg::Essence { input_id: "in-a".into(), kind: EssenceKind::Video },
                SwitchLeg::Essence { input_id: "in-b".into(), kind: EssenceKind::Audio },
            ],
            initial_input_id: "in-a".into(),
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        let err = validate_flow_assembly(&a, &["in-a".into(), "in-b".into()], "test")
            .expect_err("mixed essence kinds must be rejected");
        assert!(err.to_string().contains("pid_bus_switch_legs_kind_mismatch"));
    }

    #[test]
    fn assembly_switch_slot_too_many_legs_rejected() {
        use crate::config::models::SwitchLeg;
        let mut a = spts_assembly("in-0");
        a.pcr_source = Some(PcrSource { input_id: "in-0".into(), pid: 0x100 });
        let legs: Vec<SwitchLeg> = (0..65)
            .map(|i| SwitchLeg::Pid {
                input_id: format!("in-{i}"),
                source_pid: 0x100,
            })
            .collect();
        a.programs[0].streams[0].source = SlotSource::Switch {
            legs,
            initial_input_id: "in-0".into(),
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        let inputs: Vec<String> = (0..65).map(|i| format!("in-{i}")).collect();
        let err = validate_flow_assembly(&a, &inputs, "test")
            .expect_err("65 legs must be rejected (cap is 64)");
        let msg = err.to_string();
        assert!(
            msg.contains("pid_bus_switch_too_many_legs"),
            "expected too_many_legs, got: {msg}"
        );
    }

    #[test]
    fn assembly_switch_slot_pcr_resolves_via_legs() {
        // PCR points at one of the switch legs — must resolve.
        use crate::config::models::SwitchLeg;
        let mut a = spts_assembly("in-a");
        a.programs[0].streams[0].source = SlotSource::Switch {
            legs: vec![
                SwitchLeg::Pid { input_id: "in-a".into(), source_pid: 0x100 },
                SwitchLeg::Pid { input_id: "in-b".into(), source_pid: 0x100 },
            ],
            initial_input_id: "in-a".into(),
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        a.pcr_source = Some(PcrSource {
            input_id: "in-b".into(),
            pid: 0x100,
        });
        validate_flow_assembly(&a, &["in-a".into(), "in-b".into()], "test")
            .expect("PCR matching a switch leg must resolve");
    }

    /// Helper: build a minimal valid AppConfig with one flow referencing one
    /// top-level input and one top-level output.
    fn make_config_with_rtp(
        input_bind: &str,
        output_dest: &str,
    ) -> AppConfig {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Input 1".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: input_bind.to_string(),
                external_address: None,
                interface_addr: None,
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.outputs.push(OutputConfig::Rtp(RtpOutputConfig {
            active: true,
            group: None,
            id: "out-1".to_string(),
            name: "Out 1".to_string(),
            dest_addr: output_dest.to_string(),
            bind_addr: None,
            interface_addr: None,
            fec_encode: None,
            dscp: 46,
            redundancy: None,
            program_number: None,
            pid_map: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
            egress_pacing: None,
            egress_buffer_ms: None,
            epoch_lock: None,
        }));
        config.flows.push(FlowConfig {
            id: "f1".to_string(),
            name: "Flow 1".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-1".to_string()],
            output_ids: vec!["out-1".to_string()],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        config
    }

    /// Helper: build an AppConfig with a single RTP input (no output) in a flow.
    fn make_config_input_only(input_config: InputConfig) -> AppConfig {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Input 1".to_string(),
            config: input_config,
        });
        config.flows.push(FlowConfig {
            id: "f1".to_string(),
            name: "Flow 1".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-1".to_string()],
            output_ids: vec![],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        config
    }

    fn rtp_input_with_dejitter(ms: Option<u32>) -> InputConfig {
        InputConfig::Rtp(RtpInputConfig {
            bind_addr: "0.0.0.0:5000".to_string(),
            external_address: None,
            interface_addr: None,
            source_addr: None,
            fec_decode: None,
            allowed_sources: None,
            allowed_payload_types: None,
            max_bitrate_mbps: None,
            tr07_mode: None,
            redundancy: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
            program_number: None,
            pid_map: None,
            pid_overrides: None,
            interface_binding: None,
            ingress_delay_ms: None,
            ingress_dejitter_ms: ms,
            ingress_residence_ms: None,
            passthrough_clock: None,
        })
    }

    fn rtp_input_with_buffering(dejitter: Option<u32>, residence: Option<u32>) -> InputConfig {
        let InputConfig::Rtp(mut c) = rtp_input_with_dejitter(dejitter) else {
            unreachable!("helper builds an Rtp input")
        };
        c.ingress_residence_ms = residence;
        InputConfig::Rtp(c)
    }

    // ── per-input ingress_residence_ms ──────────────────────────────────

    #[test]
    fn residence_cap_without_a_setpoint_is_refused() {
        // There is no de-jitter buffer whose residence it could bound, so
        // accepting it would be a silent no-op — the exact trap the move
        // off environment variables exists to close.
        let config = make_config_input_only(rtp_input_with_buffering(None, Some(500)));
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("no effect without ingress_dejitter_ms"), "{err}");
    }

    #[test]
    fn residence_cap_at_or_below_the_setpoint_is_refused() {
        // A cap at or below the setpoint sheds the very buffer the setpoint
        // asks the servo to hold.
        for cap in [10u32, 200, 239] {
            let config = make_config_input_only(rtp_input_with_buffering(Some(200), Some(cap)));
            assert!(
                validate_config(&config).is_err(),
                "residence {cap} must be refused against a 200 ms setpoint"
            );
        }
        // setpoint + 40 exactly is the inclusive floor.
        let config = make_config_input_only(rtp_input_with_buffering(Some(200), Some(240)));
        assert!(validate_config(&config).is_ok(), "the floor itself is legal");
    }

    #[test]
    fn residence_cap_above_the_ceiling_is_refused() {
        let config = make_config_input_only(rtp_input_with_buffering(Some(60), Some(5001)));
        assert!(validate_config(&config).is_err());
        let config = make_config_input_only(rtp_input_with_buffering(Some(60), Some(5000)));
        assert!(validate_config(&config).is_ok(), "5000 is the inclusive ceiling");
    }

    // ── node-wide tuning block ──────────────────────────────────────────

    fn config_with_tuning(tuning: crate::config::models::NodeTuningConfig) -> AppConfig {
        AppConfig {
            tuning: Some(tuning),
            ..Default::default()
        }
    }

    /// `heap_trim_secs` is off, or between ten seconds and an hour.
    #[test]
    fn node_tuning_heap_trim_is_off_or_bounded() {
        for v in [0u64, 10, 60, 3600] {
            let t = crate::config::models::NodeTuningConfig {
                heap_trim_secs: Some(v),
                ..Default::default()
            };
            assert!(validate_config(&config_with_tuning(t)).is_ok(), "{v} is allowed");
        }
        for v in [1u64, 9, 3601] {
            let t = crate::config::models::NodeTuningConfig {
                heap_trim_secs: Some(v),
                ..Default::default()
            };
            let err = validate_config(&config_with_tuning(t)).unwrap_err().to_string();
            assert!(err.contains("heap_trim_secs"), "{v}: {err}");
        }
    }

    /// A flow id that the filesystem would read as a path cannot stand in
    /// for a missing `storage_id`.
    ///
    /// The recorder files under `storage_id`, or the flow id when there is
    /// none, and the directory is `replay_root().join(id)` — so `../x`
    /// escapes the root and `/tmp/x` replaces it. Only what is path-like is
    /// refused: `stadium.cam1` records today and must go on doing so, and
    /// this runs at config load, where a refusal is a node that will not boot.
    #[test]
    fn a_path_like_flow_id_needs_an_explicit_storage_id() {
        let rec = |storage_id: Option<&str>| crate::config::models::RecordingConfig {
            enabled: true,
            storage_id: storage_id.map(str::to_string),
            segment_seconds: 10,
            retention_seconds: 3600,
            max_bytes: 0,
            pre_buffer_seconds: None,
            filmstrip_seconds: None,
        };
        for id in ["../elsewhere", "a/b", "/tmp/x", ".", "..", "c\\d"] {
            let err = validate_recording_config(&rec(None), id).unwrap_err().to_string();
            assert!(err.contains("storage_id"), "{id}: {err}");
            // Named explicitly, the id is checked on its own terms and the
            // flow id no longer matters.
            assert!(validate_recording_config(&rec(Some("archive-1")), id).is_ok(), "{id}");
        }
        for id in ["stadium.cam1", "cam-1", "Flow_2"] {
            assert!(validate_recording_config(&rec(None), id).is_ok(), "{id}");
        }
    }

    #[test]
    fn node_tuning_defaults_are_accepted() {
        assert!(validate_config(&config_with_tuning(Default::default())).is_ok());
    }

    #[test]
    fn node_tuning_setpoint_bounds_match_the_per_input_bounds() {
        for ms in [20u32, 60, 2000] {
            let t = crate::config::models::NodeTuningConfig {
                ingress_dejitter_ms: Some(ms),
                ..Default::default()
            };
            assert!(validate_config(&config_with_tuning(t)).is_ok(), "{ms} in range");
        }
        for ms in [19u32, 2001] {
            let t = crate::config::models::NodeTuningConfig {
                ingress_dejitter_ms: Some(ms),
                ..Default::default()
            };
            assert!(validate_config(&config_with_tuning(t)).is_err(), "{ms} out of range");
        }
    }

    #[test]
    fn node_tuning_residence_floor_follows_the_node_setpoint() {
        // With a node setpoint of 500, the floor is 540 — not the 100 the
        // built-in 60 ms default would imply.
        let t = crate::config::models::NodeTuningConfig {
            ingress_dejitter_ms: Some(500),
            ingress_residence_ms: Some(400),
            ..Default::default()
        };
        let err = validate_config(&config_with_tuning(t)).unwrap_err().to_string();
        assert!(err.contains("540..=5000"), "{err}");

        let t = crate::config::models::NodeTuningConfig {
            ingress_dejitter_ms: Some(500),
            ingress_residence_ms: Some(540),
            ..Default::default()
        };
        assert!(validate_config(&config_with_tuning(t)).is_ok());
    }

    #[test]
    fn node_tuning_residence_without_a_setpoint_uses_the_builtin_default_floor() {
        let t = crate::config::models::NodeTuningConfig {
            ingress_residence_ms: Some(100),
            ..Default::default()
        };
        assert!(
            validate_config(&config_with_tuning(t)).is_ok(),
            "60 (built-in) + 40 = 100 is the floor when no node setpoint is set"
        );
        let t = crate::config::models::NodeTuningConfig {
            ingress_residence_ms: Some(99),
            ..Default::default()
        };
        assert!(validate_config(&config_with_tuning(t)).is_err());
    }

    #[test]
    fn the_tuning_block_round_trips_through_json_without_restating_defaults() {
        // Every field is skip_serializing_if=None, so an untouched block
        // serialises to `{}` rather than writing the defaults back into the
        // operator's config file.
        let t = crate::config::models::NodeTuningConfig::default();
        assert_eq!(serde_json::to_string(&t).unwrap(), "{}");

        // Deliberately exhaustive — no `..Default::default()`. Adding a field
        // to `NodeTuningConfig` must fail here, so whoever adds it decides
        // consciously whether it round-trips and whether it stays off the wire
        // when unset. That is the whole contract this test pins.
        let t = crate::config::models::NodeTuningConfig {
            ingress_dejitter_ms: Some(120),
            ingress_residence_ms: Some(600),
            probe_session_limits: Some(false),
            probe_4k: None,
            media_player_controller: Some(false),
            media_player_pcr_deadlines: None,
            heap_trim_secs: Some(180),
        };
        let json = serde_json::to_string(&t).unwrap();
        assert!(!json.contains("probe_4k"), "an unset field stays off the wire: {json}");
        assert!(
            !json.contains("media_player_pcr_deadlines"),
            "an unset field stays off the wire: {json}"
        );
        assert!(
            json.contains("media_player_controller"),
            "a set field reaches the wire: {json}"
        );
        let back: crate::config::models::NodeTuningConfig =
            serde_json::from_str(&json).unwrap();
        assert_eq!(back, t);

        // And an absent block deserialises cleanly from a config that
        // predates it — every existing config.json on disk.
        let cfg: AppConfig = serde_json::from_str(
            r#"{"version":2,"server":{"listen_addr":"127.0.0.1","listen_port":8080}}"#,
        )
        .expect("a config with no tuning block still loads");
        assert!(cfg.tuning.is_none());
    }

    #[test]
    fn validate_ingress_dejitter_accepts_in_range() {
        for ms in [20u32, 60, 250, 2000] {
            let config = make_config_input_only(rtp_input_with_dejitter(Some(ms)));
            assert!(
                validate_config(&config).is_ok(),
                "ingress_dejitter_ms={ms} should be accepted"
            );
        }
        // None (disabled) is always fine.
        let config = make_config_input_only(rtp_input_with_dejitter(None));
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn validate_ingress_dejitter_rejects_out_of_range() {
        for ms in [0u32, 10, 19, 2001, 100_000] {
            let config = make_config_input_only(rtp_input_with_dejitter(Some(ms)));
            assert!(
                validate_config(&config).is_err(),
                "ingress_dejitter_ms={ms} should be rejected (bound 20..=2000)"
            );
        }
    }

    #[test]
    fn test_valid_rtp_flow() {
        let config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn test_invalid_bind_addr() {
        let config = make_config_input_only(InputConfig::Rtp(RtpInputConfig {
            bind_addr: "not-an-address".to_string(),
            external_address: None,
            interface_addr: None,
            source_addr: None,
            fec_decode: None,
            allowed_sources: None,
            allowed_payload_types: None,
            max_bitrate_mbps: None,
            tr07_mode: None,
            redundancy: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                program_number: None,
                pid_map: None,
                pid_overrides: None,
                interface_binding: None,
                ingress_delay_ms: None,
                ingress_dejitter_ms: None,
                ingress_residence_ms: None,
                passthrough_clock: None,
        }));
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_srt_caller_missing_remote() {
        let config = make_config_input_only(InputConfig::Srt(SrtInputConfig {
            mode: SrtMode::Caller,
            local_addr: Some("0.0.0.0:9000".to_string()),
            external_address: None,
            remote_addr: None,
            latency_ms: 120,
            peer_idle_timeout_secs: 30,
            recv_latency_ms: None,
            peer_latency_ms: None,
            passphrase: None,
            aes_key_len: None,
            crypto_mode: None,
            max_rexmit_bw: None,
            stream_id: None,
            packet_filter: None,
            max_bw: None, input_bw: None, overhead_bw: None,
            enforced_encryption: None, connect_timeout_secs: None,
            flight_flag_size: None, send_buffer_size: None, recv_buffer_size: None,
            ip_tos: None, retransmit_algo: None, send_drop_delay: None,
            loss_max_ttl: None, km_refresh_rate: None, km_pre_announce: None,
            payload_size: None, mss: None, tlpkt_drop: None, ip_ttl: None,
            redundancy: None,
            bonding: None,
            transport_mode: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                program_number: None,
                pid_map: None,
                pid_overrides: None,
                interface_binding: None,
                ingress_delay_ms: None,
                passthrough_clock: None,
        }));
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_srt_rendezvous_with_fec_is_rejected() {
        // Rationale: libsrt 1.5.5 does not negotiate `SRT_CMD_FILTER` in
        // rendezvous mode — both peers reject the handshake with ERROR:FILTER.
        // The config validator must hard-fail so operators don't deploy it.
        let config = make_config_input_only(InputConfig::Srt(SrtInputConfig {
            mode: SrtMode::Rendezvous,
            local_addr: Some("127.0.0.1:9000".to_string()),
            external_address: None,
            remote_addr: Some("127.0.0.1:9001".to_string()),
            latency_ms: 300,
            peer_idle_timeout_secs: 30,
            recv_latency_ms: None,
            peer_latency_ms: None,
            passphrase: None,
            aes_key_len: None,
            crypto_mode: None,
            max_rexmit_bw: None,
            stream_id: None,
            packet_filter: Some("fec,cols:10,rows:5,layout:staircase,arq:onreq".to_string()),
            max_bw: None, input_bw: None, overhead_bw: None,
            enforced_encryption: None, connect_timeout_secs: None,
            flight_flag_size: None, send_buffer_size: None, recv_buffer_size: None,
            ip_tos: None, retransmit_algo: None, send_drop_delay: None,
            loss_max_ttl: None, km_refresh_rate: None, km_pre_announce: None,
            payload_size: None, mss: None, tlpkt_drop: None, ip_ttl: None,
            redundancy: None,
            bonding: None,
            transport_mode: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                program_number: None,
                pid_map: None,
                pid_overrides: None,
                interface_binding: None,
                ingress_delay_ms: None,
                passthrough_clock: None,
        }));
        let err = validate_config(&config).expect_err("rendezvous+FEC must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.to_lowercase().contains("rendezvous"),
            "error should mention rendezvous: {msg}"
        );
    }

    #[test]
    fn test_duplicate_flow_ids() {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Input 1".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "0.0.0.0:5000".to_string(),
                external_address: None,
                interface_addr: None,
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-2".to_string(),
            name: "Input 2".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "0.0.0.0:5001".to_string(),
                external_address: None,
                interface_addr: None,
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.flows.push(FlowConfig {
            id: "same-id".to_string(),
            name: "Flow 1".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-1".to_string()],
            output_ids: vec![],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        config.flows.push(FlowConfig {
            id: "same-id".to_string(),
            name: "Flow 2".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-2".to_string()],
            output_ids: vec![],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_passphrase_length() {
        let config = make_config_input_only(InputConfig::Srt(SrtInputConfig {
            mode: SrtMode::Listener,
            local_addr: Some("0.0.0.0:9000".to_string()),
            external_address: None,
            remote_addr: None,
            latency_ms: 120,
            peer_idle_timeout_secs: 30,
            recv_latency_ms: None,
            peer_latency_ms: None,
            passphrase: Some("short".to_string()),
            aes_key_len: None,
            crypto_mode: None,
            max_rexmit_bw: None,
            stream_id: None,
            packet_filter: None,
            max_bw: None, input_bw: None, overhead_bw: None,
            enforced_encryption: None, connect_timeout_secs: None,
            flight_flag_size: None, send_buffer_size: None, recv_buffer_size: None,
            ip_tos: None, retransmit_algo: None, send_drop_delay: None,
            loss_max_ttl: None, km_refresh_rate: None, km_pre_announce: None,
            payload_size: None, mss: None, tlpkt_drop: None, ip_ttl: None,
            redundancy: None,
            bonding: None,
            transport_mode: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                program_number: None,
                pid_map: None,
                pid_overrides: None,
                interface_binding: None,
                ingress_delay_ms: None,
                passthrough_clock: None,
        }));
        assert!(validate_config(&config).is_err());
    }

    // --- IPv6 address validation tests ---

    #[test]
    fn test_valid_ipv6_unicast_rtp_flow() {
        let config = make_config_with_rtp("[::]:5000", "[::1]:5004");
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn test_valid_ipv4_multicast_rtp_flow() {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Input 1".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "239.1.1.1:5000".to_string(),
                external_address: None,
                interface_addr: Some("192.168.1.100".to_string()),
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.outputs.push(OutputConfig::Rtp(RtpOutputConfig {
            active: true,
            group: None,
            id: "out-1".to_string(),
            name: "Multicast Out".to_string(),
            dest_addr: "239.1.2.1:5004".to_string(),
            bind_addr: None,
            interface_addr: Some("192.168.1.100".to_string()),
            fec_encode: None,
            dscp: 46,
            redundancy: None,
            program_number: None,
            pid_map: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
            egress_pacing: None,
            egress_buffer_ms: None,
            epoch_lock: None,
        }));
        config.flows.push(FlowConfig {
            id: "f1".to_string(),
            name: "IPv4 Multicast".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-1".to_string()],
            output_ids: vec!["out-1".to_string()],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn test_valid_ipv6_multicast_rtp_flow() {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Input 1".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "[ff7e::1]:5000".to_string(),
                external_address: None,
                interface_addr: Some("::1".to_string()),
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.outputs.push(OutputConfig::Rtp(RtpOutputConfig {
            active: true,
            group: None,
            id: "out-1".to_string(),
            name: "IPv6 Mcast Out".to_string(),
            dest_addr: "[ff7e::2]:5004".to_string(),
            bind_addr: None,
            interface_addr: Some("::1".to_string()),
            fec_encode: None,
            dscp: 46,
            redundancy: None,
            program_number: None,
            pid_map: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
            egress_pacing: None,
            egress_buffer_ms: None,
            epoch_lock: None,
        }));
        config.flows.push(FlowConfig {
            id: "f1".to_string(),
            name: "IPv6 Multicast".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-1".to_string()],
            output_ids: vec!["out-1".to_string()],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        assert!(validate_config(&config).is_ok());
    }

    // --- Address family mismatch tests ---

    #[test]
    fn test_rtp_input_mismatched_addr_family() {
        let config = make_config_input_only(InputConfig::Rtp(RtpInputConfig {
            bind_addr: "239.1.1.1:5000".to_string(),         // IPv4
            external_address: None,
            interface_addr: Some("::1".to_string()),          // IPv6 - mismatch!
            source_addr: None,
            fec_decode: None,
            allowed_sources: None,
            allowed_payload_types: None,
            max_bitrate_mbps: None,
            tr07_mode: None,
            redundancy: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                program_number: None,
                pid_map: None,
                pid_overrides: None,
                interface_binding: None,
                ingress_delay_ms: None,
                ingress_dejitter_ms: None,
                ingress_residence_ms: None,
                passthrough_clock: None,
        }));
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_rtp_output_mismatched_dest_bind_family() {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Input 1".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "[::]:5000".to_string(),
                external_address: None,
                interface_addr: None,
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.outputs.push(OutputConfig::Rtp(RtpOutputConfig {
            active: true,
            group: None,
            id: "out-1".to_string(),
            name: "Bad".to_string(),
            dest_addr: "[::1]:5004".to_string(),            // IPv6
            bind_addr: Some("0.0.0.0:0".to_string()),      // IPv4 - mismatch!
            interface_addr: None,
            fec_encode: None,
            dscp: 46,
            redundancy: None,
            program_number: None,
            pid_map: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
            egress_pacing: None,
            egress_buffer_ms: None,
            epoch_lock: None,
        }));
        config.flows.push(FlowConfig {
            id: "f1".to_string(),
            name: "Mismatched".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-1".to_string()],
            output_ids: vec!["out-1".to_string()],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_rtp_output_mismatched_dest_iface_family() {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Input 1".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "0.0.0.0:5000".to_string(),
                external_address: None,
                interface_addr: None,
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.outputs.push(OutputConfig::Rtp(RtpOutputConfig {
            active: true,
            group: None,
            id: "out-1".to_string(),
            name: "Bad".to_string(),
            dest_addr: "239.1.1.1:5004".to_string(),       // IPv4
            bind_addr: None,
            interface_addr: Some("::1".to_string()),        // IPv6 - mismatch!
            fec_encode: None,
            dscp: 46,
            redundancy: None,
            program_number: None,
            pid_map: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
            egress_pacing: None,
            egress_buffer_ms: None,
            epoch_lock: None,
        }));
        config.flows.push(FlowConfig {
            id: "f1".to_string(),
            name: "Mismatched".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-1".to_string()],
            output_ids: vec!["out-1".to_string()],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_rtp_output_invalid_interface_addr() {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Input 1".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "0.0.0.0:5000".to_string(),
                external_address: None,
                interface_addr: None,
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.outputs.push(OutputConfig::Rtp(RtpOutputConfig {
            active: true,
            group: None,
            id: "out-1".to_string(),
            name: "Bad".to_string(),
            dest_addr: "239.1.1.1:5004".to_string(),
            bind_addr: None,
            interface_addr: Some("not-an-ip".to_string()),
            fec_encode: None,
            dscp: 46,
            redundancy: None,
            program_number: None,
            pid_map: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
            egress_pacing: None,
            egress_buffer_ms: None,
            epoch_lock: None,
        }));
        config.flows.push(FlowConfig {
            id: "f1".to_string(),
            name: "Bad iface".to_string(),
            enabled: true,
            media_analysis: true,
            thumbnail: true,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-1".to_string()],
            output_ids: vec!["out-1".to_string()],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        assert!(validate_config(&config).is_err());
    }

    // ─────────────── SMPTE ST 2110 validation tests ───────────────

    fn st2110_30_input(addr: &str) -> St2110AudioInputConfig {
        St2110AudioInputConfig {
            bind_addr: addr.to_string(),
            interface_addr: None,
            source_addr: None,
            redundancy: None,
            sample_rate: 48_000,
            bit_depth: 24,
            channels: 2,
            packet_time_us: 1_000,
            payload_type: 97,
            clock_domain: Some(0),
            allowed_sources: None,
            max_bitrate_mbps: None,
            audio_encode: None,
            transcode: None,
            pid_overrides: None,
            interface_binding: None,
        }
    }

    fn st2110_30_output(id: &str, dest: &str) -> St2110AudioOutputConfig {
        St2110AudioOutputConfig {
            active: true,
            group: None,
            id: id.to_string(),
            name: "Audio out".to_string(),
            dest_addr: dest.to_string(),
            bind_addr: None,
            interface_addr: None,
            redundancy: None,
            sample_rate: 48_000,
            bit_depth: 24,
            channels: 2,
            packet_time_us: 1_000,
            payload_type: 97,
            clock_domain: Some(0),
            dscp: 46,
            ssrc: None,
            transcode: None,
            audio_track_index: None,
            interface_binding: None,
        }
    }

    #[test]
    fn test_st2110_30_valid_audio_input() {
        let cfg = st2110_30_input("239.10.10.1:5004");
        validate_st2110_audio_input(&cfg, St2110Profile::Pcm).expect("valid -30 input");
    }

    #[test]
    fn test_st2110_30_invalid_sample_rate() {
        let mut cfg = st2110_30_input("239.10.10.1:5004");
        cfg.sample_rate = 44_100;
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Pcm).is_err());
    }

    #[test]
    fn test_st2110_30_invalid_bit_depth() {
        let mut cfg = st2110_30_input("239.10.10.1:5004");
        cfg.bit_depth = 32;
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Pcm).is_err());
    }

    #[test]
    fn test_st2110_31_requires_24_bit() {
        let mut cfg = st2110_30_input("239.10.10.1:5004");
        cfg.bit_depth = 16; // valid for -30 but rejected for -31
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Aes3).is_err());
    }

    #[test]
    fn test_st2110_invalid_channel_count() {
        let mut cfg = st2110_30_input("239.10.10.1:5004");
        cfg.channels = 3;
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Pcm).is_err());
    }

    #[test]
    fn test_st2110_invalid_packet_time() {
        let mut cfg = st2110_30_input("239.10.10.1:5004");
        cfg.packet_time_us = 750;
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Pcm).is_err());
    }

    #[test]
    fn test_st2110_payload_type_out_of_range() {
        let mut cfg = st2110_30_input("239.10.10.1:5004");
        cfg.payload_type = 50;
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Pcm).is_err());
    }

    #[test]
    fn test_st2110_clock_domain_out_of_range() {
        let mut cfg = st2110_30_input("239.10.10.1:5004");
        cfg.clock_domain = Some(200);
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Pcm).is_err());
    }

    #[test]
    fn test_st2110_red_blue_legs_collision_rejected() {
        let mut cfg = st2110_30_input("10.0.0.5:5004");
        cfg.redundancy = Some(RedBlueBindConfig {
            addr: "10.0.0.5:5006".to_string(),
            interface_addr: None,
            source_addr: None,
                interface_binding: None,
        });
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Pcm).is_err());
    }

    #[test]
    fn test_st2110_red_blue_address_family_mismatch_rejected() {
        let mut cfg = st2110_30_input("10.0.0.5:5004");
        cfg.redundancy = Some(RedBlueBindConfig {
            addr: "[::1]:5006".to_string(),
            interface_addr: None,
            source_addr: None,
                interface_binding: None,
        });
        assert!(validate_st2110_audio_input(&cfg, St2110Profile::Pcm).is_err());
    }

    #[test]
    fn test_st2110_red_blue_distinct_unicast_ok() {
        let mut cfg = st2110_30_input("10.0.0.5:5004");
        cfg.redundancy = Some(RedBlueBindConfig {
            addr: "10.0.1.5:5006".to_string(),
            interface_addr: None,
            source_addr: None,
                interface_binding: None,
        });
        validate_st2110_audio_input(&cfg, St2110Profile::Pcm).expect("distinct legs");
    }

    #[test]
    fn test_st2110_30_output_valid() {
        let out = st2110_30_output("audio-1", "239.10.10.1:5004");
        validate_st2110_audio_output(&out, St2110Profile::Pcm, None).expect("valid -30 output");
    }

    #[test]
    fn test_st2110_30_output_dscp_out_of_range() {
        let mut out = st2110_30_output("audio-1", "239.10.10.1:5004");
        out.dscp = 64;
        assert!(validate_st2110_audio_output(&out, St2110Profile::Pcm, None).is_err());
    }

    #[test]
    fn test_st2110_40_input_valid() {
        let anc = St2110AncillaryInputConfig {
            bind_addr: "239.10.10.10:5006".to_string(),
            interface_addr: None,
            source_addr: None,
            redundancy: None,
            payload_type: 100,
            clock_domain: Some(0),
            allowed_sources: None,
                interface_binding: None,
        };
        validate_st2110_ancillary_input(&anc).expect("valid -40 input");
    }

    #[test]
    fn test_st2110_40_input_payload_type_out_of_range() {
        let anc = St2110AncillaryInputConfig {
            bind_addr: "239.10.10.10:5006".to_string(),
            interface_addr: None,
            source_addr: None,
            redundancy: None,
            payload_type: 50,
            clock_domain: Some(0),
            allowed_sources: None,
                interface_binding: None,
        };
        assert!(validate_st2110_ancillary_input(&anc).is_err());
    }

    #[test]
    fn test_flow_with_st2110_input_validates() {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-audio".to_string(),
            name: "Audio In".to_string(),
            config: InputConfig::St2110_30(st2110_30_input("239.10.10.1:5004")),
        });
        config.outputs.push(OutputConfig::St2110_30(st2110_30_output(
            "out-1",
            "239.10.10.2:5004",
        )));
        config.flows.push(FlowConfig {
            id: "audio-flow".to_string(),
            name: "Audio".to_string(),
            enabled: true,
            media_analysis: false,
            thumbnail: false,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: Some("group-1".to_string()),
            clock_domain: Some(0),
            input_ids: vec!["in-audio".to_string()],
            output_ids: vec!["out-1".to_string()],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        config.flow_groups.push(FlowGroupConfig {
            id: "group-1".to_string(),
            name: "Group 1".to_string(),
            clock_domain: Some(0),
            flows: vec!["audio-flow".to_string()],
        });
        validate_config(&config).expect("valid ST 2110 flow");
    }

    #[test]
    fn test_flow_group_member_must_exist() {
        let mut config = AppConfig::default();
        config.flow_groups.push(FlowGroupConfig {
            id: "group-1".to_string(),
            name: "Group 1".to_string(),
            clock_domain: Some(0),
            flows: vec!["does-not-exist".to_string()],
        });
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_flow_group_back_reference_must_match() {
        // Flow declares membership in group-1 but is not listed as a member.
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "In 1".to_string(),
            config: InputConfig::St2110_30(st2110_30_input("239.10.10.1:5004")),
        });
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-2".to_string(),
            name: "In 2".to_string(),
            config: InputConfig::St2110_30(st2110_30_input("239.10.10.2:5004")),
        });
        config.flows.push(FlowConfig {
            id: "audio-flow".to_string(),
            name: "Audio".to_string(),
            enabled: true,
            media_analysis: false,
            thumbnail: false,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: Some("group-1".to_string()),
            clock_domain: Some(0),
            input_ids: vec!["in-1".to_string()],
            output_ids: vec![],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        config.flow_groups.push(FlowGroupConfig {
            id: "group-1".to_string(),
            name: "Group 1".to_string(),
            clock_domain: Some(0),
            flows: vec!["something-else".to_string()],
        });
        config.flows.push(FlowConfig {
            id: "something-else".to_string(),
            name: "Other".to_string(),
            enabled: true,
            media_analysis: false,
            thumbnail: false,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: None,
            clock_domain: None,
            input_ids: vec!["in-2".to_string()],
            output_ids: vec![],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_flow_group_round_trip_ok() {
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "In 1".to_string(),
            config: InputConfig::St2110_30(st2110_30_input("239.10.10.1:5004")),
        });
        config.flows.push(FlowConfig {
            id: "audio-flow".to_string(),
            name: "Audio".to_string(),
            enabled: true,
            media_analysis: false,
            thumbnail: false,
            thumbnail_program_number: None,
            thumbnail_interval_secs: None,
            bandwidth_limit: None,
            flow_group_id: Some("group-1".to_string()),
            clock_domain: Some(0),
            input_ids: vec!["in-1".to_string()],
            output_ids: vec![],
            assembly: None,
            content_analysis: None,
                recording: None,
                master_clock: None,
                bandwidth_profile: None,
        });
        config.flow_groups.push(FlowGroupConfig {
            id: "group-1".to_string(),
            name: "Group 1".to_string(),
            clock_domain: Some(0),
            flows: vec!["audio-flow".to_string()],
        });
        validate_config(&config).expect("valid flow-group config");
    }

    /// The manager wire format uses `flow_ids` for the membership list
    /// (matching the manager's REST/DB column name `essences` historically).
    /// The edge accepts both `flow_ids` and `flows` as input via a serde
    /// alias on `FlowGroupConfig.flows` so the WS commands `add_flow_group` /
    /// `update_flow_group` deserialize correctly. Persisted output always
    /// uses the canonical `flows` field.
    #[test]
    fn test_flow_group_accepts_flow_ids_alias() {
        let json = serde_json::json!({
            "id": "main-bundle",
            "name": "Main bundle",
            "clock_domain": 0,
            "flow_ids": ["audio-flow", "anc-flow"]
        });
        let group: FlowGroupConfig = serde_json::from_value(json).expect("flow_ids alias accepted");
        assert_eq!(group.id, "main-bundle");
        assert_eq!(group.flows, vec!["audio-flow".to_string(), "anc-flow".to_string()]);
        // And the canonical field name still works.
        let json2 = serde_json::json!({
            "id": "alt",
            "name": "Alt",
            "flows": ["x"]
        });
        let group2: FlowGroupConfig = serde_json::from_value(json2).expect("flows accepted");
        assert_eq!(group2.flows, vec!["x".to_string()]);
    }

    /// Existing testbed configs (SRT/RTP/RTMP/etc) must continue to deserialize
    /// and validate unchanged after the ST 2110 additions. This is the
    /// regression guard called out in the Phase 1 plan, step 1.
    ///
    /// Some configs in `testbed/configs/` deliberately exercise
    /// feature-gated codecs (e.g. `video-encode-rtmp-hevc-edge.json`
    /// uses `x265`). In the default `cargo test` build — which does
    /// **not** enable `video-encoder-x264` / `-x265` / `-nvenc` —
    /// those fail validation with a "requires Cargo feature" error,
    /// and that's the correct behaviour. Treat that specific error
    /// as a skip, not a test failure.
    #[test]
    fn test_existing_testbed_configs_still_load() {
        use std::fs;
        let testbed_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("testbed")
            .join("configs");
        if !testbed_dir.exists() {
            // Tolerate running outside the monorepo (CI / standalone clones).
            return;
        }
        let mut checked = 0usize;
        let mut skipped_feature_gated = 0usize;
        for entry in fs::read_dir(&testbed_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            // Edge configs only — skip relay configs (`relay.json` +
            // `relay-*.json`: a different schema with no `version`, e.g. the
            // bond-over-relay test relays) and the encrypted secrets file
            // (opaque `v1:` blob, not JSON). No edge config is named `relay*`.
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "secrets.json" || name.starts_with("relay") {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            // Deserialize must succeed unchanged with the new optional fields.
            let cfg: AppConfig = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("deserialize {}: {e}", path.display()));
            // Validation must succeed OR fail only because a referenced
            // codec needs a Cargo feature that wasn't compiled in for
            // this test run. Any other error is a genuine regression.
            match validate_config(&cfg) {
                Ok(()) => checked += 1,
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("requires this edge to be built with the")
                        && msg.contains("Cargo feature")
                    {
                        skipped_feature_gated += 1;
                    } else {
                        panic!("validate {}: {e}", path.display());
                    }
                }
            }
        }
        assert!(
            checked + skipped_feature_gated > 0,
            "no testbed configs were checked"
        );
        assert!(
            checked > 0,
            "every testbed config required an uncompiled codec feature — build with \
             --features video-encoder-x264 to exercise the full matrix"
        );
    }

    // ── audio_encode validation tests ─────────────────────────────────

    fn make_audio_encode(codec: &str) -> crate::config::models::AudioEncodeConfig {
        crate::config::models::AudioEncodeConfig {
            codec: codec.to_string(),
            bitrate_kbps: None,
            sample_rate: None,
            channels: None,
            silent_fallback: false,
            opus_vbr_mode: None,
            opus_fec: false,
            opus_dtx: false,
            opus_frame_duration_ms: None,
             source_audio_pid: None,
             ts_signalling: None,
        }
    }

    #[test]
    fn validate_audio_encode_accepts_aac_lc_for_rtmp() {
        let enc = make_audio_encode("aac_lc");
        assert!(validate_audio_encode(&enc, &["aac_lc", "he_aac_v1", "he_aac_v2"], "test").is_ok());
    }

    #[test]
    fn validate_audio_encode_rejects_source_audio_pid_out_of_range() {
        // PAT (0x0000) — reserved.
        let mut enc = make_audio_encode("aac_lc");
        enc.source_audio_pid = Some(0x0000);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
        // System reserved (0x0001..=0x000F).
        enc.source_audio_pid = Some(0x000F);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
        // NULL PID.
        enc.source_audio_pid = Some(0x1FFF);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
        // Valid PID accepted.
        enc.source_audio_pid = Some(0x0101);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok());
        // None (unset) accepted.
        enc.source_audio_pid = None;
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok());
    }

    /// A channel count no AAC encoder mode exists for is refused, from
    /// `audio_encode.channels` and from a `transcode` block's (which the
    /// encoder opens at). Both used to pass and leave the output with no
    /// audio and a Critical event at its first frame.
    #[test]
    fn an_aac_layout_the_encoder_has_no_mode_for_is_refused() {
        let mut enc: AudioEncodeConfig = serde_json::from_value(serde_json::json!({ "codec": "aac_lc", "channels": 7 })).unwrap();
        let err = validate_audio_encode(&enc, &["aac_lc"], "test").unwrap_err().to_string();
        assert!(err.contains("channels 7 has no aac_lc encoder mode") && err.contains("use 6 or 8"), "{err}");
        for ch in [1u8, 2, 6, 8] {
            enc.channels = Some(ch);
            assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok(), "{ch} channels");
        }
        let tj = |ch: u8| -> crate::engine::audio_transcode::TranscodeJson {
            serde_json::from_value(serde_json::json!({ "channels": ch })).unwrap()
        };
        enc.channels = None;
        let err = validate_transcode_aac_layout(Some(&enc), &tj(7), "RTMP output 'o' transcode").unwrap_err().to_string();
        assert!(err.starts_with("RTMP output 'o' transcode.channels 7 has no aac_lc encoder mode"), "{err}");
        assert!(validate_transcode_aac_layout(Some(&enc), &tj(12), "t").is_err());
        assert!(validate_transcode_aac_layout(Some(&enc), &tj(8), "t").is_ok());
        enc.codec = "he_aac_v2".into();
        assert!(validate_transcode_aac_layout(Some(&enc), &tj(6), "t").is_err());
        assert!(validate_transcode_aac_layout(Some(&enc), &tj(2), "t").is_ok());
        enc.codec = "opus".into();
        assert!(validate_transcode_aac_layout(Some(&enc), &tj(7), "t").is_ok(), "not an AAC encoder");
        assert!(validate_transcode_aac_layout(None, &tj(7), "t").is_ok());
        // Through the whole output.
        let output: crate::config::models::OutputConfig = serde_json::from_value(serde_json::json!({
            "type": "rtmp", "id": "o", "name": "o", "dest_url": "rtmp://127.0.0.1/live", "stream_key": "k",
            "audio_encode": { "codec": "aac_lc" }, "transcode": { "channels": 7 }
        }))
        .unwrap();
        let err = validate_output(&output).unwrap_err().to_string();
        assert!(err.contains("transcode.channels 7 has no aac_lc encoder mode"), "{err}");
    }

    #[test]
    fn validate_audio_encode_ts_signalling_only_for_ac3() {
        use crate::config::models::TsAudioSignalling;
        let mut enc = make_audio_encode("ac3");
        for v in [TsAudioSignalling::Auto, TsAudioSignalling::Dvb, TsAudioSignalling::Atsc] {
            enc.ts_signalling = Some(v);
            assert!(validate_audio_encode(&enc, &["ac3"], "test").is_ok());
        }
        let mut enc = make_audio_encode("mp2");
        enc.ts_signalling = Some(TsAudioSignalling::Dvb);
        let err = validate_audio_encode(&enc, &["mp2"], "test").unwrap_err().to_string();
        assert!(err.contains("ts_signalling"), "{err}");
        // Where no TS replacer runs, even an AC-3 value is refused.
        let mut enc = make_audio_encode("ac3");
        enc.ts_signalling = Some(TsAudioSignalling::Atsc);
        assert!(reject_ts_signalling(&enc, "HLS output 'h'", "x").is_err());
        enc.ts_signalling = None;
        assert!(reject_ts_signalling(&enc, "HLS output 'h'", "x").is_ok());
        // Serde: lowercase values; anything else is refused at parse time.
        let parsed: crate::config::models::AudioEncodeConfig =
            serde_json::from_value(serde_json::json!({"codec": "ac3", "ts_signalling": "dvb"}))
                .unwrap();
        assert_eq!(parsed.ts_signalling, Some(TsAudioSignalling::Dvb));
        assert!(serde_json::from_value::<crate::config::models::AudioEncodeConfig>(
            serde_json::json!({"codec": "ac3", "ts_signalling": "isdb"})
        )
        .is_err());
        // Unset stays unset on the wire.
        let v = serde_json::to_value(make_audio_encode("ac3")).unwrap();
        assert!(v.get("ts_signalling").is_none());
    }

    /// The PCM inputs that accept `audio_encode` build their TS with the
    /// shared muxer, so `ts_signalling` there would be saved and do
    /// nothing: SDI, MXL audio and ST 2110-31 refuse it (ST 2110-30 and
    /// `rtp_audio` already did). ST 2110-31 takes only `s302m`, whose
    /// early return in `validate_audio_encode` used to skip the AC-3 check
    /// — so an s302m block with `ts_signalling` is refused on any output
    /// too.
    #[test]
    fn ts_signalling_is_refused_on_the_muxer_built_pcm_inputs() {
        use crate::config::models::TsAudioSignalling;
        let ac3 = |v| {
            let mut e = make_audio_encode("ac3");
            e.ts_signalling = Some(v);
            e
        };

        let mut sdi = sdi_config("uyvy422", "x264", None, None);
        sdi.audio_encode = Some(ac3(TsAudioSignalling::Dvb));
        let e = super::validate_sdi_input(&sdi).unwrap_err().to_string();
        assert!(e.contains("ts_signalling") && e.contains("SDI"), "{e}");

        let mut mxl: crate::config::models::MxlAudioInputConfig =
            serde_json::from_value(serde_json::json!({
                "domain_path": "/dev/shm/mxl",
                "flow_name": "audio-1",
                "clock_domain": 0,
            }))
            .unwrap();
        super::validate_mxl_audio_input(&mxl).expect("the fixture is valid");
        mxl.audio_encode = Some(ac3(TsAudioSignalling::Atsc));
        let e = super::validate_mxl_audio_input(&mxl).unwrap_err().to_string();
        assert!(e.contains("ts_signalling") && e.contains("MXL"), "{e}");

        let mut aes3 = st2110_30_input("239.10.10.1:5004");
        let mut s302m = make_audio_encode("s302m");
        aes3.audio_encode = Some(s302m.clone());
        validate_st2110_audio_input(&aes3, St2110Profile::Aes3).expect("s302m on -31");
        s302m.ts_signalling = Some(TsAudioSignalling::Dvb);
        aes3.audio_encode = Some(s302m.clone());
        let e = validate_st2110_audio_input(&aes3, St2110Profile::Aes3)
            .unwrap_err()
            .to_string();
        assert!(e.contains("ts_signalling"), "{e}");
        // The s302m early return no longer hides it anywhere.
        let e = validate_audio_encode(&s302m, &["s302m"], "test").unwrap_err().to_string();
        assert!(e.contains("ts_signalling"), "{e}");
    }

    #[test]
    fn validate_audio_encode_rejects_opus_on_rtmp() {
        let enc = make_audio_encode("opus");
        let err = validate_audio_encode(&enc, &["aac_lc", "he_aac_v1", "he_aac_v2"], "RTMP test")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not allowed"), "got: {err}");
    }

    #[test]
    fn validate_audio_encode_rejects_aac_on_webrtc() {
        let enc = make_audio_encode("aac_lc");
        let err = validate_audio_encode(&enc, &["opus"], "WebRTC test")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not allowed"), "got: {err}");
    }

    #[test]
    fn validate_audio_encode_rejects_unknown_codec() {
        let enc = make_audio_encode("flac");
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
    }

    #[test]
    fn validate_audio_encode_bitrate_bounds() {
        let mut enc = make_audio_encode("aac_lc");
        enc.bitrate_kbps = Some(8); // too low
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
        enc.bitrate_kbps = Some(1024); // too high
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
        enc.bitrate_kbps = Some(128); // just right
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok());
        enc.bitrate_kbps = Some(16); // edge low
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok());
        enc.bitrate_kbps = Some(512); // edge high
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok());
    }

    #[test]
    fn validate_audio_encode_sample_rate_whitelist() {
        let mut enc = make_audio_encode("aac_lc");
        for sr in [8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000] {
            enc.sample_rate = Some(sr);
            assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok(), "{sr}");
        }
        enc.sample_rate = Some(96_000);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
        enc.sample_rate = Some(11_025);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
    }

    #[test]
    fn validate_audio_encode_channels_per_codec() {
        // AAC-LC: 1-8 channels (fdk-aac supports up to 7.1)
        let mut enc = make_audio_encode("aac_lc");
        enc.channels = Some(1);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok());
        enc.channels = Some(2);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok());
        enc.channels = Some(6);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok(), "AAC-LC should allow 5.1");
        enc.channels = Some(8);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_ok(), "AAC-LC should allow 7.1");
        enc.channels = Some(0);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());
        enc.channels = Some(9);
        assert!(validate_audio_encode(&enc, &["aac_lc"], "test").is_err());

        // HE-AAC v1: 1-2 channels only
        let mut enc_he = make_audio_encode("he_aac_v1");
        enc_he.channels = Some(2);
        assert!(validate_audio_encode(&enc_he, &["he_aac_v1"], "test").is_ok());
        enc_he.channels = Some(6);
        assert!(validate_audio_encode(&enc_he, &["he_aac_v1"], "test").is_err(), "HE-AAC v1 max 2ch");

        // AC-3: up to 6 channels (5.1)
        let mut enc_ac3 = make_audio_encode("ac3");
        enc_ac3.channels = Some(6);
        assert!(validate_audio_encode(&enc_ac3, &["ac3"], "test").is_ok(), "AC-3 should allow 5.1");
        enc_ac3.channels = Some(8);
        assert!(validate_audio_encode(&enc_ac3, &["ac3"], "test").is_err(), "AC-3 max 6ch");
    }

    #[test]
    fn audio_encode_silent_fallback_round_trips() {
        // Explicit true survives a JSON round-trip and is honoured by validation.
        let json = r#"{"codec":"aac_lc","silent_fallback":true}"#;
        let parsed: crate::config::models::AudioEncodeConfig = serde_json::from_str(json).unwrap();
        assert!(parsed.silent_fallback);
        assert!(validate_audio_encode(&parsed, &["aac_lc"], "test").is_ok());

        // Absent field defaults to false via `#[serde(default)]`.
        let json = r#"{"codec":"aac_lc"}"#;
        let parsed: crate::config::models::AudioEncodeConfig = serde_json::from_str(json).unwrap();
        assert!(!parsed.silent_fallback);

        // `skip_serializing_if` hides the default — keeps existing configs
        // byte-identical when the operator never touched this field.
        let emitted = serde_json::to_string(&parsed).unwrap();
        assert!(
            !emitted.contains("silent_fallback"),
            "default-false must not serialise, got: {emitted}"
        );
    }

    #[test]
    fn validate_output_rtmp_with_audio_encode() {
        use crate::config::models::{AudioEncodeConfig, OutputConfig, RtmpOutputConfig};
        let make = |codec: &str| OutputConfig::Rtmp(RtmpOutputConfig {
            active: true,
            group: None,
            id: "rtmp1".into(),
            name: "rtmp 1".into(),
            dest_url: "rtmp://example.com/app".into(),
            stream_key: "abc".into(),
            reconnect_delay_secs: 5,
            max_reconnect_attempts: None,
            program_number: None,
            audio_encode: Some(AudioEncodeConfig {
                codec: codec.into(),
                bitrate_kbps: None,
                sample_rate: None,
                channels: None,
                silent_fallback: false,
                opus_vbr_mode: None,
                opus_fec: false,
                opus_dtx: false,
                opus_frame_duration_ms: None,
                 source_audio_pid: None,
                 ts_signalling: None,
            }),
            transcode: None,
            video_encode: None,
            pid_overrides: None,
        });
        assert!(validate_output(&make("aac_lc")).is_ok());
        assert!(validate_output(&make("he_aac_v1")).is_ok());
        // Opus must fail on RTMP.
        assert!(validate_output(&make("opus")).is_err());
        // MP2 must fail on RTMP (only HLS gets MP2/AC3).
        assert!(validate_output(&make("mp2")).is_err());
    }

    #[test]
    fn validate_output_hls_audio_encode_includes_mp2_ac3() {
        use crate::config::models::{AudioEncodeConfig, HlsOutputConfig, OutputConfig};
        let make = |codec: &str| OutputConfig::Hls(HlsOutputConfig {
            active: true,
            group: None,
            id: "hls1".into(),
            name: "hls 1".into(),
            // http:// — the uploader has no TLS; https:// is rejected (see
            // validate_output_hls_rejects_https_ingest).
            ingest_url: "http://example.com/hls".into(),
            segment_duration_secs: 2.0,
            auth_token: None,
            max_segments: 5,
            program_number: None,
            pid_map: None,
            audio_encode: Some(AudioEncodeConfig {
                codec: codec.into(),
                bitrate_kbps: None,
                sample_rate: None,
                channels: None,
                silent_fallback: false,
                opus_vbr_mode: None,
                opus_fec: false,
                opus_dtx: false,
                opus_frame_duration_ms: None,
                 source_audio_pid: None,
                 ts_signalling: None,
            }),
            transcode: None,
        });
        assert!(validate_output(&make("aac_lc")).is_ok());
        assert!(validate_output(&make("mp2")).is_ok());
        assert!(validate_output(&make("ac3")).is_ok());
        assert!(validate_output(&make("opus")).is_err());
    }

    #[test]
    fn validate_output_hls_rejects_crlf_in_ingest_url() {
        use crate::config::models::{HlsOutputConfig, OutputConfig};
        let make = |url: &str| OutputConfig::Hls(HlsOutputConfig {
            active: true,
            group: None,
            id: "hls1".into(),
            name: "hls 1".into(),
            ingest_url: url.into(),
            segment_duration_secs: 2.0,
            auth_token: None,
            max_segments: 5,
            program_number: None,
            pid_map: None,
            audio_encode: None,
            transcode: None,
        });
        assert!(validate_output(&make("http://example.com/hls")).is_ok());
        let err = validate_output(&make("http://example.com/hls\r\nX-Injected: 1"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("ASCII control"), "unexpected error: {err}");
        assert!(
            validate_output(&make("http://example.com/hls\nfoo")).is_err()
        );
        assert!(
            validate_output(&make("http://example.com/hls\0null")).is_err()
        );
    }

    #[test]
    fn validate_output_hls_accepts_both_schemes_without_bricking() {
        use crate::config::models::{HlsOutputConfig, OutputConfig};
        let make = |url: &str| OutputConfig::Hls(HlsOutputConfig {
            active: true,
            group: None,
            id: "hls1".into(),
            name: "hls 1".into(),
            ingest_url: url.into(),
            segment_duration_secs: 2.0,
            auth_token: Some("s3cr3t".into()),
            max_segments: 5,
            program_number: None,
            pid_map: None,
            audio_encode: None,
            transcode: None,
        });
        // Both schemes VALIDATE (rejecting https:// here would fail the whole
        // config load). The uploader refuses https:// at runtime instead, so
        // the token is never sent in cleartext — see engine::output_hls.
        assert!(validate_output(&make("http://example.com/hls")).is_ok());
        assert!(validate_output(&make("https://example.com/hls")).is_ok());
    }

    #[test]
    fn validate_output_hls_accepts_ipv6_ingest_url() {
        use crate::config::models::{HlsOutputConfig, OutputConfig};
        let make = |url: &str| OutputConfig::Hls(HlsOutputConfig {
            active: true,
            group: None,
            id: "hls1".into(),
            name: "hls 1".into(),
            ingest_url: url.into(),
            segment_duration_secs: 2.0,
            auth_token: None,
            max_segments: 5,
            program_number: None,
            pid_map: None,
            audio_encode: None,
            transcode: None,
        });
        // IPv6 literal host parsing — scheme is http:// because the HLS
        // uploader has no TLS (https:// is rejected; see the dedicated test).
        assert!(validate_output(&make("http://[::1]:8080/hls")).is_ok());
        assert!(validate_output(&make("http://[2001:db8::1]/hls")).is_ok());
        assert!(validate_output(&make("http://[2001:db8::1]:8443/hls/seg.ts?token=abc")).is_ok());
    }

    #[test]
    fn validate_output_hls_rejects_malformed_url() {
        use crate::config::models::{HlsOutputConfig, OutputConfig};
        let make = |url: &str| OutputConfig::Hls(HlsOutputConfig {
            active: true,
            group: None,
            id: "hls1".into(),
            name: "hls 1".into(),
            ingest_url: url.into(),
            segment_duration_secs: 2.0,
            auth_token: None,
            max_segments: 5,
            program_number: None,
            pid_map: None,
            audio_encode: None,
            transcode: None,
        });
        let err = validate_output(&make("http://[::1/hls")).unwrap_err().to_string();
        assert!(err.contains("malformed"), "unexpected error: {err}");
    }

    #[test]
    fn validate_output_rtmp_accepts_ipv6_dest_url() {
        use crate::config::models::{OutputConfig, RtmpOutputConfig};
        let make = |url: &str| OutputConfig::Rtmp(RtmpOutputConfig {
            active: true,
            group: None,
            id: "rtmp1".into(),
            name: "rtmp 1".into(),
            dest_url: url.into(),
            stream_key: "abc".into(),
            reconnect_delay_secs: 5,
            max_reconnect_attempts: None,
            program_number: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
            pid_overrides: None,
        });
        assert!(validate_output(&make("rtmp://[::1]:1935/live")).is_ok());
        assert!(validate_output(&make("rtmps://[2001:db8::1]/app")).is_ok());
        let err = validate_output(&make("rtmp://[::1/live")).unwrap_err().to_string();
        assert!(err.contains("malformed"), "unexpected error: {err}");
    }

    #[test]
    fn validate_output_hls_rejects_crlf_in_auth_token() {
        use crate::config::models::{HlsOutputConfig, OutputConfig};
        let make = |token: &str| OutputConfig::Hls(HlsOutputConfig {
            active: true,
            group: None,
            id: "hls1".into(),
            name: "hls 1".into(),
            ingest_url: "http://example.com/hls".into(),
            segment_duration_secs: 2.0,
            auth_token: Some(token.into()),
            max_segments: 5,
            program_number: None,
            pid_map: None,
            audio_encode: None,
            transcode: None,
        });
        assert!(validate_output(&make("abc123DEF")).is_ok());
        let err = validate_output(&make("Bearer xxx\r\nX-Injected: 1"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("control or whitespace"),
            "unexpected error: {err}"
        );
        assert!(validate_output(&make("has space")).is_err());
        assert!(validate_output(&make("tab\there")).is_err());
    }

    #[test]
    fn validate_output_webrtc_audio_encode_only_opus() {
        use crate::config::models::{
            AudioEncodeConfig, OutputConfig, WebrtcOutputConfig, WebrtcOutputMode,
        };
        let make = |codec: &str, video_only: bool| OutputConfig::Webrtc(WebrtcOutputConfig {
            webrtc_compatible: false,
            active: true,
            group: None,
            id: "wrtc1".into(),
            name: "wrtc 1".into(),
            mode: WebrtcOutputMode::WhepServer,
            whip_url: None,
            bearer_token: None,
            accept_self_signed_cert: None,
            cert_fingerprint: None,
            max_viewers: Some(10),
            public_ip: None,
            video_only,
            program_number: None,
            audio_encode: Some(AudioEncodeConfig {
                codec: codec.into(),
                bitrate_kbps: None,
                sample_rate: None,
                channels: None,
                silent_fallback: false,
                opus_vbr_mode: None,
                opus_fec: false,
                opus_dtx: false,
                opus_frame_duration_ms: None,
                 source_audio_pid: None,
                 ts_signalling: None,
            }),
            transcode: None,
            video_encode: None,
            pid_overrides: None,
        });
        // Opus + audio MID negotiated → OK.
        assert!(validate_output(&make("opus", false)).is_ok());
        // Opus + video_only=true → must reject (no audio MID).
        let err = validate_output(&make("opus", true)).unwrap_err().to_string();
        assert!(err.contains("video_only=false"), "got: {err}");
        // AAC on WebRTC → must reject.
        assert!(validate_output(&make("aac_lc", false)).is_err());
    }

    #[test]
    fn webrtc_safe_video_encode_forces_browser_safe_settings() {
        use crate::config::models::{webrtc_safe_video_encode, VideoEncodeConfig};

        // No existing video_encode → synthesise an H.264-auto browser-safe
        // re-encode (zero B-frames, 8-bit 4:2:0, zerolatency).
        let synth = webrtc_safe_video_encode(None);
        assert_eq!(synth.codec, "h264_auto");
        assert_eq!(synth.bframes, Some(0), "B-frames must be pinned off");
        assert_eq!(synth.chroma.as_deref(), Some("yuv420p"));
        assert_eq!(synth.bit_depth, Some(8));
        assert_eq!(synth.tune.as_deref(), Some("zerolatency"));

        // Explicit HEVC + 10-bit 4:2:2 High → codec forced to H.264, profile
        // downgraded to main, chroma/depth pinned, B-frames off; operator
        // dimensions/bitrate preserved.
        let hevc = VideoEncodeConfig {
            codec: "x265".into(),
            profile: Some("high422".into()),
            chroma: Some("yuv422p".into()),
            bit_depth: Some(10),
            bframes: Some(3),
            bitrate_kbps: Some(6000),
            width: Some(1920),
            height: Some(1080),
            source_video_pid: None,
            fps_num: None,
            fps_den: None,
            gop_size: None,
            preset: None,
            rate_control: None,
            crf: None,
            max_bitrate_kbps: None,
            refs: None,
            level: None,
            tune: None,
            color_primaries: None,
            color_transfer: None,
            color_matrix: None,
            color_range: None,
            hw_decode: None,
            scan: None,
        };
        let safe = webrtc_safe_video_encode(Some(&hevc));
        assert_eq!(safe.codec, "h264_auto", "HEVC must be replaced with H.264");
        assert_eq!(safe.bframes, Some(0));
        assert_eq!(safe.chroma.as_deref(), Some("yuv420p"));
        assert_eq!(safe.bit_depth, Some(8));
        assert_eq!(safe.profile.as_deref(), Some("main"), "high422 → main");
        assert_eq!(safe.bitrate_kbps, Some(6000), "operator bitrate preserved");
        assert_eq!(safe.width, Some(1920), "operator width preserved");

        // Already-H.264 High source: codec + profile preserved, B-frames
        // still forced off (High-without-B is WebRTC-valid, so no needless
        // downgrade to baseline).
        let mut h264 = webrtc_safe_video_encode(None);
        h264.codec = "x264".into();
        h264.profile = Some("high".into());
        h264.bframes = Some(2);
        let safe2 = webrtc_safe_video_encode(Some(&h264));
        assert_eq!(safe2.codec, "x264");
        assert_eq!(safe2.profile.as_deref(), Some("high"));
        assert_eq!(safe2.bframes, Some(0));
    }

    #[test]
    fn video_encode_scan_is_validated() {
        use crate::config::models::{VideoEncodeConfig, VideoScan};
        let ve = |v: serde_json::Value| -> VideoEncodeConfig { serde_json::from_value(v).unwrap() };
        // Wire shape: absent = auto, and absent stays absent on the way out.
        let plain = ve(serde_json::json!({ "codec": "h264_auto" }));
        assert_eq!(plain.scan, None);
        assert!(serde_json::to_value(&plain).unwrap().get("scan").is_none());
        for (s, v) in [("auto", VideoScan::Auto), ("progressive", VideoScan::Progressive), ("interlaced", VideoScan::Interlaced)] {
            assert_eq!(ve(serde_json::json!({ "codec": "h264_auto", "scan": s })).scan, Some(v));
        }
        assert!(serde_json::from_value::<VideoEncodeConfig>(
            serde_json::json!({ "codec": "h264_auto", "scan": "bob" })
        )
        .is_err());

        let interlaced = |codec: &str| ve(serde_json::json!({ "codec": codec, "scan": "interlaced" }));
        // `h264_auto` itself needs an H.264 encoder in the build; the scan
        // rules below are checked where it has one.
        let auto_ok = validate_video_encode(&plain, "ctx").is_ok();
        let hevc_ok = validate_video_encode(&ve(serde_json::json!({ "codec": "hevc_auto" })), "ctx").is_ok();
        assert_eq!(validate_video_encode(&interlaced("h264_auto"), "ctx").is_ok(), auto_ok);
        assert_eq!(validate_video_encode(&interlaced("auto"), "ctx").is_ok(), auto_ok);
        let err = validate_video_encode(&interlaced("hevc_auto"), "ctx").unwrap_err().to_string();
        if hevc_ok {
            assert!(err.contains("H.264 only"), "{err}");
        }
        // Every build refuses these; with the backend compiled in, the
        // refusal is the scan one.
        for codec in ["h264_vaapi", "h264_rkmpp", "x265"] {
            assert!(validate_video_encode(&interlaced(codec), "ctx").is_err(), "{codec}");
        }
        #[cfg(feature = "video-encoder-x265")]
        assert!(validate_video_encode(&interlaced("x265"), "ctx")
            .unwrap_err()
            .to_string()
            .contains("H.264 only"));
        #[cfg(feature = "video-encoder-vaapi")]
        assert!(validate_video_encode(&interlaced("h264_vaapi"), "ctx")
            .unwrap_err()
            .to_string()
            .contains("codes fields"));
        // Progressive and auto are fine on HEVC.
        for s in ["auto", "progressive"] {
            assert_eq!(
                validate_video_encode(&ve(serde_json::json!({ "codec": "hevc_auto", "scan": s })), "ctx").is_ok(),
                hevc_ok
            );
        }
        // A 4:2:0 field needs whole chroma rows: height % 4.
        let tall = ve(serde_json::json!({ "codec": "h264_auto", "scan": "interlaced", "height": 578 }));
        let err = validate_video_encode(&tall, "ctx").unwrap_err().to_string();
        if auto_ok {
            assert!(err.contains("divisible by 4"), "{err}");
        }
        assert_eq!(
            validate_video_encode(
                &ve(serde_json::json!({ "codec": "h264_auto", "scan": "interlaced", "height": 576 })),
                "ctx"
            )
            .is_ok(),
            auto_ok
        );
        assert_eq!(
            validate_video_encode(
                &ve(serde_json::json!({ "codec": "h264_auto", "scan": "progressive", "height": 578 })),
                "ctx"
            )
            .is_ok(),
            auto_ok
        );

        // Raw-frame ingest has no field order to follow.
        assert!(refuse_interlaced_raw_ingest(&interlaced("h264_auto"), "ST 2110-20 input").is_err());
        assert!(refuse_interlaced_raw_ingest(&plain, "ST 2110-20 input").is_ok());
        // Browsers display progressive; the webrtc-safe re-encode pins it.
        let err = validate_webrtc_compatible(true, Some(&interlaced("h264_auto")), "SRT output 'x'")
            .unwrap_err()
            .to_string();
        assert!(err.contains("WebRTC"), "{err}");
        assert_eq!(
            crate::config::models::webrtc_safe_video_encode(Some(&plain)).scan,
            Some(VideoScan::Progressive)
        );
        assert_eq!(
            crate::config::models::webrtc_safe_video_encode(None).scan,
            Some(VideoScan::Progressive)
        );
    }

    #[test]
    fn validate_webrtc_compatible_gating() {
        // Disabled → always Ok regardless of codec (no re-encode synthesised).
        let mut ve = crate::config::models::webrtc_safe_video_encode(None);
        ve.codec = "x265".into();
        assert!(validate_webrtc_compatible(false, Some(&ve), "test").is_ok());
        // Enabled + explicit HEVC → reject with a clear message before any
        // backend check (rebuilding wouldn't help — browsers can't decode HEVC).
        let err = validate_webrtc_compatible(true, Some(&ve), "test")
            .unwrap_err()
            .to_string();
        assert!(err.contains("HEVC"), "got: {err}");
    }

    #[test]
    fn validate_output_webrtc_video_encode_rejects_hevc() {
        // WebRTC browsers don't decode HEVC; the validator must reject
        // H.265-targeting encoders so operators get a clear error at
        // save time rather than a silently-broken viewer.
        use crate::config::models::{
            OutputConfig, VideoEncodeConfig, WebrtcOutputConfig, WebrtcOutputMode,
        };
        let make = |codec: &str| OutputConfig::Webrtc(WebrtcOutputConfig {
            webrtc_compatible: false,
            active: true,
            group: None,
            id: "wrtc1".into(),
            name: "wrtc 1".into(),
            mode: WebrtcOutputMode::WhepServer,
            whip_url: None,
            bearer_token: None,
            accept_self_signed_cert: None,
            cert_fingerprint: None,
            max_viewers: Some(10),
            public_ip: None,
            video_only: false,
            program_number: None,
            audio_encode: None,
            transcode: None,
            video_encode: Some(VideoEncodeConfig {
                codec: codec.into(),
                width: None,
                height: None,
                fps_num: None,
                fps_den: None,
                bitrate_kbps: Some(4000),
                gop_size: None,
                preset: None,
                profile: None,
                chroma: None,
                bit_depth: None,
                rate_control: None,
                crf: None,
                max_bitrate_kbps: None,
                bframes: None,
                refs: None,
                level: None,
                tune: None,
                color_primaries: None,
                color_transfer: None,
                color_matrix: None,
                color_range: None,
                hw_decode: None,
                scan: None,
                 source_video_pid: None,
            }),
            pid_overrides: None,
        });
        // H.264 backends are accepted only when the feature is compiled
        // in; on the default build this still passes through `validate_video_encode`
        // cleanly when the backend matches the compile-time features.
        // The HEVC rejection is purely a WebRTC rule, so we can exercise
        // it regardless of which backend features are enabled — the HEVC
        // rule triggers before backend-feature validation.
        let err = validate_output(&make("x265")).unwrap_err().to_string();
        assert!(
            err.contains("WebRTC browsers only decode H.264"),
            "expected HEVC rejection, got: {err}"
        );
        let err = validate_output(&make("hevc_nvenc")).unwrap_err().to_string();
        assert!(
            err.contains("WebRTC browsers only decode H.264"),
            "expected HEVC rejection, got: {err}"
        );
        let err = validate_output(&make("hevc_qsv")).unwrap_err().to_string();
        assert!(
            err.contains("WebRTC browsers only decode H.264"),
            "expected HEVC rejection, got: {err}"
        );
    }

    #[test]
    fn validate_output_webrtc_cert_fingerprint_format() {
        use crate::config::models::{OutputConfig, WebrtcOutputConfig, WebrtcOutputMode};
        let make = |fp: Option<String>| OutputConfig::Webrtc(WebrtcOutputConfig {
            webrtc_compatible: false,
            active: true,
            group: None,
            id: "wrtc1".into(),
            name: "wrtc 1".into(),
            mode: WebrtcOutputMode::WhipClient,
            whip_url: Some("https://example.com/whip".into()),
            bearer_token: None,
            accept_self_signed_cert: Some(false),
            cert_fingerprint: fp,
            max_viewers: None,
            public_ip: None,
            video_only: true,
            program_number: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
            pid_overrides: None,
        });
        // Valid colon-separated 32-byte hex.
        let valid_fp = "ab:cd:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab".to_string();
        assert!(validate_output(&make(Some(valid_fp))).is_ok());
        // Bare hex form should also be accepted.
        let valid_bare = "abcd012345678 9abcdef0123456789abcdef0123456789abcdef0123456789ab".to_string();
        assert!(validate_output(&make(Some(valid_bare))).is_ok());
        // Wrong length → reject.
        assert!(validate_output(&make(Some("ab:cd:ef".into()))).is_err());
        // Non-hex → reject.
        assert!(
            validate_output(&make(Some("zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz:zz".into()))).is_err()
        );
        // None → OK (field is optional).
        assert!(validate_output(&make(None)).is_ok());
    }

    #[test]
    fn validate_video_encode_rejects_odd_dimensions() {
        use crate::config::models::VideoEncodeConfig;
        let make = |w: Option<u32>, h: Option<u32>| VideoEncodeConfig {
            codec: "x264".into(),
            width: w,
            height: h,
            fps_num: None,
            fps_den: None,
            bitrate_kbps: Some(4000),
            gop_size: None,
            preset: None,
            profile: None,
            chroma: None,
            bit_depth: None,
            rate_control: None,
            crf: None,
            max_bitrate_kbps: None,
            bframes: None,
            refs: None,
            level: None,
            tune: None,
            color_primaries: None,
            color_transfer: None,
            color_matrix: None,
            color_range: None,
            hw_decode: None,
            scan: None,
             source_video_pid: None,
        };
        // Odd dimensions must be rejected in EVERY build. With x264 compiled
        // the parity check is reached and surfaces the specific "must be even"
        // message; on a default build (no x264) the earlier backend-feature
        // gate rejects first — still an error, which is all the config layer
        // needs. Mirrors the feature-gating pattern in
        // validate_video_encode_rejects_source_video_pid_out_of_range.
        for (w, h) in [(Some(1281u32), Some(720u32)), (Some(1280), Some(721)), (None, Some(721))] {
            let res = validate_video_encode(&make(w, h), "ctx");
            assert!(res.is_err(), "odd dimension {w:?}x{h:?} must be rejected");
            #[cfg(feature = "video-encoder-x264")]
            assert!(
                res.unwrap_err().to_string().contains("must be even"),
                "expected even-dimension error for {w:?}x{h:?}"
            );
        }
        #[cfg(feature = "video-encoder-x264")]
        assert!(validate_video_encode(&make(Some(1280), Some(720)), "ctx").is_ok());
    }

    #[test]
    fn check_multi_program_transcode_combo_rejects_multi_program_with_transcode() {
        use crate::config::models::{TsPidOverridesEntry, TsPidOverridesMap};
        let mut multi = TsPidOverridesMap::new();
        multi.insert(1, TsPidOverridesEntry { audio_pid: Some(0x101), ..Default::default() });
        multi.insert(2, TsPidOverridesEntry { audio_pid: Some(0x201), ..Default::default() });
        let ae = super::super::models::AudioEncodeConfig {
            codec: "aac_lc".to_string(),
            bitrate_kbps: None, sample_rate: None, channels: None,
            silent_fallback: false,
            opus_vbr_mode: None, opus_fec: false, opus_dtx: false, opus_frame_duration_ms: None,
            source_audio_pid: None,
            ts_signalling: None,
        };
        // Multi-program + audio_encode → rejected.
        assert!(check_multi_program_transcode_combo(Some(&multi), Some(&ae), None, "ctx").is_err());
        // Multi-program WITHOUT transcode → accepted (passthrough rewriter handles it).
        assert!(check_multi_program_transcode_combo(Some(&multi), None, None, "ctx").is_ok());
        // Single-program + transcode → accepted (the supported case).
        let mut single = TsPidOverridesMap::new();
        single.insert(1, TsPidOverridesEntry { audio_pid: Some(0x101), ..Default::default() });
        assert!(check_multi_program_transcode_combo(Some(&single), Some(&ae), None, "ctx").is_ok());
        // No pid_overrides + transcode → accepted.
        assert!(check_multi_program_transcode_combo(None, Some(&ae), None, "ctx").is_ok());
    }

    #[test]
    fn validate_video_encode_rejects_source_video_pid_out_of_range() {
        use crate::config::models::VideoEncodeConfig;
        let make = |pid: Option<u16>| VideoEncodeConfig {
            codec: "x264".into(),
            width: None, height: None, fps_num: None, fps_den: None,
            bitrate_kbps: Some(4000),
            gop_size: None, preset: None, profile: None,
            chroma: None, bit_depth: None, rate_control: None, crf: None,
            max_bitrate_kbps: None, bframes: None, refs: None, level: None,
            tune: None, color_primaries: None, color_transfer: None,
            color_matrix: None, color_range: None, hw_decode: None, scan: None,
            source_video_pid: pid,
        };
        // 0x0000 — PAT.
        assert!(validate_video_encode(&make(Some(0x0000)), "ctx").is_err());
        // System reserved.
        assert!(validate_video_encode(&make(Some(0x000F)), "ctx").is_err());
        // NULL PID.
        assert!(validate_video_encode(&make(Some(0x1FFF)), "ctx").is_err());
        // Valid PID — only check the source_video_pid clause; if x264 isn't
        // compiled the codec check fails first, which is fine for the
        // intent of this test (the source-PID clause is unreachable until
        // earlier checks pass, so we just confirm it doesn't reject a
        // valid PID outright when the rest is OK).
        #[cfg(feature = "video-encoder-x264")]
        assert!(validate_video_encode(&make(Some(0x0100)), "ctx").is_ok());
    }

    #[test]
    fn validate_video_encode_qsv_recognised() {
        // The codec parser must accept `h264_qsv` and `hevc_qsv` as valid
        // names. The exact error path depends on the build:
        //   - feature off (default) → feature-gate error mentioning
        //     `video-encoder-qsv`
        //   - feature on → either accept or surface a QSV-specific
        //     restriction (10-bit on h264_qsv, yuv444p on either)
        // What must NEVER happen is the codec being treated as unknown.
        use crate::config::models::VideoEncodeConfig;
        let make = |codec: &str, bit_depth: Option<u8>, chroma: Option<&str>| VideoEncodeConfig {
            codec: codec.into(),
            width: None,
            height: None,
            fps_num: None,
            fps_den: None,
            bitrate_kbps: Some(4000),
            gop_size: None,
            preset: None,
            profile: None,
            chroma: chroma.map(str::to_string),
            bit_depth,
            rate_control: None,
            crf: None,
            max_bitrate_kbps: None,
            bframes: None,
            refs: None,
            level: None,
            tune: None,
            color_primaries: None,
            color_transfer: None,
            color_matrix: None,
            color_range: None,
            hw_decode: None,
            scan: None,
             source_video_pid: None,
        };
        let assert_recognised = |result: Result<(), anyhow::Error>, label: &str| match result {
            Ok(_) => {} // feature on, params OK — fine
            Err(e) => {
                let s = e.to_string();
                assert!(
                    !s.contains("is not recognised"),
                    "{label}: codec must be a recognised name, got: {s}"
                );
            }
        };
        assert_recognised(
            validate_video_encode(&make("h264_qsv", Some(8), Some("yuv420p")), "ctx"),
            "h264_qsv 8-bit yuv420p",
        );
        assert_recognised(
            validate_video_encode(&make("hevc_qsv", Some(8), Some("yuv420p")), "ctx"),
            "hevc_qsv 8-bit yuv420p",
        );
        // When the QSV feature is on, the QSV-specific restrictions
        // should fire on bad params. Skip this branch in the default
        // (feature-off) build because the feature-gate fires first.
        #[cfg(feature = "video-encoder-qsv")]
        {
            let err = validate_video_encode(&make("h264_qsv", Some(10), None), "ctx")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("h264_qsv does not support 10-bit"),
                "expected QSV 10-bit rejection, got: {err}"
            );
            let err = validate_video_encode(&make("hevc_qsv", None, Some("yuv444p")), "ctx")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("QSV backends do not support chroma=yuv444p"),
                "expected QSV chroma rejection, got: {err}"
            );
        }
        // VAAPI mirrors the QSV shape: codec names must be recognised at
        // all build configurations; backend-specific restrictions only
        // fire when the feature is on.
        assert_recognised(
            validate_video_encode(&make("h264_vaapi", Some(8), Some("yuv420p")), "ctx"),
            "h264_vaapi 8-bit yuv420p",
        );
        assert_recognised(
            validate_video_encode(&make("hevc_vaapi", Some(8), Some("yuv420p")), "ctx"),
            "hevc_vaapi 8-bit yuv420p",
        );
        #[cfg(feature = "video-encoder-vaapi")]
        {
            let err = validate_video_encode(&make("h264_vaapi", Some(10), None), "ctx")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("h264_vaapi does not support 10-bit"),
                "expected VAAPI 10-bit rejection, got: {err}"
            );
            let err = validate_video_encode(&make("hevc_vaapi", None, Some("yuv444p")), "ctx")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("VAAPI backends do not support chroma=yuv444p"),
                "expected VAAPI chroma rejection, got: {err}"
            );
        }
    }

    // ── Port conflict tests ──────────────────────────────────────────

    /// Helper: build a minimal config with tunnels only (no flows).
    /// Uses a non-conflicting server port (18888) so tunnel port tests are isolated.
    fn make_tunnel_config(tunnels: Vec<crate::tunnel::TunnelConfig>) -> AppConfig {
        let mut config = AppConfig::default();
        config.server.listen_port = 18888;
        config.tunnels = tunnels;
        config
    }

    fn make_test_tunnel(
        name: &str,
        local_addr: &str,
        protocol: crate::tunnel::config::TunnelProtocol,
        direction: crate::tunnel::config::TunnelDirection,
    ) -> crate::tunnel::TunnelConfig {
        crate::tunnel::TunnelConfig {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            enabled: true,
            protocol,
            transport: crate::tunnel::config::TunnelTransport::Quic,
            mode: crate::tunnel::config::TunnelMode::Relay,
            direction,
            local_addr: local_addr.to_string(),
            relay_addrs: vec!["127.0.0.1:4433".to_string()],
            relay_addr: None,
            max_rtt_failback_increase_ms: None,
            tunnel_encryption_key: None,
            tunnel_bind_secret: None,
            peer_addr: None,
            direct_listen_addr: None,
            tunnel_psk: None,
            tls_cert_pem: None,
            tls_key_pem: None,
            interface: None,
            source: None,
            gateway: None,
        }
    }

    #[test]
    fn port_conflict_two_tunnels_same_port() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};

        let config = make_tunnel_config(vec![
            make_test_tunnel("t1", "0.0.0.0:8080", TunnelProtocol::Tcp, TunnelDirection::Egress),
            make_test_tunnel("t2", "0.0.0.0:8080", TunnelProtocol::Tcp, TunnelDirection::Egress),
        ]);
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("8080"), "got: {err}");
    }

    #[test]
    fn port_conflict_tunnel_vs_server() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};

        let mut config = AppConfig::default();
        config.server.listen_port = 8080;
        config.server.listen_addr = "0.0.0.0".to_string();
        config.tunnels.push(make_test_tunnel(
            "t1",
            "0.0.0.0:8080",
            TunnelProtocol::Tcp,
            TunnelDirection::Egress,
        ));
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("Edge API server"), "got: {err}");
    }

    #[test]
    fn port_conflict_tunnel_vs_srt_input() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};

        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:6000");
        // Replace the RTP input with an SRT listener on port 9000
        config.inputs[0] = InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "SRT In".to_string(),
            config: InputConfig::Srt(SrtInputConfig {
                mode: SrtMode::Listener,
                local_addr: Some("0.0.0.0:9000".to_string()),
                external_address: None,
                remote_addr: None,
                latency_ms: 200,
                recv_latency_ms: None,
                peer_latency_ms: None,
                peer_idle_timeout_secs: 30,
                passphrase: None,
                aes_key_len: None,
                crypto_mode: None,
                max_rexmit_bw: None,
                stream_id: None,
                packet_filter: None,
                max_bw: None,
                input_bw: None,
                overhead_bw: None,
                enforced_encryption: None,
                connect_timeout_secs: None,
                flight_flag_size: None,
                send_buffer_size: None,
                recv_buffer_size: None,
                ip_tos: None,
                retransmit_algo: None,
                send_drop_delay: None,
                loss_max_ttl: None,
                km_refresh_rate: None,
                km_pre_announce: None,
                payload_size: None,
                mss: None,
                tlpkt_drop: None,
                ip_ttl: None,
                redundancy: None,
                bonding: None,
                transport_mode: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        passthrough_clock: None,
            }),
        };
        // Add a UDP tunnel egress on the same port
        config.tunnels.push(make_test_tunnel(
            "t1",
            "0.0.0.0:9000",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        ));
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("9000"), "got: {err}");
    }

    #[test]
    fn no_port_conflict_different_protocols() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};

        // TCP tunnel on 8080 + UDP tunnel on 8080 — different protocols, no conflict
        let config = make_tunnel_config(vec![
            make_test_tunnel("t1", "0.0.0.0:8080", TunnelProtocol::Tcp, TunnelDirection::Egress),
            make_test_tunnel("t2", "0.0.0.0:8080", TunnelProtocol::Udp, TunnelDirection::Egress),
        ]);
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn no_port_conflict_multicast_addresses() {
        // Two RTP inputs on the same multicast address — valid with SO_REUSEADDR
        let mut config = AppConfig::default();
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "Mcast 1".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "239.1.1.1:5000".to_string(),
                external_address: None,
                interface_addr: None,
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        config.inputs.push(InputDefinition {
            active: true,
            group: None,
            id: "in-2".to_string(),
            name: "Mcast 2".to_string(),
            config: InputConfig::Rtp(RtpInputConfig {
                bind_addr: "239.1.1.1:5000".to_string(),
                external_address: None,
                interface_addr: None,
                source_addr: None,
                fec_decode: None,
                allowed_sources: None,
                allowed_payload_types: None,
                max_bitrate_mbps: None,
                tr07_mode: None,
                redundancy: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                        program_number: None,
                        pid_map: None,
                        pid_overrides: None,
                        interface_binding: None,
                        ingress_delay_ms: None,
                        ingress_dejitter_ms: None,
                        ingress_residence_ms: None,
                        passthrough_clock: None,
            }),
        });
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn no_port_conflict_disabled_tunnel() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};

        let mut t2 = make_test_tunnel("t2", "0.0.0.0:8080", TunnelProtocol::Tcp, TunnelDirection::Egress);
        t2.enabled = false; // disabled tunnels should be skipped
        let config = make_tunnel_config(vec![
            make_test_tunnel("t1", "0.0.0.0:8080", TunnelProtocol::Tcp, TunnelDirection::Egress),
            t2,
        ]);
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn no_port_conflict_ingress_tunnel_does_not_bind_local_addr() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};

        // Ingress tunnels forward to local_addr (connect, not bind), so no conflict
        // with an egress tunnel on the same port.
        let config = make_tunnel_config(vec![
            make_test_tunnel("egress", "0.0.0.0:8080", TunnelProtocol::Tcp, TunnelDirection::Egress),
            make_test_tunnel("ingress", "127.0.0.1:8080", TunnelProtocol::Tcp, TunnelDirection::Ingress),
        ]);
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn port_conflict_wildcard_vs_specific_ip() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};

        // 0.0.0.0:8080 conflicts with 192.168.1.1:8080
        let config = make_tunnel_config(vec![
            make_test_tunnel("t1", "0.0.0.0:8080", TunnelProtocol::Tcp, TunnelDirection::Egress),
            make_test_tunnel("t2", "192.168.1.1:8080", TunnelProtocol::Tcp, TunnelDirection::Egress),
        ]);
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
    }

    /// RTP output `bind_addr` (when explicitly pinned) must be checked against
    /// other listeners. Regression for the gap where `_ => {}` skipped every
    /// non-SRT output in `validate_port_conflicts`.
    #[test]
    fn port_conflict_rtp_output_bind_collides_with_input() {
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        if let OutputConfig::Rtp(o) = &mut config.outputs[0] {
            o.bind_addr = Some("0.0.0.0:5000".to_string());
        }
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("UDP"), "should mention protocol: {err}");
        assert!(err.contains("5000"), "should mention port: {err}");
    }

    /// UDP output with `bind_addr` set to the same port as another input must
    /// be flagged.
    #[test]
    fn port_conflict_udp_output_bind_vs_other_udp_output_bind() {
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        config.outputs.push(OutputConfig::Udp(UdpOutputConfig {
            id: "out-udp-a".into(),
            name: "Udp A".into(),
            active: true,
            group: None,
            dest_addr: "127.0.0.1:6000".into(),
            bind_addr: Some("0.0.0.0:7777".into()),
            interface_addr: None,
            dscp: 46,
            program_number: None,
            pid_map: None,
            transport_mode: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
            egress_pacing: None,
            egress_buffer_ms: None,
            epoch_lock: None,
        }));
        config.outputs.push(OutputConfig::Udp(UdpOutputConfig {
            id: "out-udp-b".into(),
            name: "Udp B".into(),
            active: true,
            group: None,
            dest_addr: "127.0.0.1:6001".into(),
            bind_addr: Some("0.0.0.0:7777".into()),
            interface_addr: None,
            dscp: 46,
            program_number: None,
            pid_map: None,
            transport_mode: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
                cbr_pad_to_kbps: None,
                pid_overrides: None,
                interface_binding: None,
            egress_pacing: None,
            egress_buffer_ms: None,
            epoch_lock: None,
        }));
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("7777"), "got: {err}");
    }

    /// Ephemeral RTP output bind (defaulting `bind_addr = None` or port 0)
    /// must NOT collide with anything — confirms the early-return on port 0.
    #[test]
    fn no_port_conflict_for_ephemeral_output_bind() {
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        if let OutputConfig::Rtp(o) = &mut config.outputs[0] {
            o.bind_addr = Some("0.0.0.0:0".to_string());
        }
        validate_config(&config).expect("ephemeral output bind must not conflict");
    }

    /// Error message must include the entity ID so the manager UI can
    /// attribute the conflict to a specific input/output.
    #[test]
    fn port_conflict_message_includes_entity_id() {
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        if let OutputConfig::Rtp(o) = &mut config.outputs[0] {
            o.bind_addr = Some("0.0.0.0:5000".to_string());
        }
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("[in-1]"), "should include input id: {err}");
        assert!(err.contains("[out-1]"), "should include output id: {err}");
    }

    // ── Hot-add cross-entity port-conflict tests ──
    //
    // `validate_config` catches these at load, but the hot-add paths only
    // validated the entity in isolation, so a live edit could seed a config
    // that the running process tolerated and the next restart rejected.

    /// Reproduces the bilby-z440 incident: a manager-side edit put an SRT
    /// output on the same UDP port as a live egress tunnel. Entity-level
    /// validation passes — that is exactly why the clash got in.
    #[test]
    fn hot_add_output_rejects_port_clash_with_tunnel() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let config = make_tunnel_config(vec![make_test_tunnel(
            "Z440 to BITE",
            "0.0.0.0:9001",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        )]);
        let output = srt_caller_output("SRT-OUT", Some("127.0.0.1:9001"), "10.0.0.5:7000");

        // The gap: the entity on its own is perfectly valid.
        assert!(validate_output(&output).is_ok());

        let err = validate_port_conflicts_with_output(&config, &output)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("9001"), "got: {err}");
    }

    #[test]
    fn hot_add_output_accepts_free_port() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let config = make_tunnel_config(vec![make_test_tunnel(
            "Z440 to BITE",
            "0.0.0.0:9001",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        )]);
        let output = srt_caller_output("SRT-OUT", Some("127.0.0.1:9002"), "10.0.0.5:7000");
        assert!(validate_port_conflicts_with_output(&config, &output).is_ok());
    }

    /// An in-place edit must not conflict with the entity's own previous
    /// definition — substitution replaces by id rather than appending.
    /// Without this, every `update_output` on a bound port would be refused.
    #[test]
    fn hot_update_output_does_not_conflict_with_itself() {
        let mut config = make_tunnel_config(vec![]);
        let output = srt_caller_output("SRT-OUT", Some("127.0.0.1:9001"), "10.0.0.5:7000");
        config.outputs.push(output.clone());
        assert!(validate_port_conflicts_with_output(&config, &output).is_ok());
    }

    #[test]
    fn hot_add_input_rejects_port_clash_with_tunnel() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let config = make_tunnel_config(vec![make_test_tunnel(
            "egress",
            "0.0.0.0:9001",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        )]);
        let input = srt_caller_input("SRT-IN", Some("127.0.0.1:9001"), "10.0.0.5:7000");
        assert!(validate_input_definition(&input).is_ok());
        let err = validate_port_conflicts_with_input(&config, &input)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
    }

    /// The mirror image of the z440 incident — the tunnel arriving second.
    #[test]
    fn hot_add_tunnel_rejects_port_clash_with_output() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let mut config = make_tunnel_config(vec![]);
        config
            .outputs
            .push(srt_caller_output("SRT-OUT", Some("127.0.0.1:9001"), "10.0.0.5:7000"));
        let tunnel = make_test_tunnel(
            "Z440 to BITE",
            "0.0.0.0:9001",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        );
        // NB: no `validate_tunnel` assertion here — `make_test_tunnel` is a
        // relay-mode fixture with no encryption key, which entity validation
        // rejects on its own grounds. The input/output twins above make the
        // "entity-level validation passes" point on fixtures that do.
        let err = validate_port_conflicts_with_tunnel(&config, &tunnel)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("9001"), "got: {err}");
    }

    #[test]
    fn hot_update_tunnel_does_not_conflict_with_itself() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let tunnel = make_test_tunnel(
            "egress",
            "0.0.0.0:9001",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        );
        let config = make_tunnel_config(vec![tunnel.clone()]);
        assert!(validate_port_conflicts_with_tunnel(&config, &tunnel).is_ok());
    }

    /// Two inputs share a bind where a config holding both is refused for a
    /// port conflict, whatever their ids, and nowhere else.
    #[test]
    fn inputs_share_a_bind_where_one_config_could_not_hold_both() {
        let input = |id: &str, kind: &str, bind_addr: &str| -> InputDefinition {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "type": kind, "bind_addr": bind_addr
            }))
            .expect("input fixture")
        };
        let udp = input("q", "udp", "127.0.0.1:5000");
        assert!(inputs_share_a_bind(
            &input("z", "udp", "127.0.0.1:5000"),
            &udp
        ));
        assert!(
            inputs_share_a_bind(&input("q", "rtp", "0.0.0.0:5000"), &udp),
            "the wildcard"
        );
        assert!(
            !inputs_share_a_bind(&input("z", "udp", "127.0.0.1:5001"), &udp),
            "another port"
        );
        assert!(
            !inputs_share_a_bind(&input("z", "udp", "127.0.0.2:5000"), &udp),
            "another address"
        );
        assert!(
            !inputs_share_a_bind(
                &input("z", "udp", "0.0.0.0:0"),
                &input("q", "udp", "0.0.0.0:0")
            ),
            "ephemeral"
        );
        assert!(
            !inputs_share_a_bind(
                &input("z", "udp", "239.1.1.1:5000"),
                &input("q", "udp", "239.1.1.1:5000")
            ),
            "multicast"
        );
        // The API server binds nothing in the probe: an RTMP input on its
        // port shares nothing with an input elsewhere.
        let api_port = AppConfig::default().server.listen_port;
        let rtmp: InputDefinition = serde_json::from_value(serde_json::json!({
            "id": "z", "name": "z", "type": "rtmp",
            "listen_addr": format!("0.0.0.0:{api_port}"), "app": "live"
        }))
        .expect("rtmp fixture");
        assert!(!inputs_share_a_bind(&rtmp, &udp));
    }

    /// The hot-add sites must run their *authoritative* port check under the
    /// SAME write guard as the mutation it guards. This pins that invariant.
    ///
    /// Two commands race to add outputs on the same port. Commands are spawned
    /// per inbound WS message, so this is the real shape, not a contrived one.
    /// With check-and-mutate under one guard exactly one wins and the resulting
    /// config still validates. If the check is ever moved back outside the
    /// guard — as it was when this machinery first landed — both racers pass
    /// and the committed config fails `validate_port_conflicts`: precisely the
    /// config.json that refuses to boot, which is the whole point of the check.
    #[tokio::test]
    async fn concurrent_hot_adds_cannot_both_commit_a_conflicting_port() {
        let config = std::sync::Arc::new(tokio::sync::RwLock::new(make_tunnel_config(vec![])));

        let mut handles = Vec::new();
        for id in ["out-a", "out-b"] {
            let config = config.clone();
            handles.push(tokio::spawn(async move {
                let output = srt_caller_output(id, Some("127.0.0.1:9001"), "10.0.0.5:7000");
                // Interleave the tasks so both have entered the arm before
                // either takes the guard — the window the race lives in.
                tokio::task::yield_now().await;
                let mut cfg = config.write().await;
                if validate_port_conflicts_with_output(&cfg, &output).is_err() {
                    return false;
                }
                cfg.outputs.push(output);
                true
            }));
        }

        let mut winners = 0;
        for h in handles {
            if h.await.expect("task panicked") {
                winners += 1;
            }
        }

        assert_eq!(winners, 1, "exactly one racer may commit the contended port");
        let cfg = config.read().await;
        assert_eq!(cfg.outputs.len(), 1);
        assert!(
            validate_port_conflicts(&cfg).is_ok(),
            "committed config must still boot"
        );
    }

    #[test]
    fn hot_update_input_does_not_conflict_with_itself() {
        let mut config = make_tunnel_config(vec![]);
        let input = srt_caller_input("SRT-IN", Some("127.0.0.1:9001"), "10.0.0.5:7000");
        config.inputs.push(input.clone());
        assert!(validate_port_conflicts_with_input(&config, &input).is_ok());
    }

    // ── SRT caller `local_addr` (source-bind) tests — Issue 12 ──
    //
    // A caller binds `local_addr` as its *source* socket and connects to
    // `remote_addr`. Two failure modes: (a) `local_addr == remote_addr` makes
    // the caller dial itself (no output); (b) a pinned source port colliding
    // with a co-located egress tunnel was previously invisible at preflight
    // because caller mode was skipped, only surfacing as a runtime bind loop.

    fn srt_caller_output(id: &str, local_addr: Option<&str>, remote_addr: &str) -> OutputConfig {
        OutputConfig::Srt(SrtOutputConfig {
            webrtc_compatible: false,
            id: id.to_string(),
            name: format!("SRT {id}"),
            active: true,
            group: None,
            mode: SrtMode::Caller,
            local_addr: local_addr.map(str::to_string),
            external_address: None,
            remote_addr: Some(remote_addr.to_string()),
            latency_ms: 200,
            recv_latency_ms: None,
            peer_latency_ms: None,
            peer_idle_timeout_secs: 30,
            passphrase: None,
            aes_key_len: None,
            crypto_mode: None,
            max_rexmit_bw: None,
            stream_id: None,
            packet_filter: None,
            max_bw: None,
            input_bw: None,
            overhead_bw: None,
            enforced_encryption: None,
            connect_timeout_secs: None,
            flight_flag_size: None,
            send_buffer_size: None,
            recv_buffer_size: None,
            ip_tos: None,
            retransmit_algo: None,
            send_drop_delay: None,
            loss_max_ttl: None,
            km_refresh_rate: None,
            km_pre_announce: None,
            payload_size: None,
            mss: None,
            tlpkt_drop: None,
            ip_ttl: None,
            redundancy: None,
            bonding: None,
            program_number: None,
            pid_map: None,
            transport_mode: None,
            delay: None,
            audio_encode: None,
            transcode: None,
            video_encode: None,
            pid_overrides: None,
            cbr_pad_to_kbps: None,
            interface_binding: None,
        })
    }

    fn srt_caller_input(id: &str, local_addr: Option<&str>, remote_addr: &str) -> InputDefinition {
        InputDefinition {
            active: true,
            group: None,
            id: id.to_string(),
            name: format!("SRT {id}"),
            config: InputConfig::Srt(SrtInputConfig {
                mode: SrtMode::Caller,
                local_addr: local_addr.map(str::to_string),
                external_address: None,
                remote_addr: Some(remote_addr.to_string()),
                latency_ms: 200,
                recv_latency_ms: None,
                peer_latency_ms: None,
                peer_idle_timeout_secs: 30,
                passphrase: None,
                aes_key_len: None,
                crypto_mode: None,
                max_rexmit_bw: None,
                stream_id: None,
                packet_filter: None,
                max_bw: None,
                input_bw: None,
                overhead_bw: None,
                enforced_encryption: None,
                connect_timeout_secs: None,
                flight_flag_size: None,
                send_buffer_size: None,
                recv_buffer_size: None,
                ip_tos: None,
                retransmit_algo: None,
                send_drop_delay: None,
                loss_max_ttl: None,
                km_refresh_rate: None,
                km_pre_announce: None,
                payload_size: None,
                mss: None,
                tlpkt_drop: None,
                ip_ttl: None,
                redundancy: None,
                bonding: None,
                transport_mode: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                program_number: None,
                pid_map: None,
                pid_overrides: None,
                interface_binding: None,
                ingress_delay_ms: None,
                passthrough_clock: None,
            }),
        }
    }

    /// (a) A caller whose `local_addr` equals `remote_addr` dials itself —
    /// must be rejected (output side).
    #[test]
    fn srt_caller_output_self_connect_rejected() {
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        config.outputs[0] = srt_caller_output("out-1", Some("127.0.0.1:9001"), "127.0.0.1:9001");
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("must not equal remote_addr"), "got: {err}");
    }

    /// (a) Same self-connect guard on the input side.
    #[test]
    fn srt_caller_input_self_connect_rejected() {
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        config.inputs[0] = srt_caller_input("in-1", Some("203.0.113.5:9001"), "203.0.113.5:9001");
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("must not equal remote_addr"), "got: {err}");
    }

    /// (b) The Issue 12 topology: a caller output pins its source port to the
    /// same port a co-located egress tunnel binds. Must be caught at preflight.
    #[test]
    fn port_conflict_srt_caller_output_pinned_local_vs_egress_tunnel() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        // Caller pins its SOURCE port to 9001; the real destination is elsewhere.
        config.outputs[0] = srt_caller_output("out-1", Some("127.0.0.1:9001"), "203.0.113.9:7000");
        // Co-located egress tunnel binds 0.0.0.0:9001/udp — the collision.
        config.tunnels.push(make_test_tunnel(
            "egress",
            "0.0.0.0:9001",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        ));
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("9001"), "got: {err}");
    }

    /// No false positive on the *correct* co-located topology: the caller sends
    /// TO the tunnel (`remote_addr` = tunnel bind) and leaves its source socket
    /// ephemeral. It does not bind the tunnel's port, so there is no conflict —
    /// whether `local_addr` is unset or an explicit `0.0.0.0:0`.
    #[test]
    fn no_port_conflict_srt_caller_output_ephemeral_source_colocated_tunnel() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        config.tunnels.push(make_test_tunnel(
            "egress",
            "0.0.0.0:9001",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        ));
        // Unset source (recommended).
        config.outputs[0] = srt_caller_output("out-1", None, "127.0.0.1:9001");
        validate_config(&config).expect("unset caller source must not conflict with its tunnel");
        // Explicit ephemeral source — `register` skips port 0.
        config.outputs[0] = srt_caller_output("out-1", Some("0.0.0.0:0"), "127.0.0.1:9001");
        validate_config(&config).expect("ephemeral caller source must not conflict with its tunnel");
    }

    /// The same source-bind preflight gap existed for the WebRTC WHIP-server
    /// input: a pinned `bind_addr` colliding with a co-located egress tunnel.
    #[test]
    fn port_conflict_webrtc_whip_input_bind_vs_egress_tunnel() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let mut config = make_config_with_rtp("0.0.0.0:5000", "127.0.0.1:5004");
        config.inputs[0] = InputDefinition {
            active: true,
            group: None,
            id: "in-1".to_string(),
            name: "WHIP In".to_string(),
            config: InputConfig::Webrtc(WebrtcInputConfig {
                bind_addr: Some("0.0.0.0:8000".to_string()),
                bearer_token: None,
                video_only: false,
                public_ip: None,
                stun_server: None,
                audio_encode: None,
                transcode: None,
                video_encode: None,
                program_number: None,
                pid_map: None,
                pid_overrides: None,
            }),
        };
        config.tunnels.push(make_test_tunnel(
            "egress",
            "0.0.0.0:8000",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        ));
        let err = validate_config(&config).unwrap_err().to_string();
        assert!(err.contains("Port conflict"), "got: {err}");
        assert!(err.contains("8000"), "got: {err}");
    }

    /// Bonded sender-side legs bind a real OS source socket too: a QUIC client
    /// binds its `bind`, a RIST sender binds its `local_bind`. `bond_path_bind_addr`
    /// must surface those for conflict detection (it previously returned `None`).
    #[test]
    fn bond_path_bind_addr_registers_sender_source_binds() {
        let quic = BondPathTransportConfig::Quic {
            role: BondQuicRole::Client,
            addr: "203.0.113.9:7000".into(),
            server_name: String::new(),
            tls: BondQuicTls::SelfSigned,
            bind: Some("192.168.10.2:5555".into()),
            interface: None,
        };
        // Sender (client) → its source `bind`; receiver (server) → `addr`.
        assert_eq!(bond_path_bind_addr(&quic, true).as_deref(), Some("192.168.10.2:5555"));
        assert_eq!(bond_path_bind_addr(&quic, false).as_deref(), Some("203.0.113.9:7000"));

        let rist = BondPathTransportConfig::Rist {
            role: BondRistRole::Sender,
            remote: Some("203.0.113.9:7000".into()),
            local_bind: Some("0.0.0.0:6000".into()),
            buffer_ms: None,
        };
        // Sender-side RIST source bind is now registered (was None before).
        assert_eq!(bond_path_bind_addr(&rist, true).as_deref(), Some("0.0.0.0:6000"));
    }

    // ── A keyed bond's RIST legs ──

    const BOND_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    /// A bonded input `id` with a UDP leg and, if `rist`, a RIST leg; keyed
    /// if `keyed`.
    pub(crate) fn bonded_input(id: &str, keyed: bool, rist: bool) -> InputDefinition {
        let mut paths = vec![serde_json::json!(
            { "id": 0, "name": "udp", "transport": { "type": "udp", "bind": "127.0.0.1:29940" } }
        )];
        if rist {
            paths.push(serde_json::json!({ "id": 1, "name": "rist", "transport":
                { "type": "rist", "role": "receiver", "local_bind": "127.0.0.1:29942" } }));
        }
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "type": "bonded", "bond_flow_id": 7, "paths": paths,
            "encryption_key": keyed.then_some(BOND_KEY),
        }))
        .expect("bonded input fixture")
    }

    /// The bonded output that sends to [`bonded_input`].
    pub(crate) fn bonded_output(id: &str, keyed: bool, rist: bool) -> OutputConfig {
        let mut paths = vec![serde_json::json!(
            { "id": 0, "name": "udp", "transport": { "type": "udp", "remote": "127.0.0.1:29940" } }
        )];
        if rist {
            paths.push(serde_json::json!({ "id": 1, "name": "rist", "transport":
                { "type": "rist", "role": "sender", "remote": "127.0.0.1:29942" } }));
        }
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "type": "bonded", "bond_flow_id": 7, "paths": paths,
            "encryption_key": keyed.then_some(BOND_KEY),
        }))
        .expect("bonded output fixture")
    }

    /// The input and output write routes refuse a bond whose key is set and
    /// that has a RIST leg, naming the leg and the code; a keyed bond of UDP
    /// legs and an unkeyed one with a RIST leg are taken.
    #[test]
    fn the_edit_routes_refuse_a_keyed_bond_with_a_rist_leg() {
        let err = validate_input_edit(&bonded_input("in", true, true)).expect_err("refused").to_string();
        assert!(err.contains("bonded input 'in' RIST path 'rist'"), "{err}");
        assert!(err.contains(BOND_RIST_LEG_UNENCRYPTED), "{err}");
        let err = validate_output_edit(&bonded_output("out", true, true)).expect_err("refused").to_string();
        assert!(err.contains("bonded output 'out' RIST path 'rist'"), "{err}");
        assert!(err.contains(BOND_RIST_LEG_UNENCRYPTED), "{err}");

        for (keyed, rist) in [(true, false), (false, true), (false, false)] {
            validate_input_edit(&bonded_input("in", keyed, rist)).expect("taken");
            validate_output_edit(&bonded_output("out", keyed, rist)).expect("taken");
        }
    }

    /// The load does not refuse one: a node whose config holds a keyed bond
    /// with a RIST leg still starts, and that bond is refused at its own
    /// start instead.
    #[test]
    fn the_load_takes_a_keyed_bond_with_a_rist_leg() {
        let config = AppConfig {
            inputs: vec![bonded_input("in", true, true)],
            outputs: vec![bonded_output("out", true, true)],
            ..Default::default()
        };
        validate_config(&config).expect("the load takes it");
        validate_input_definition(&config.inputs[0]).expect("so does the definition check");
        validate_output(&config.outputs[0]).expect("and the output check");
    }

    /// A whole config is held to the rule for each bonded input and output
    /// it adds, or whose key or legs it changes; one the node already holds
    /// with the same key and legs is taken, as the load takes it.
    #[test]
    fn a_whole_config_is_refused_only_a_keyed_rist_leg_it_adds_or_changes() {
        let held = AppConfig {
            inputs: vec![bonded_input("in", true, true)],
            outputs: vec![bonded_output("out", true, true)],
            ..Default::default()
        };
        let mut renamed = held.clone();
        renamed.device_name = Some("renamed".into());
        if let OutputConfig::Bonded(c) = &mut renamed.outputs[0] {
            c.name = "renamed".into();
        }
        validate_changed_bond_legs(&held, &renamed).expect("held as it was, key and legs alike");

        let none = AppConfig::default();
        let err = validate_changed_bond_legs(&none, &held).expect_err("added").to_string();
        assert!(err.contains("bonded input 'in'") && err.contains(BOND_RIST_LEG_UNENCRYPTED), "{err}");

        let unkeyed = AppConfig {
            inputs: vec![bonded_input("in", false, true)],
            outputs: vec![bonded_output("out", false, true)],
            ..Default::default()
        };
        let mut keyed_output = unkeyed.clone();
        keyed_output.outputs = held.outputs.clone();
        let err = validate_changed_bond_legs(&unkeyed, &keyed_output).expect_err("key set").to_string();
        assert!(err.contains("bonded output 'out'") && err.contains(BOND_RIST_LEG_UNENCRYPTED), "{err}");

        let keyed_udp = AppConfig {
            inputs: vec![bonded_input("in", true, false)],
            outputs: vec![bonded_output("out", true, false)],
            ..Default::default()
        };
        let mut rist_added = keyed_udp.clone();
        rist_added.inputs = held.inputs.clone();
        let err = validate_changed_bond_legs(&keyed_udp, &rist_added).expect_err("leg added").to_string();
        assert!(err.contains("bonded input 'in'") && err.contains(BOND_RIST_LEG_UNENCRYPTED), "{err}");

        validate_changed_bond_legs(&held, &unkeyed).expect("a key removed is taken");
        validate_changed_bond_legs(&held, &keyed_udp).expect("a RIST leg removed is taken");
    }

    // ── Dual-relay validation tests ──

    fn make_dual_relay_tunnel(relay_addrs: Vec<&str>) -> crate::tunnel::TunnelConfig {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let mut t = make_test_tunnel(
            "dual",
            "127.0.0.1:9000",
            TunnelProtocol::Udp,
            TunnelDirection::Ingress,
        );
        t.relay_addrs = relay_addrs.into_iter().map(str::to_string).collect();
        t.relay_addr = None;
        // encryption key required for relay mode
        t.tunnel_encryption_key = Some("a".repeat(64));
        t
    }

    /// A native plain-UDP relay tunnel — the only carrier that honours the
    /// per-tunnel uplink (NIC) pinning fields.
    fn make_native_udp_tunnel() -> crate::tunnel::TunnelConfig {
        let mut t = make_dual_relay_tunnel(vec!["127.0.0.1:4433"]);
        t.transport = crate::tunnel::config::TunnelTransport::Udp;
        t
    }

    #[test]
    fn tunnel_nic_pin_interface_only_ok() {
        let mut t = make_native_udp_tunnel();
        t.interface = Some("eth0".to_string());
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn tunnel_nic_pin_source_only_ok() {
        let mut t = make_native_udp_tunnel();
        t.source = Some("192.168.10.2/24".to_string());
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn tunnel_nic_pin_gateway_full_ok() {
        let mut t = make_native_udp_tunnel();
        t.interface = Some("eth0".to_string());
        t.source = Some("192.168.10.2/24".to_string());
        t.gateway = Some("192.168.10.1".to_string());
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn tunnel_nic_pin_gateway_requires_source() {
        let mut t = make_native_udp_tunnel();
        t.interface = Some("eth0".to_string());
        t.gateway = Some("192.168.10.1".to_string());
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("requires `source`"), "got: {err}");
    }

    #[test]
    fn tunnel_nic_pin_gateway_requires_interface() {
        let mut t = make_native_udp_tunnel();
        t.source = Some("192.168.10.2/24".to_string());
        t.gateway = Some("192.168.10.1".to_string());
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("requires `interface`"), "got: {err}");
    }

    #[test]
    fn tunnel_nic_pin_gateway_outside_subnet_rejected() {
        let mut t = make_native_udp_tunnel();
        t.interface = Some("eth0".to_string());
        t.source = Some("192.168.10.2/24".to_string());
        t.gateway = Some("10.0.0.1".to_string()); // not inside /24
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("not inside the source subnet"), "got: {err}");
    }

    #[test]
    fn tunnel_nic_pin_source_parse_rejected() {
        let mut t = make_native_udp_tunnel();
        t.source = Some("not-an-ip".to_string());
        assert!(validate_tunnel(&t).is_err());
    }

    #[test]
    fn tunnel_nic_pin_rejected_on_quic_transport() {
        // transport stays Quic (the default from make_test_tunnel).
        let mut t = make_dual_relay_tunnel(vec!["127.0.0.1:4433"]);
        t.interface = Some("eth0".to_string());
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("transport=udp"), "got: {err}");
    }

    #[test]
    fn tunnel_nic_pin_rejected_on_direct_ingress() {
        use crate::tunnel::config::{
            TunnelDirection, TunnelMode, TunnelProtocol, TunnelTransport,
        };
        // A direct ingress (listener) tunnel never applies the pin — the Ingress
        // arm binds on the host default route, so a pin would be a silent no-op.
        let mut t = make_test_tunnel(
            "direct-ingress",
            "127.0.0.1:9000",
            TunnelProtocol::Udp,
            TunnelDirection::Ingress,
        );
        t.mode = TunnelMode::Direct;
        t.transport = TunnelTransport::Udp; // past the transport=udp gate
        t.relay_addrs = vec![];
        t.direct_listen_addr = Some("0.0.0.0:9001".to_string());
        t.source = Some("192.168.10.2/24".to_string());
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(
            err.contains("direct ingress (listener) tunnel"),
            "got: {err}"
        );
    }

    #[test]
    fn tunnel_nic_pin_accepted_on_direct_egress() {
        use crate::tunnel::config::{
            TunnelDirection, TunnelMode, TunnelProtocol, TunnelTransport,
        };
        // Direct egress DOES apply the pin — must not be rejected.
        let mut t = make_test_tunnel(
            "direct-egress",
            "127.0.0.1:9000",
            TunnelProtocol::Udp,
            TunnelDirection::Egress,
        );
        t.mode = TunnelMode::Direct;
        t.transport = TunnelTransport::Udp;
        t.relay_addrs = vec![];
        t.peer_addr = Some("203.0.113.5:9001".to_string());
        t.source = Some("192.168.10.2/24".to_string());
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn dual_relay_accepts_two_valid_addresses() {
        let t = make_dual_relay_tunnel(vec!["127.0.0.1:4433", "127.0.0.1:4434"]);
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn dual_relay_accepts_single_address() {
        let t = make_dual_relay_tunnel(vec!["127.0.0.1:4433"]);
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn dual_relay_rejects_empty_list() {
        let t = make_dual_relay_tunnel(vec![]);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("at least one relay address"), "got: {err}");
    }

    #[test]
    fn dual_relay_rejects_three_addresses() {
        let t =
            make_dual_relay_tunnel(vec!["127.0.0.1:4433", "127.0.0.1:4434", "127.0.0.1:4435"]);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("at most 2 relay addresses"), "got: {err}");
    }

    #[test]
    fn dual_relay_rejects_duplicate_addresses() {
        let t = make_dual_relay_tunnel(vec!["127.0.0.1:4433", "127.0.0.1:4433"]);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("duplicate address"), "got: {err}");
    }

    #[test]
    fn dual_relay_rejects_invalid_port() {
        let t = make_dual_relay_tunnel(vec!["127.0.0.1:4433", "not-a-host:port"]);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("invalid port"), "got: {err}");
    }

    #[test]
    fn dual_relay_accepts_dns_name() {
        // Hostnames are accepted at config-load time. DNS resolution
        // happens at connect time inside the tunnel layer.
        let t = make_dual_relay_tunnel(vec!["relay.example.com:4433", "backup.example.com:4433"]);
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn dual_relay_accepts_ipv6_literal() {
        let t = make_dual_relay_tunnel(vec!["[2001:db8::1]:4433", "[2001:db8::2]:4433"]);
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn dual_relay_rejects_unspecified_ipv4() {
        let t = make_dual_relay_tunnel(vec!["0.0.0.0:4433", "127.0.0.1:4434"]);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("unspecified"), "got: {err}");
    }

    #[test]
    fn dual_relay_rejects_unspecified_ipv6() {
        let t = make_dual_relay_tunnel(vec!["[::]:4433", "127.0.0.1:4434"]);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("unspecified"), "got: {err}");
    }

    #[test]
    fn dual_relay_rejects_zero_port() {
        let t = make_dual_relay_tunnel(vec!["relay.example.com:0", "127.0.0.1:4434"]);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("port must be non-zero"), "got: {err}");
    }

    #[test]
    fn dual_relay_dedup_case_insensitive_for_dns() {
        // Two spellings of the same DNS name → duplicate.
        let t = make_dual_relay_tunnel(vec!["Relay.Example.com:4433", "relay.example.com:4433"]);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(err.contains("duplicate address"), "got: {err}");
    }

    #[test]
    fn dual_relay_rejects_out_of_range_rtt_gate() {
        let mut t = make_dual_relay_tunnel(vec!["127.0.0.1:4433", "127.0.0.1:4434"]);
        t.max_rtt_failback_increase_ms = Some(10_000);
        let err = validate_tunnel(&t).unwrap_err().to_string();
        assert!(
            err.contains("max_rtt_failback_increase_ms must be <= 5000"),
            "got: {err}"
        );
    }

    #[test]
    fn dual_relay_accepts_rtt_gate_at_bound() {
        let mut t = make_dual_relay_tunnel(vec!["127.0.0.1:4433", "127.0.0.1:4434"]);
        t.max_rtt_failback_increase_ms = Some(5000);
        validate_tunnel(&t).unwrap();
    }

    #[test]
    fn legacy_relay_addr_still_accepted() {
        use crate::tunnel::config::{TunnelDirection, TunnelProtocol};
        let mut t = make_test_tunnel(
            "legacy",
            "127.0.0.1:9000",
            TunnelProtocol::Udp,
            TunnelDirection::Ingress,
        );
        t.relay_addrs = vec![];
        t.relay_addr = Some("127.0.0.1:4433".to_string());
        t.tunnel_encryption_key = Some("a".repeat(64));
        validate_tunnel(&t).unwrap();
    }

    // --- SSM (RFC 3678) source-specific multicast helper tests ---

    #[test]
    fn ssm_source_none_is_always_ok() {
        assert!(validate_ssm_source("239.1.1.1:5000", None, "test").is_ok());
        assert!(validate_ssm_source("0.0.0.0:5000", None, "test").is_ok());
        assert!(validate_ssm_source("[ff7e::1]:5000", None, "test").is_ok());
    }

    #[test]
    fn ssm_v4_unicast_source_accepted() {
        validate_ssm_source("232.1.2.3:5000", Some("10.0.0.5"), "v4-ssm").unwrap();
    }

    #[test]
    fn ssm_v6_unicast_source_accepted() {
        validate_ssm_source("[ff3e::1]:5000", Some("2001:db8::5"), "v6-ssm").unwrap();
    }

    #[test]
    fn ssm_source_rejected_on_unicast_bind() {
        let err = validate_ssm_source("0.0.0.0:5000", Some("10.0.0.5"), "ctx")
            .unwrap_err()
            .to_string();
        assert!(err.contains("only valid when bind_addr is multicast"), "got: {err}");
    }

    #[test]
    fn ssm_multicast_source_rejected() {
        let err = validate_ssm_source("232.1.2.3:5000", Some("232.1.2.4"), "ctx")
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be a unicast address"), "got: {err}");
    }

    #[test]
    fn ssm_family_mismatch_rejected() {
        let err = validate_ssm_source("232.1.2.3:5000", Some("2001:db8::5"), "ctx")
            .unwrap_err()
            .to_string();
        assert!(err.contains("same address family"), "got: {err}");
    }

    #[test]
    fn bond_quic_leg_pinning_fields_roundtrip_and_validate() {
        use crate::config::models::BondPathTransportConfig;
        // Exact shape gen-bond-variants.py emits for a source-bound QUIC
        // client leg (TRM500) — proves serde field names match the model.
        let client_json = serde_json::json!({
            "type": "quic", "role": "client", "addr": "111.118.193.172:7400",
            "server_name": "edge6", "tls": {"mode": "self_signed"}, "bind": "10.185.46.37:0"
        });
        let leg: BondPathTransportConfig = serde_json::from_value(client_json).unwrap();
        match &leg {
            BondPathTransportConfig::Quic { bind, interface, .. } => {
                assert_eq!(bind.as_deref(), Some("10.185.46.37:0"));
                assert!(interface.is_none());
            }
            _ => panic!("expected quic leg"),
        }
        super::validate_bond_path_transport(&leg, true, "trm500").unwrap();

        // Interface-pinned QUIC client leg (OTD500 shape) also validates.
        let iface_json = serde_json::json!({
            "type": "quic", "role": "client", "addr": "111.118.193.172:7401",
            "server_name": "edge6", "tls": {"mode": "self_signed"}, "interface": "eno4"
        });
        let leg2: BondPathTransportConfig = serde_json::from_value(iface_json).unwrap();
        super::validate_bond_path_transport(&leg2, true, "otd500").unwrap();

        // `bind` on a server-role leg is rejected (client-only).
        let bad_json = serde_json::json!({
            "type": "quic", "role": "server", "addr": "0.0.0.0:7400",
            "tls": {"mode": "self_signed"}, "bind": "0.0.0.0:0"
        });
        let bad: BondPathTransportConfig = serde_json::from_value(bad_json).unwrap();
        let err = super::validate_bond_path_transport(&bad, false, "srv")
            .unwrap_err()
            .to_string();
        assert!(err.contains("client-only"), "got: {err}");
    }

    // ── Relayed bonded leg (loopback-free in-process bridge) ──────────────

    #[test]
    fn bond_relay_leg_serde_and_structural_validation() {
        use crate::config::models::BondPathTransportConfig;
        // Canonical relay leg the manager wizard emits (bond-keyed bond, so the
        // leg carries NO tunnel_encryption_key — the single layer is the bond).
        let j = serde_json::json!({
            "type": "relay",
            "tunnel_id": "550e8400-e29b-41d4-a716-446655440000",
            "relay_addrs": ["relay.example.com:7000", "203.0.113.9:7000"]
        });
        let leg: BondPathTransportConfig = serde_json::from_value(j).unwrap();
        assert!(matches!(leg, BondPathTransportConfig::Relay { .. }));
        // Valid on BOTH sides (both ends dial out to the relay).
        super::validate_bond_path_transport(&leg, true, "leg-a").unwrap();
        super::validate_bond_path_transport(&leg, false, "leg-a").unwrap();
        // Stats label + no local-port registration (the bridge dials out).
        assert_eq!(
            crate::engine::input_bonded::bond_transport_label(&leg),
            "relay"
        );
        assert!(
            super::bond_path_bind_addr(&leg, true).is_none(),
            "relay leg pins no local listen port"
        );
        // Duplicate relay address rejected.
        let dup: BondPathTransportConfig = serde_json::from_value(serde_json::json!({
            "type": "relay", "tunnel_id": "550e8400-e29b-41d4-a716-446655440000",
            "relay_addrs": ["1.2.3.4:7000", "1.2.3.4:7000"]
        }))
        .unwrap();
        let e = super::validate_bond_path_transport(&dup, true, "x")
            .unwrap_err()
            .to_string();
        assert!(e.contains("duplicate relay address"), "got: {e}");
    }

    #[test]
    fn bond_relay_leg_rejects_bad_uuid_and_empty_addrs() {
        use crate::config::models::BondPathTransportConfig;
        let bad_uuid: BondPathTransportConfig = serde_json::from_value(serde_json::json!({
            "type": "relay", "tunnel_id": "not-a-uuid", "relay_addrs": ["1.2.3.4:7000"]
        }))
        .unwrap();
        let e = super::validate_bond_path_transport(&bad_uuid, true, "x")
            .unwrap_err()
            .to_string();
        assert!(e.contains("invalid tunnel_id"), "got: {e}");

        let no_addr: BondPathTransportConfig = serde_json::from_value(serde_json::json!({
            "type": "relay", "tunnel_id": "550e8400-e29b-41d4-a716-446655440000", "relay_addrs": []
        }))
        .unwrap();
        let e = super::validate_bond_path_transport(&no_addr, true, "x")
            .unwrap_err()
            .to_string();
        assert!(e.contains("at least one relay address"), "got: {e}");
    }

    #[test]
    fn bond_relay_leg_gateway_requires_source_and_interface() {
        use crate::config::models::BondPathTransportConfig;
        // gateway without source → reject.
        let g: BondPathTransportConfig = serde_json::from_value(serde_json::json!({
            "type": "relay", "tunnel_id": "550e8400-e29b-41d4-a716-446655440000",
            "relay_addrs": ["1.2.3.4:7000"], "gateway": "192.168.10.1"
        }))
        .unwrap();
        let e = super::validate_bond_path_transport(&g, true, "x")
            .unwrap_err()
            .to_string();
        assert!(e.contains("requires `source`"), "got: {e}");

        // gateway + source + interface, gateway inside source subnet → ok, both sides.
        let ok: BondPathTransportConfig = serde_json::from_value(serde_json::json!({
            "type": "relay", "tunnel_id": "550e8400-e29b-41d4-a716-446655440000",
            "relay_addrs": ["1.2.3.4:7000"], "gateway": "192.168.10.1",
            "source": "192.168.10.2/24", "interface": "eno4"
        }))
        .unwrap();
        super::validate_bond_path_transport(&ok, true, "x").unwrap();
        super::validate_bond_path_transport(&ok, false, "x").unwrap();

        // source without gateway → reject (only meaningful with gateway).
        let s: BondPathTransportConfig = serde_json::from_value(serde_json::json!({
            "type": "relay", "tunnel_id": "550e8400-e29b-41d4-a716-446655440000",
            "relay_addrs": ["1.2.3.4:7000"], "source": "192.168.10.2/24"
        }))
        .unwrap();
        let e = super::validate_bond_path_transport(&s, true, "x")
            .unwrap_err()
            .to_string();
        assert!(e.contains("only meaningful with `gateway`"), "got: {e}");
    }

    #[test]
    fn bond_relay_fail_closed_encryption_invariant() {
        use crate::config::models::BondPathTransportConfig;
        let relay = |tunnel_key: Option<&str>| -> BondPathTransportConfig {
            let mut v = serde_json::json!({
                "type": "relay", "tunnel_id": "550e8400-e29b-41d4-a716-446655440000",
                "relay_addrs": ["1.2.3.4:7000"]
            });
            if let Some(k) = tunnel_key {
                v["tunnel_encryption_key"] = serde_json::json!(k);
            }
            serde_json::from_value(v).unwrap()
        };
        let key = "a".repeat(64);

        // BOTH layers → reject (double-encrypt / mismatch footgun).
        let e = super::validate_relay_leg_encryption(true, &relay(Some(&key)), "ctx", "p")
            .unwrap_err()
            .to_string();
        assert!(e.contains("EXACTLY ONE"), "both → reject: {e}");

        // NEITHER layer → reject (cleartext over the public relay).
        let e = super::validate_relay_leg_encryption(false, &relay(None), "ctx", "p")
            .unwrap_err()
            .to_string();
        assert!(e.contains("in the clear"), "neither → reject: {e}");

        // Exactly one layer → OK, either way.
        super::validate_relay_leg_encryption(true, &relay(None), "ctx", "p").unwrap();
        super::validate_relay_leg_encryption(false, &relay(Some(&key)), "ctx", "p").unwrap();

        // Non-relay legs are unaffected by the relay rule.
        let udp: BondPathTransportConfig = serde_json::from_value(serde_json::json!({
            "type": "udp", "bind": "0.0.0.0:7400"
        }))
        .unwrap();
        super::validate_relay_leg_encryption(false, &udp, "ctx", "p").unwrap();
    }

    #[test]
    fn bonded_input_output_relay_leg_end_to_end_validation() {
        // bond-keyed + leg has NO tunnel key → exactly one layer → accepted.
        let bond_key = "b".repeat(64);
        let cfg: crate::config::models::BondedInputConfig =
            serde_json::from_value(serde_json::json!({
                "bond_flow_id": 42,
                "encryption_key": bond_key,
                "paths": [{
                    "id": 0, "name": "relay-leg",
                    "transport": {
                        "type": "relay",
                        "tunnel_id": "550e8400-e29b-41d4-a716-446655440000",
                        "relay_addrs": ["relay.example.com:7000"]
                    }
                }]
            }))
            .unwrap();
        super::validate_bonded_input(&cfg).expect("bond-keyed relay input validates");

        // bond-keyed + leg ALSO carries a tunnel key → double-encrypt → rejected.
        let cfg: crate::config::models::BondedOutputConfig =
            serde_json::from_value(serde_json::json!({
                "id": "o1", "name": "bond", "bond_flow_id": 42,
                "encryption_key": bond_key,
                "paths": [{
                    "id": 0, "name": "relay-leg",
                    "transport": {
                        "type": "relay",
                        "tunnel_id": "550e8400-e29b-41d4-a716-446655440000",
                        "relay_addrs": ["relay.example.com:7000"],
                        "tunnel_encryption_key": "c".repeat(64)
                    }
                }]
            }))
            .unwrap();
        let e = super::validate_bonded_output(&cfg).unwrap_err().to_string();
        assert!(e.contains("EXACTLY ONE"), "double-encrypt relay output rejected: {e}");
    }

    #[test]
    fn bonded_udp_leg_remote_accepts_hostname_or_ip() {
        // A DIRECT UDP leg dialing a DNS hostname (the public-IP / port-forward
        // case) must validate — the name is resolved at dial time, not at config
        // load. Previously rejected by a strict SocketAddr parse.
        let cfg: crate::config::models::BondedOutputConfig =
            serde_json::from_value(serde_json::json!({
                "id": "o1", "name": "bond", "bond_flow_id": 42,
                "encryption_key": "b".repeat(64),
                "paths": [{
                    "id": 1, "name": "leg-hostname",
                    "transport": { "type": "udp", "remote": "home.rezabase.com:7402" }
                }]
            }))
            .unwrap();
        super::validate_bonded_output(&cfg).expect("hostname remote on a bonded UDP leg validates");

        // An IP literal still validates.
        let cfg: crate::config::models::BondedOutputConfig =
            serde_json::from_value(serde_json::json!({
                "id": "o2", "name": "bond", "bond_flow_id": 42,
                "encryption_key": "b".repeat(64),
                "paths": [{
                    "id": 1, "name": "leg-ip",
                    "transport": { "type": "udp", "remote": "203.0.113.5:7402" }
                }]
            }))
            .unwrap();
        super::validate_bonded_output(&cfg).expect("IP remote on a bonded UDP leg validates");

        // A remote with no port is still rejected (host:port required).
        let cfg: crate::config::models::BondedOutputConfig =
            serde_json::from_value(serde_json::json!({
                "id": "o3", "name": "bond", "bond_flow_id": 42,
                "encryption_key": "b".repeat(64),
                "paths": [{
                    "id": 1, "name": "leg-bad",
                    "transport": { "type": "udp", "remote": "no-port-here" }
                }]
            }))
            .unwrap();
        assert!(
            super::validate_bonded_output(&cfg).is_err(),
            "a bonded UDP leg remote without a port is rejected"
        );
    }

    #[test]
    fn bonded_quic_leg_addr_hostname_out_but_unspecified_bind_in() {
        // Sender (output) QUIC leg dials `addr` → hostname must validate.
        let cfg: crate::config::models::BondedOutputConfig =
            serde_json::from_value(serde_json::json!({
                "id": "o1", "name": "bond", "bond_flow_id": 7,
                "encryption_key": "b".repeat(64),
                "paths": [{
                    "id": 1, "name": "quic-out",
                    "transport": {
                        "type": "quic", "role": "client",
                        "addr": "relay.example.com:7400", "server_name": "relay.example.com",
                        "tls": { "mode": "self_signed" }
                    }
                }]
            }))
            .unwrap();
        super::validate_bonded_output(&cfg).expect("QUIC sender hostname addr validates");

        // Receiver (input) QUIC leg BINDS `addr` → the all-interfaces bind
        // (0.0.0.0:port) must still validate. Regression guard: gating the
        // hostname relaxation on sender_mode keeps this legal.
        let cfg: crate::config::models::BondedInputConfig =
            serde_json::from_value(serde_json::json!({
                "bond_flow_id": 7,
                "encryption_key": "b".repeat(64),
                "paths": [{
                    "id": 0, "name": "quic-in",
                    "transport": {
                        "type": "quic", "role": "server",
                        "addr": "0.0.0.0:7400",
                        "tls": { "mode": "self_signed" }
                    }
                }]
            }))
            .unwrap();
        super::validate_bonded_input(&cfg).expect("QUIC server 0.0.0.0 bind validates");
    }

    // ── SDI (DeckLink) input ──────────────────────────────────────────────

    fn sdi_config(
        pixel_format: &str,
        codec: &str,
        chroma: Option<&str>,
        bit_depth: Option<u8>,
    ) -> crate::config::models::SdiInputConfig {
        serde_json::from_value(serde_json::json!({
            "device": "DeckLink Quad (1)",
            "format": "auto",
            "pixel_format": pixel_format,
            "audio_channels": 2,
            "video_encode": {
                "codec": codec,
                "bitrate_kbps": 10000,
                "chroma": chroma,
                "bit_depth": bit_depth,
            }
        }))
        .expect("SDI config fixture must deserialize")
    }

    /// The capture format, not the encoder, is what bounds SDI to 8-bit.
    /// `v210` capture would lift this, but its unpacker is unwritten — so
    /// refuse at config load rather than with a runtime Critical mid-show.
    #[test]
    fn sdi_rejects_ten_bit_before_the_flow_starts() {
        let e = super::validate_sdi_input(&sdi_config("v210", "h264_nvenc", None, None))
            .unwrap_err()
            .to_string();
        assert!(e.contains("v210"), "v210 rejected with a useful message: {e}");

        // 10-bit is refused whatever the build. Which encoder backends are
        // compiled in is not this test's business, so pin the *reason* only
        // when the identical config at 8-bit is accepted — then bit_depth is
        // the only thing that changed. On a build without the NVENC backend
        // the config is still refused, just for the earlier reason.
        let eight = sdi_config("uyvy422", "hevc_nvenc", Some("yuv420p"), None);
        let ten = sdi_config("uyvy422", "hevc_nvenc", Some("yuv420p"), Some(10));
        let e = super::validate_sdi_input(&ten).unwrap_err().to_string();
        if super::validate_sdi_input(&eight).is_ok() {
            assert!(e.contains("bit_depth"), "10-bit rejected for the right reason: {e}");
        }

        // 4:4:4 has no path out of an 8-bit 4:2:2 capture either — same guard,
        // pinning the reason only where the codec's backend is compiled in.
        let base = sdi_config("uyvy422", "x264", None, None);
        let cfg444 = sdi_config("uyvy422", "x264", Some("yuv444p"), None);
        let e = super::validate_sdi_input(&cfg444).unwrap_err().to_string();
        if super::validate_sdi_input(&base).is_ok() {
            assert!(e.contains("chroma"), "yuv444p rejected for the right reason: {e}");
        }
    }

    /// SDI must stay **encoder-agnostic**: it reuses the shared host-capability
    /// resolver, so at 8-bit it must accept exactly the codecs the generic
    /// encoder validator accepts — no more, no fewer. A regression here would
    /// silently strand CPU-only or Intel/AMD hosts on an NVIDIA-shaped path.
    ///
    /// Asserting *agreement with `validate_video_encode`* rather than a fixed
    /// pass-list keeps this honest across builds: an uncompiled backend is
    /// rightly rejected ("rebuild with video-encoder-x265"), and that rejection
    /// must come from the encoder validator, never from SDI.
    #[test]
    fn sdi_adds_no_encoder_restriction_at_eight_bit() {
        for codec in [
            "x264",
            "x265",
            "h264_nvenc",
            "hevc_nvenc",
            "h264_qsv",
            "hevc_qsv",
            "h264_vaapi",
            "hevc_vaapi",
            "h264_auto",
            "hevc_auto",
        ] {
            for chroma in [None, Some("yuv420p"), Some("yuv422p")] {
                let cfg = sdi_config("uyvy422", codec, chroma, None);
                let sdi_ok = super::validate_sdi_input(&cfg).is_ok();
                let generic_ok = super::validate_video_encode(&cfg.video_encode, "t").is_ok();
                assert_eq!(
                    sdi_ok, generic_ok,
                    "SDI must neither add nor drop an encoder restriction: \
                     codec={codec} chroma={chroma:?} (sdi={sdi_ok}, generic={generic_ok})",
                );
            }
        }
    }

    /// The `*_auto` strings are how a CPU-only or Intel/AMD host gets a working
    /// SDI flow without knowing the GPU. They must always validate — they are
    /// resolved per-host at flow start, never at config load.
    #[test]
    fn sdi_accepts_auto_encoder_selection() {
        for codec in ["h264_auto", "hevc_auto"] {
            let cfg = sdi_config("uyvy422", codec, Some("yuv420p"), None);
            // Assert *agreement with the generic validator*, not `is_ok()`:
            // whether `*_auto` resolves on this build is that validator's
            // call, and a build with no encoder backend compiled in refuses
            // it honestly. What SDI must never do is add a restriction of
            // its own on top.
            assert_eq!(
                super::validate_sdi_input(&cfg).is_ok(),
                super::validate_video_encode(&cfg.video_encode, "t").is_ok(),
                "SDI must neither add nor drop a restriction on {codec}",
            );
        }
    }

    #[test]
    fn sdi_rejects_bad_device_and_audio_channels() {
        let mut cfg = sdi_config("uyvy422", "x264", None, None);
        cfg.device = "  ".into();
        assert!(
            super::validate_sdi_input(&cfg).is_err(),
            "empty device rejected"
        );

        let mut cfg = sdi_config("uyvy422", "x264", None, None);
        cfg.audio_channels = 4; // SDI embedded audio is 2 / 8 / 16, or 0
        let e = super::validate_sdi_input(&cfg).unwrap_err().to_string();
        assert!(e.contains("audio_channels"), "4ch rejected: {e}");
    }

    fn sdi_output(offset: i32) -> crate::config::models::SdiOutputConfig {
        crate::config::models::SdiOutputConfig {
            id: "o1".into(),
            name: "SDI out".into(),
            active: true,
            group: None,
            device: "DeckLink Quad (1)".into(),
            mode: "Hi50".into(),
            pixel_format: "uyvy422".into(),
            audio_channels: 2,
            program_number: None,
            scte35_injection: false,
            audio_offset_ms: offset,
        }
    }

    #[test]
    fn sdi_output_audio_offset_bounds() {
        // The ±1000 ms A/V-sync trim: endpoints valid, one past is rejected.
        assert!(super::validate_sdi_output(&sdi_output(0)).is_ok());
        assert!(super::validate_sdi_output(&sdi_output(1000)).is_ok());
        assert!(super::validate_sdi_output(&sdi_output(-1000)).is_ok());
        let e = super::validate_sdi_output(&sdi_output(1001)).unwrap_err().to_string();
        assert!(e.contains("audio_offset_ms"), "+1001 ms rejected: {e}");
        let e = super::validate_sdi_output(&sdi_output(-1001)).unwrap_err().to_string();
        assert!(e.contains("audio_offset_ms"), "-1001 ms rejected: {e}");
    }

    /// `"auto"` is the whole point of the field — the card detects the source
    /// raster, and a forced mode that mismatches gives bars + no signal. It
    /// must survive any tightening of the shape check.
    ///
    /// The accept side asserts *agreement with `validate_video_encode`* rather
    /// than `is_ok()`: whether the fixture's encoder backend is compiled in is
    /// not this test's business, and a valid `format` must add no verdict of
    /// its own either way.
    #[test]
    fn sdi_format_accepts_auto_and_fourcc_but_not_typos() {
        for format in ["auto", "AUTO", "Hi50", "Hp25", "ntsc", "2k24"] {
            let mut cfg = sdi_config("uyvy422", "x264", None, None);
            cfg.format = format.into();
            assert_eq!(
                super::validate_sdi_input(&cfg).is_ok(),
                super::validate_video_encode(&cfg.video_encode, "t").is_ok(),
                "format {format:?} must add no restriction of its own",
            );
        }
        // A mode is a literal FourCC, so anything that is not 4 chars cannot
        // name one — catch it at load rather than at open. These must fail on
        // `format` specifically, whatever the encoder validator would say.
        for format in ["Hi5", "Hi500", "1080i50", "", "auto "] {
            let mut cfg = sdi_config("uyvy422", "x264", None, None);
            cfg.format = format.into();
            let e = super::validate_sdi_input(&cfg).unwrap_err().to_string();
            assert!(e.contains("format"), "format {format:?} rejected: {e}");
        }
    }

    /// `device` is an SDK display name, not an ID: it carries spaces and
    /// parens, so only its length is checkable. The bound is what enumeration
    /// can return — a longer string names nothing that exists.
    #[test]
    fn sdi_device_length_is_capped_on_input_and_output() {
        let long = "D".repeat(257);

        let mut cfg = sdi_config("uyvy422", "x264", None, None);
        cfg.device = long.clone();
        let e = super::validate_sdi_input(&cfg).unwrap_err().to_string();
        assert!(e.contains("device"), "257-char input device rejected: {e}");

        let mut cfg = sdi_output(0);
        cfg.device = long;
        let e = super::validate_sdi_output(&cfg).unwrap_err().to_string();
        assert!(e.contains("device"), "257-char output device rejected: {e}");

        // The real names are far shorter than the cap; 256 stays legal — and
        // the cap is the only thing this asserts, so defer the encoder verdict
        // to the encoder validator.
        let mut cfg = sdi_config("uyvy422", "x264", None, None);
        cfg.device = "D".repeat(256);
        assert_eq!(
            super::validate_sdi_input(&cfg).is_ok(),
            super::validate_video_encode(&cfg.video_encode, "t").is_ok(),
            "256 chars is the cap, not past it",
        );

        let mut cfg = sdi_output(0);
        cfg.device = "D".repeat(256);
        assert!(super::validate_sdi_output(&cfg).is_ok(), "256 chars is the cap, not past it");
    }

    // ── SDI device uniqueness ─────────────────────────────────────────────

    fn sdi_uniqueness_config(
        input_devices: &[(&str, &str)],
        output_devices: &[(&str, &str)],
    ) -> AppConfig {
        let mut config = AppConfig::default();
        for (id, device) in input_devices {
            let mut sdi = sdi_config("uyvy422", "x264", None, None);
            sdi.device = (*device).into();
            config.inputs.push(InputDefinition {
                active: true,
                group: None,
                id: (*id).to_string(),
                name: (*id).to_string(),
                config: InputConfig::Sdi(sdi),
            });
        }
        for (id, device) in output_devices {
            let mut out = sdi_output(0);
            out.id = (*id).to_string();
            out.device = (*device).into();
            config.outputs.push(OutputConfig::Sdi(out));
        }
        config
    }

    /// Two entities on one sub-device in the same direction cannot both hold
    /// it — the loser retries forever with nothing naming the holder.
    #[test]
    fn sdi_duplicate_device_is_reported_per_direction() {
        let config = sdi_uniqueness_config(
            &[("in-a", "DeckLink Quad (1)"), ("in-b", "DeckLink Quad (1)")],
            &[],
        );
        let dupes = super::sdi_duplicate_claims(&config);
        assert_eq!(dupes.len(), 1, "one duplicate input claim: {dupes:?}");
        assert_eq!(dupes[0].device, "DeckLink Quad (1)");
        assert_eq!(dupes[0].direction, super::SdiDirection::Input);
        assert_eq!(dupes[0].prev_id, "in-a");
        assert_eq!(dupes[0].id, "in-b");

        // Same story on the playout handle.
        let config = sdi_uniqueness_config(
            &[],
            &[("out-a", "DeckLink Quad (2)"), ("out-b", "DeckLink Quad (2)")],
        );
        let dupes = super::sdi_duplicate_claims(&config);
        assert_eq!(dupes.len(), 1, "one duplicate output claim: {dupes:?}");
        assert_eq!(dupes[0].direction, super::SdiDirection::Output);
    }

    #[test]
    fn sdi_distinct_devices_do_not_collide() {
        let config = sdi_uniqueness_config(
            &[("in-a", "DeckLink Quad (1)"), ("in-b", "DeckLink Quad (2)")],
            &[("out-a", "DeckLink Quad (3)"), ("out-b", "DeckLink Quad (4)")],
        );
        assert!(
            super::sdi_duplicate_claims(&config).is_empty(),
            "four distinct sub-devices do not contend"
        );
    }

    /// An input and an output on one sub-device is verified working — the
    /// playout emerges on the pair partner's connector while the device's own
    /// connector carries the input. Flagging it would break a legal config.
    #[test]
    fn sdi_input_and_output_may_share_a_sub_device() {
        let config = sdi_uniqueness_config(
            &[("in-a", "DeckLink Quad (1)")],
            &[("out-a", "DeckLink Quad (1)")],
        );
        assert!(
            super::sdi_duplicate_claims(&config).is_empty(),
            "capture + playout on one sub-device is not a conflict"
        );
    }

    /// `device` is resolved by the shim with an exact `strcmp` against the SDK
    /// display name — there is no index form and no alias table. So `"1"` is
    /// not another spelling of `"DeckLink Quad (1)"`; it is a name that matches
    /// no device and opens nothing. Treating the two as one device would
    /// invent a contention that cannot happen and mask the real fault.
    #[test]
    fn sdi_device_identity_is_the_exact_sdk_name() {
        let config = sdi_uniqueness_config(
            &[("in-a", "DeckLink Quad (1)"), ("in-b", "1")],
            &[],
        );
        assert!(
            super::sdi_duplicate_claims(&config).is_empty(),
            "'1' and 'DeckLink Quad (1)' are different lookups, not one device"
        );

        // Case and whitespace are just as literal to strcmp.
        let config = sdi_uniqueness_config(
            &[
                ("in-a", "DeckLink Quad (1)"),
                ("in-b", "decklink quad (1)"),
                ("in-c", "DeckLink Quad (1) "),
            ],
            &[],
        );
        assert!(
            super::sdi_duplicate_claims(&config).is_empty(),
            "only a byte-identical name is the same device"
        );
    }

    // ── Display presentation lead (issue #104) ────────────────────────

    fn display_output_with_lead(
        lead: Option<u32>,
    ) -> crate::config::models::DisplayOutputConfig {
        let mut v = serde_json::json!({
            "id": "disp-1",
            "name": "Monitor wall 1",
            "device": "HDMI-A-1",
        });
        if let Some(l) = lead {
            v["present_lead_ms"] = serde_json::json!(l);
        }
        serde_json::from_value(v).expect("minimal display output parses")
    }

    /// The lead buys smoothness with display latency one for one, so it is
    /// bounded. `0` is explicitly meaningful — it is the documented way to
    /// opt a Rockchip node out of the per-decoder default — and must not be
    /// rejected alongside the out-of-range values.
    #[test]
    fn display_present_lead_ms_is_bounded_and_allows_zero() {
        for ok in [None, Some(0), Some(200), Some(1000)] {
            assert!(
                super::validate_display_output(&display_output_with_lead(ok)).is_ok(),
                "present_lead_ms {ok:?} should validate"
            );
        }
        let err = super::validate_display_output(&display_output_with_lead(Some(1001)))
            .expect_err("1001 is out of range");
        assert!(
            err.to_string().contains("present_lead_ms"),
            "error should name the offending field, got: {err}"
        );
    }

    /// A config carrying the field must round-trip it. The manager replays a
    /// cached copy of the node's config on push, so a field that serialises
    /// away is a knob the operator sets once and silently loses.
    #[test]
    fn display_present_lead_ms_survives_a_config_round_trip() {
        let cfg = display_output_with_lead(Some(120));
        let json = serde_json::to_string(&cfg).expect("serialise");
        let back: crate::config::models::DisplayOutputConfig =
            serde_json::from_str(&json).expect("deserialise");
        assert_eq!(back.present_lead_ms, Some(120));

        // Unset stays absent rather than materialising as 0, which would
        // pin every RKMPP output to "no lead" on the first round trip.
        let unset = display_output_with_lead(None);
        let json = serde_json::to_string(&unset).expect("serialise");
        assert!(
            !json.contains("present_lead_ms"),
            "unset must not serialise, got: {json}"
        );
    }
    // ───────────────────── mosaic tile ceiling ─────────────────────

    #[cfg(feature = "multiviewer")]
    fn mosaic_with_tiles(n: usize) -> crate::config::models::MosaicInputConfig {
        use crate::config::models::{MosaicInputConfig, MosaicTileConfig};
        MosaicInputConfig {
            width: 1920,
            height: 1080,
            fps: 25,
            video_bitrate_kbps: 8000,
            codec: "h264_auto".into(),
            // Every tile is 16x16 at the origin. Overlap is legal — z-order is
            // what PiP is built from — so this isolates the count from geometry.
            tiles: (0..n)
                .map(|i| MosaicTileConfig {
                    id: format!("t{i}"),
                    source_input_id: None,
                    x: 0,
                    y: 0,
                    width: 16,
                    height: 16,
                    z: 0,
                    label: String::new(),
                })
                .collect(),
        }
    }

    /// The ceiling is enforced, and one below it is not.
    ///
    /// Both halves matter. A cap that also refuses the largest legal wall is a
    /// worse defect than no cap, and geometry is deliberately held constant
    /// here so a failure can only be about the count.
    #[cfg(feature = "multiviewer")]
    #[test]
    fn a_mosaic_is_capped_at_sixty_four_tiles() {
        assert!(
            super::validate_mosaic_input(&mosaic_with_tiles(super::MAX_MOSAIC_TILES)).is_ok(),
            "exactly {} tiles must be accepted",
            super::MAX_MOSAIC_TILES
        );
        let err = super::validate_mosaic_input(&mosaic_with_tiles(super::MAX_MOSAIC_TILES + 1))
            .expect_err("one over the cap must be refused");
        let msg = err.to_string();
        assert!(
            msg.contains("65") && msg.contains("64"),
            "the refusal must name both the cap and what was asked for, got: {msg}"
        );
    }

    /// An SRT input pair takes `path_differential_ms` in the RTP input's
    /// range, 5..=2000, and nothing outside it.
    #[test]
    fn srt_input_path_differential_is_bounded() {
        use crate::config::models::InputConfig;
        let input = |ms: u32| -> InputConfig {
            serde_json::from_value(serde_json::json!({
                "type": "srt", "mode": "listener", "local_addr": "0.0.0.0:9000",
                "redundancy": {
                    "mode": "listener", "local_addr": "0.0.0.0:9001",
                    "path_differential_ms": ms
                }
            }))
            .expect("SRT input fixture")
        };
        for ms in [5, 200, 2000] {
            assert!(validate_input(&input(ms)).is_ok(), "{ms} ms is in range");
        }
        for ms in [0, 4, 2001] {
            let err = validate_input(&input(ms)).expect_err("out of range");
            assert!(err.to_string().contains("path_differential_ms must be in 5..=2000"), "{err}");
        }
    }

    /// The hold is the input merger's. An SRT output shares the redundancy
    /// block, merges nothing and would silently ignore it, so it is refused
    /// there whatever its value.
    #[test]
    fn srt_output_refuses_path_differential() {
        use crate::config::models::OutputConfig;
        let output = |red: serde_json::Value| -> OutputConfig {
            serde_json::from_value(serde_json::json!({
                "type": "srt", "id": "out-1", "name": "out-1",
                "mode": "caller", "remote_addr": "192.0.2.1:9000",
                "redundancy": red
            }))
            .expect("SRT output fixture")
        };
        let leg2 = serde_json::json!({ "mode": "caller", "remote_addr": "192.0.2.2:9000" });
        assert!(validate_output(&output(leg2.clone())).is_ok());
        let mut held = leg2;
        held["path_differential_ms"] = serde_json::json!(200);
        let err = validate_output(&output(held)).expect_err("refused on an output");
        let msg = err.to_string();
        assert!(
            msg.contains("out-1") && msg.contains("path_differential_ms applies only to an SRT input"),
            "{msg}"
        );
    }

    fn rtsp_input(extra: serde_json::Value) -> crate::config::models::InputConfig {
        let mut v = serde_json::json!({"type": "rtsp", "rtsp_url": "rtsp://camera.local:554/stream1"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v).expect("RTSP input fixture")
    }

    fn rtsp_def(id: &str, extra: serde_json::Value) -> InputDefinition {
        let mut v = serde_json::json!({
            "id": id, "name": id, "type": "rtsp", "rtsp_url": "rtsp://camera.local:554/stream1"
        });
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v).expect("RTSP input definition fixture")
    }

    /// The RTSP client speaks no TLS, so an rtsps:// input retried every
    /// `reconnect_delay_secs` for good. An edit naming the input refuses it,
    /// naming the scheme that works; a whole config keeps it, since refused
    /// there it stopped the node at boot (`repair_rtsp_inputs` warns).
    #[test]
    fn rtsps_is_refused_by_an_edit_and_kept_by_a_whole_config() {
        let def = rtsp_def("cam", serde_json::json!({"rtsp_url": "rtsps://camera.local:322/s"}));
        let err = validate_input_edit(&def).expect_err("rtsps:// must be refused");
        let msg = err.to_string();
        assert!(msg.contains("rtsps://") && msg.contains("not supported") && msg.contains("use rtsp://"), "{msg}");
        validate_input_definition(&def).expect("what a whole config checks keeps it");
        validate_input_edit(&rtsp_def("cam", serde_json::json!({}))).expect("rtsp://");
        let err = validate_input(&rtsp_input(serde_json::json!({"rtsp_url": "http://camera.local/s"})))
            .expect_err("another scheme is refused");
        assert!(err.to_string().contains("must start with rtsp://"), "{err}");
    }

    /// `timeout_secs` bounds the session setup and the wait for media:
    /// 1..=300, the manager form's range. 0 would give up on every attempt
    /// before it began. A whole config has it repaired first
    /// (`repair_rtsp_inputs`).
    #[test]
    fn rtsp_input_timeout_secs_is_bounded() {
        for secs in [1, 10, 300] {
            assert!(validate_input(&rtsp_input(serde_json::json!({"timeout_secs": secs}))).is_ok(), "{secs} s");
        }
        for secs in [0, 301] {
            let err = validate_input(&rtsp_input(serde_json::json!({"timeout_secs": secs})))
                .expect_err("out of range");
            assert!(err.to_string().contains("timeout_secs must be between 1 and 300"), "{err}");
        }
    }

    /// An edit refuses an `rtsp_url` url::Url cannot read — an unencoded
    /// `#` in a password ahead of a letter is read as a port that is not
    /// one — telling the user to percent-encode or use the username and
    /// password fields, and never printing the password. A URL url::Url
    /// reads is accepted, whatever it reads of the userinfo: an `@` in a
    /// path or query (`rtsp://cam/live?x@y`, `rtsp://mediaserver/live/cam@1`,
    /// `rtsp://user:pw@cam/stream@1`) and a password read as a port
    /// (`rtsp://admin:1234#5@cam/live`) are the same text, and the first
    /// plays as meant, so an edit of an input holding one is not refused —
    /// the input warns of the second when it starts
    /// (`input_rtsp::userinfo_may_be_misread`).
    #[test]
    fn an_edit_refuses_only_an_rtsp_url_the_parser_cannot_read() {
        for (url, secret) in [
            ("rtsp://admin:pa#ss@camera.local/live", "pa#ss"),
            ("rtsp://admin:pa/ss@camera.local/live", "pa/ss"),
        ] {
            let def = rtsp_def("cam", serde_json::json!({ "rtsp_url": url }));
            let msg = validate_input_edit(&def).expect_err(url).to_string();
            assert!(msg.contains("percent-encode") && msg.contains("username and password fields"), "{msg}");
            assert!(!msg.contains(secret), "{msg}");
            validate_input_definition(&def).expect("what a whole config checks keeps it");
        }
        for url in [
            "rtsp://admin:s3cret@camera.local/live",
            "rtsp://admin:1234%235@camera.local/live",
            "rtsp://ad%40min:p%2Fss@camera.local/live",
            "rtsp://cam/live?x@y",
            "rtsp://mediaserver/live/cam@1",
            "rtsp://user:pw@cam/stream@1",
            "rtsp://admin:1234#5@cam/live",
            "rtsp://admin:1234/x@camera.local/live",
            "rtsp://admin:5555?q@camera.local/live",
        ] {
            validate_input_edit(&rtsp_def("cam", serde_json::json!({ "rtsp_url": url }))).expect(url);
        }
    }

    /// A whole config an earlier release accepted — RTSP `timeout_secs` 0
    /// and 600, which it read nowhere, an `rtsps://` input and a URL
    /// url::Url cannot read — validates once repaired: both timeouts set to
    /// 300 (0 bounded nothing, so it gets the most time the bound allows,
    /// not the least), the URLs kept, and each reported as a Warning
    /// `config` event naming the input. Only the timeouts count as a repair
    /// to write back. A password url::Url may misread is not a config
    /// matter: it is kept with no event here, and the input warns as it
    /// starts.
    #[test]
    fn a_whole_config_has_its_rtsp_inputs_repaired_or_warned_of() {
        let mut config = crate::config::models::AppConfig {
            inputs: vec![
                rtsp_def("zero", serde_json::json!({"timeout_secs": 0})),
                rtsp_def("long", serde_json::json!({"timeout_secs": 600})),
                rtsp_def("tls", serde_json::json!({"rtsp_url": "rtsps://cam:hunter2@camera.local/s"})),
                rtsp_def("bad", serde_json::json!({"rtsp_url": "rtsp://admin:pa#ss@camera.local/live"})),
                rtsp_def("hash", serde_json::json!({"rtsp_url": "rtsp://admin:1234#5@camera.local/live"})),
                rtsp_def("fine", serde_json::json!({"timeout_secs": 30})),
            ],
            ..Default::default()
        };
        let err = validate_config(&config).expect_err("refused as it stands");
        assert!(err.to_string().contains("timeout_secs"), "{err}");
        let repairs = repair_rtsp_inputs(&mut config);
        validate_config(&config).expect("a repaired config validates, rtsps:// and all");
        let timeouts: Vec<_> = repairs.timeouts.iter().map(|t| (t.input_id.as_str(), t.was, t.now)).collect();
        assert_eq!(timeouts, [("zero", 0, 300), ("long", 600, 300)]);
        let timeout = |id: &str| match &config.inputs.iter().find(|i| i.id == id).unwrap().config {
            InputConfig::Rtsp(r) => r.timeout_secs,
            _ => unreachable!(),
        };
        assert_eq!((timeout("zero"), timeout("long"), timeout("fine")), (300, 300, 30));
        use crate::engine::input_rtsp::RtspUrlProblem;
        assert_eq!(
            repairs.url_problems,
            [
                ("tls".to_string(), RtspUrlProblem::Rtsps),
                ("bad".to_string(), RtspUrlProblem::Unparseable(url::ParseError::InvalidPort)),
            ]
        );

        let (sender, mut events) = crate::manager::events::event_channel();
        repairs.report(&sender);
        let reported: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        let got: Vec<_> = reported
            .iter()
            .map(|e| (e.input_id.as_deref().unwrap(), e.details.as_ref().unwrap()["error_code"].as_str().unwrap()))
            .collect();
        assert_eq!(
            got,
            [
                ("zero", "rtsp_timeout_repaired"),
                ("long", "rtsp_timeout_repaired"),
                ("tls", "rtsps_unsupported"),
                ("bad", "rtsp_url_unparseable"),
            ]
        );
        for e in &reported {
            assert_eq!((e.severity, e.category.as_str()), (crate::manager::events::EventSeverity::Warning, "config"));
            assert!(!e.message.contains("hunter2") && !e.message.contains("pa#ss"), "{}", e.message);
        }
        assert_eq!(reported[0].details.as_ref().unwrap()["was"], 0);
        assert_eq!(reported[0].details.as_ref().unwrap()["now"], 300);

        let again = repair_rtsp_inputs(&mut config);
        assert!(again.is_empty() && again.url_problems.len() == 2, "nothing left to repair; the URLs still reported");
    }
}

#[cfg(test)]
mod output_delay_range_tests {
    //! edge#235: an output `delay` outside its documented range is refused
    //! where a write brings or changes it, never at load.
    use super::*;

    fn output(id: &str, delay: serde_json::Value) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "type": "udp", "dest_addr": "127.0.0.1:29940", "delay": delay
        }))
        .expect("output fixture")
    }

    fn refused(delay: serde_json::Value) -> String {
        validate_changed_output_delay(None, &output("o", delay))
            .expect_err("refused")
            .to_string()
    }

    #[test]
    fn each_mode_is_held_to_its_documented_range() {
        let taken = |delay: serde_json::Value| validate_changed_output_delay(None, &output("o", delay));
        for delay in [
            serde_json::json!({ "mode": "fixed", "ms": 0 }),
            serde_json::json!({ "mode": "fixed", "ms": 10_000 }),
            serde_json::json!({ "mode": "target_ms", "ms": 1 }),
            serde_json::json!({ "mode": "target_ms", "ms": 10_000 }),
            serde_json::json!({ "mode": "target_frames", "frames": 0.01 }),
            serde_json::json!({ "mode": "target_frames", "frames": 300.0, "fallback_ms": 10_000 }),
            serde_json::json!({ "mode": "target_frames", "frames": 3.0, "fallback_ms": 0 }),
        ] {
            assert!(taken(delay.clone()).is_ok(), "{delay}");
        }
        assert!(refused(serde_json::json!({ "mode": "fixed", "ms": 10_001 })).contains("0-10000 ms"));
        assert!(refused(serde_json::json!({ "mode": "target_ms", "ms": 0 })).contains("1-10000 ms"));
        assert!(refused(serde_json::json!({ "mode": "target_ms", "ms": 600_000 })).contains("1-10000 ms"));
        assert!(refused(serde_json::json!({ "mode": "target_frames", "frames": 0.0 })).contains("0.01-300"));
        assert!(refused(serde_json::json!({ "mode": "target_frames", "frames": 301.0 })).contains("0.01-300"));
        assert!(
            refused(serde_json::json!({ "mode": "target_frames", "frames": 3.0, "fallback_ms": 10_001 }))
                .contains("fallback_ms")
        );
    }

    /// A stored output keeps a delay an earlier release accepted through an
    /// edit that leaves it alone and through a whole config that carries it
    /// unchanged; changing it, or a new output with one, is refused. The
    /// load takes it.
    #[test]
    fn a_held_delay_is_judged_only_when_it_changes() {
        let held = output("held", serde_json::json!({ "mode": "fixed", "ms": 60_000 }));
        let mut renamed = held.clone();
        if let OutputConfig::Udp(c) = &mut renamed {
            c.name = "renamed".into();
        }
        assert!(validate_changed_output_delay(Some(&held), &renamed).is_ok());
        let changed = output("held", serde_json::json!({ "mode": "fixed", "ms": 60_001 }));
        assert!(validate_changed_output_delay(Some(&held), &changed).is_err());

        let old = AppConfig { outputs: vec![held.clone()], ..Default::default() };
        assert!(validate_config(&old).is_ok(), "the load is not stricter");
        let mut new = old.clone();
        new.device_name = Some("renamed".into());
        assert!(validate_changed_output_delays(&old, &new).is_ok());
        new.outputs.push(output("new", serde_json::json!({ "mode": "target_ms", "ms": 20_000 })));
        let err = validate_changed_output_delays(&old, &new).expect_err("refused").to_string();
        assert!(err.contains("Output 'new'"), "{err}");
    }
}
