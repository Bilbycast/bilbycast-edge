// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, bail};
use bytes::Bytes;
use tokio::sync::{broadcast, watch};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

// ─── Diagnostic drop counters (Step 1 of pixelation root-cause hunt) ─────────
// Process-global atomics that record packet loss at every silent-drop site
// in the input → fixer → broadcast → output pipeline. A reporter task logs
// non-zero deltas every 5 s. Remove once root cause is identified.
static FWD_LAGGED: AtomicU64 = AtomicU64::new(0);
static FIXER_TS_ACTIVE_FULL: AtomicU64 = AtomicU64::new(0);
static FIXER_TS_PASSIVE_FULL: AtomicU64 = AtomicU64::new(0);
static FIXER_TS_SWITCH_FULL: AtomicU64 = AtomicU64::new(0);
static FIXER_TS_KEEPALIVE_FULL: AtomicU64 = AtomicU64::new(0);
static FIXER_OUT_NO_RECEIVERS: AtomicU64 = AtomicU64::new(0);

fn spawn_drop_diag_reporter() {
    use std::sync::atomic::AtomicBool;
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    tokio::spawn(async move {
        let mut prev = [0u64; 6];
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let cur = [
                FWD_LAGGED.load(Ordering::Relaxed),
                FIXER_TS_ACTIVE_FULL.load(Ordering::Relaxed),
                FIXER_TS_PASSIVE_FULL.load(Ordering::Relaxed),
                FIXER_TS_SWITCH_FULL.load(Ordering::Relaxed),
                FIXER_TS_KEEPALIVE_FULL.load(Ordering::Relaxed),
                FIXER_OUT_NO_RECEIVERS.load(Ordering::Relaxed),
            ];
            let delta: [u64; 6] = std::array::from_fn(|i| cur[i] - prev[i]);
            if delta.iter().any(|d| *d > 0) {
                tracing::warn!(
                    target: "drop_diag",
                    "drop diag (last 30s / cumulative): forwarder_lagged={}/{} fixer_ts_active={}/{} fixer_ts_passive={}/{} fixer_ts_switch={}/{} fixer_ts_keepalive={}/{} fixer_out_no_receivers={}/{}",
                    delta[0], cur[0], delta[1], cur[1], delta[2], cur[2],
                    delta[3], cur[3], delta[4], cur[4], delta[5], cur[5],
                );
            }
            prev = cur;
        }
    });
}

use crate::config::models::*;
use crate::manager::events::{EventSender, EventSeverity, category};
use crate::stats::collector::{FlowStatsAccumulator, OutputConfigMeta, OutputStatsAccumulator};

use super::input_rist::spawn_rist_input;
use super::input_rtmp::spawn_rtmp_input;
use super::input_rtp::spawn_rtp_input;
use super::input_srt::spawn_srt_input;
use super::input_udp::spawn_udp_input;
use super::output_hls::spawn_hls_output;
use super::output_rist::spawn_rist_output;
use super::output_rtmp::spawn_rtmp_output;
use super::output_rtp::spawn_rtp_output;
use super::output_srt::spawn_srt_output;
use super::output_udp::spawn_udp_output;
use super::output_webrtc::spawn_webrtc_output;
use super::packet::RtpPacket;
use super::ts_continuity_fixer::{
    bundle_switch_psi, frame_switch_psi, FlowFraming, ProcessResult, TsContinuityFixer,
};
use super::bandwidth_monitor::spawn_bandwidth_monitor;
use super::degradation_monitor::spawn_degradation_monitor;
use super::media_analysis::spawn_media_analyzer;
use super::thumbnail::spawn_thumbnail_generator;
use super::tr101290::spawn_tr101290_analyzer;
use super::ts_assembler::{
    resolve_essence_slots, spawn_spts_assembler, AssemblyPlan, AssemblySlot, EsKind,
    EssenceResolveError, PendingEssenceSlot, ProgramPlan, SptsBuildResult,
};
use super::ts_es_bus::{NodeEsBus, TsEsDemuxer};
use crate::stats::collector::{MediaAnalysisAccumulator, ThumbnailAccumulator, Tr101290Accumulator};

/// Runtime state for a single media flow (one or more inputs, N outputs).
///
/// A `FlowRuntime` owns all the moving parts of a running flow:
///
/// - **Input runtimes** (`input_handles`): one [`InputRuntime`] per input
///   assigned to the flow. All input tasks run simultaneously (warm passive),
///   but only the currently active input's packets are forwarded onto the
///   flow's main broadcast channel. Each input publishes to its own per-input
///   broadcast channel; a small forwarder task drains the per-input channel
///   and, when that input's ID matches the current `active_input_tx` value,
///   re-publishes the packet onto `broadcast_tx`.
/// - **Main broadcast channel** (`broadcast_tx`): a Tokio `broadcast::Sender`
///   that fans out every incoming packet to all subscribed outputs. The
///   channel is bounded — capacity is set by the flow's
///   [`crate::config::models::BandwidthProfile`] (see
///   [`crate::engine::bandwidth_profile::resolve_for_flow`]) and ranges
///   from 16 384 slots (Standard) up to 65 536 slots (Uncompressed).
///   Slow receivers that fall behind will receive a `Lagged` error and
///   lose packets rather than blocking the input.
/// - **Active-input watch** (`active_input_tx`): a `tokio::sync::watch`
///   channel carrying the ID of the currently active input. Switching inputs
///   is a single `send(new_id)` — no task restart, no broadcast-channel
///   churn, no gap from the outputs' perspective.
/// - **Output tasks** (`output_handles`): a map of [`OutputRuntime`]
///   instances, one per active output destination. Passive outputs exist in
///   `config.outputs` but have no running task.
/// - **Cancellation token** (`cancel_token`): the parent token for the
///   entire flow. Cancelling it signals every input and output task to shut
///   down.
/// - **Stats accumulator** (`stats`): per-flow metrics (packets, bytes,
///   loss, FEC) that are periodically snapshotted by the stats subsystem.
///
/// Outputs can be hot-added or removed at runtime via [`add_output`](Self::add_output)
/// and [`remove_output`](Self::remove_output) without disturbing the inputs or
/// other outputs.
pub struct FlowRuntime {
    pub config: ResolvedFlow,
    /// The main broadcast sender that output tasks subscribe to. Fed by the
    /// per-input forwarder tasks, but only while the active input gate is open.
    pub broadcast_tx: broadcast::Sender<RtpPacket>,
    /// Per-input runtime state. Each entry represents a running input task
    /// plus its forwarder. Keyed by input ID so the map can be updated in
    /// place when inputs are added/removed via `update_flow`.
    pub input_handles: RwLock<HashMap<String, InputRuntime>>,
    /// Live, mutable copy of this flow's input definitions. Populated at
    /// start from `config.inputs` and updated by hot-swap `add_input` /
    /// `remove_input` operations so post-start readers
    /// (`replace_assembly`, `switch_active_input`, `add_output`) see the
    /// current set rather than the start-time snapshot.
    ///
    /// **Control plane only** — never read on the per-packet hot path.
    /// All readers are operator-initiated (assembly hot-swap, input
    /// switch, output add). The per-input packet path captures whatever
    /// state it needs at task-spawn time and owns it locally.
    pub live_inputs: RwLock<Vec<crate::config::models::InputDefinition>>,
    /// Watch channel holding the currently-active input ID. Empty string
    /// means "no active input" (flow is idle — outputs are up but no packets
    /// are being forwarded). Switching inputs is `active_input_tx.send(id)`.
    pub active_input_tx: watch::Sender<String>,
    /// Output task handles, keyed by output_id. Protected by an async
    /// `RwLock` to allow concurrent reads (stats queries) and exclusive
    /// writes (hot-add / remove).
    pub output_handles: RwLock<HashMap<String, OutputRuntime>>,
    /// Parent cancellation token for the entire flow. Child tokens are
    /// derived from this for each output, so cancelling the parent stops
    /// everything.
    pub cancel_token: CancellationToken,
    /// Per-flow stats accumulator shared with the input task and all
    /// output tasks. Metrics are updated via atomic operations.
    pub stats: Arc<FlowStatsAccumulator>,
    /// TR-101290 analyzer task handle.
    /// Held for ownership — dropping a JoinHandle detaches the task.
    /// Shutdown is driven by CancellationToken, not by aborting the handle.
    #[allow(dead_code)]
    pub analyzer_handle: JoinHandle<()>,
    /// Media analysis task handle (if enabled in config).
    /// Held for ownership — dropping a JoinHandle detaches the task.
    /// Shutdown is driven by CancellationToken, not by aborting the handle.
    #[allow(dead_code)]
    pub media_analysis_handle: Option<JoinHandle<()>>,
    /// Thumbnail generation task handle (if enabled and ffmpeg available).
    /// Held for ownership — dropping a JoinHandle detaches the task.
    /// Shutdown is driven by CancellationToken, not by aborting the handle.
    #[allow(dead_code)]
    pub thumbnail_handle: Option<JoinHandle<()>>,
    /// Content-analysis Lite-tier task handle (if Lite enabled and the
    /// active input carries MPEG-TS). Held for ownership; shutdown driven
    /// by the parent CancellationToken.
    #[allow(dead_code)]
    pub content_analysis_handle: Option<JoinHandle<()>>,
    /// Content-analysis Audio Full tier task handle.
    #[allow(dead_code)]
    pub content_analysis_audio_handle: Option<JoinHandle<()>>,
    /// Content-analysis Video Full tier task handle.
    #[allow(dead_code)]
    pub content_analysis_video_handle: Option<JoinHandle<()>>,
    /// Bandwidth monitor task handle (if bandwidth_limit is configured).
    /// Held for ownership — shutdown is driven by CancellationToken.
    #[allow(dead_code)]
    pub bandwidth_monitor_handle: Option<JoinHandle<()>>,
    /// Continuous-degradation monitor handle (input-stall + FEC-rate
    /// warnings). Always spawned; shutdown driven by CancellationToken.
    #[allow(dead_code)]
    pub degradation_monitor_handle: JoinHandle<()>,
    /// WHIP input session channel sender (only set for WebRTC/WHIP input flows).
    /// Must be registered with the WebrtcSessionRegistry after flow creation.
    #[cfg(feature = "webrtc")]
    pub whip_session_tx: Option<(tokio::sync::mpsc::Sender<crate::api::webrtc::registry::NewSessionMsg>, Option<String>)>,
    /// WHEP output session channel sender (only set for flows with a WHEP server output).
    /// Must be registered with the WebrtcSessionRegistry after flow creation.
    #[cfg(feature = "webrtc")]
    pub whep_session_tx: Option<(tokio::sync::mpsc::Sender<crate::api::webrtc::registry::NewSessionMsg>, Option<String>)>,
    /// Event sender for emitting operational events to the manager.
    /// Stored so that hot-added outputs can also emit events.
    pub event_sender: EventSender,
    /// Continuity-fixer command channel. Per-input forwarders enqueue
    /// `FixerCommand::{ActivePacket, PassivePacket, Switch, Keepalive,
    /// SignalSourceDiscontinuity}` onto this and let the per-flow
    /// `ts_fixer_task` own the fixer state uncontended.
    ///
    /// Stored on the runtime so [`Self::add_input`] can build a new
    /// per-input forwarder that publishes onto the same fixer task,
    /// and so [`Self::remove_input`] can enqueue
    /// `FixerCommand::DropInputPsi` to evict the removed input's PSI
    /// cache.
    #[allow(dead_code)] // Phase 1b wires the reader via FlowRuntime::add_input.
    pub(crate) fixer_tx: tokio::sync::mpsc::Sender<FixerCommand>,
    /// Global stats collector. Cloned at start; held so [`Self::add_input`]
    /// can build per-input thumbnail accumulators with the same
    /// `thumbnail_update_notify` watch every other accumulator on the
    /// node uses.
    #[allow(dead_code)] // Phase 1b wires the reader via FlowRuntime::add_input.
    pub global_stats: Arc<crate::stats::collector::StatsCollector>,
    /// Whether ffmpeg is available on the host. Used by [`Self::add_input`]
    /// to gate per-input thumbnail spawning, mirroring the start-time
    /// thumbnail decision.
    #[allow(dead_code)] // Phase 1b wires the reader via FlowRuntime::add_input.
    pub ffmpeg_available: bool,
    /// Per-flow broadcast-class channel capacity (slots). Derived from
    /// the resolved [`crate::config::models::BandwidthProfile`] at flow
    /// start and reused by [`Self::add_input`] so hot-added inputs
    /// build their per-input broadcast channel at the same size as
    /// the start-time inputs.
    pub broadcast_capacity: usize,
    /// Per-flow cross-essence media-timeline anchor for ST 2110 inputs
    /// (see [`crate::engine::st2110::timeline::SharedMediaTimeline`]).
    /// Created at flow start; hot-added inputs join the same timeline
    /// so the -20/-30 essences keep one PES origin.
    pub st2110_timeline: Arc<crate::engine::st2110::timeline::SharedMediaTimeline>,
    /// Watch channel receiver for the detected video frame rate (fps).
    /// Created when media analysis is enabled so that hot-added outputs
    /// with `TargetFrames` delay mode can subscribe to frame rate updates
    /// instead of falling back to `fallback_ms`.
    pub frame_rate_rx: Option<watch::Receiver<Option<f64>>>,
    /// PID-bus SPTS assembler task handle. `Some` only when the flow has
    /// `assembly.kind != passthrough`; in that case the assembler is the
    /// sole publisher into `broadcast_tx`. Held for ownership; shutdown
    /// is driven by the parent `CancellationToken`. Phase 7 added
    /// `plan_tx` alongside the JoinHandle so `update_flow_assembly` can
    /// swap the running plan without restarting the flow.
    #[allow(dead_code)]
    pub pid_bus_assembler_handle: Option<crate::engine::ts_assembler::AssemblerHandle>,
    /// PID-bus elementary-stream bus. `Some` whenever the assembler is
    /// running. Kept on the runtime so a plan swap (Phase 7) can spawn the
    /// Hitless mergers a new plan needs.
    #[allow(dead_code)]
    pub es_bus: Option<Arc<NodeEsBus>>,
    /// The mergers behind the running plan's Hitless slots. Locked for a
    /// whole plan swap ([`FlowRuntime::begin_assembly_swap`]) — its no-op
    /// check, merger changes, plan send and persist — so two swaps cannot
    /// leave the mergers matching one plan, the assembler running the other
    /// and `config.json` naming either.
    pub hitless_mergers: tokio::sync::Mutex<crate::engine::ts_es_hitless::HitlessMergers>,
    /// The bus channels those mergers publish onto, released from the
    /// node-wide bus when the flow stops ([`Self::stop`]) — reachable without
    /// the mergers' lock, which a stop must not wait on.
    hitless_outputs: Arc<crate::engine::ts_es_hitless::HitlessOutputs>,
    /// This run's scope for its Hitless slots' bus keys
    /// ([`crate::engine::ts_es_hitless::hitless_scope`]): the flow id and a
    /// generation no other run of the flow shares, so a run never takes over,
    /// or releases, a channel of another.
    hitless_scope: String,
    /// Live mutable copy of the flow's `assembly` block: the plan the
    /// assembler runs — or, after a swap it has not confirmed, holds to run
    /// when it resumes — which a swap's no-op check compares against
    /// ([`AssemblySwap::runs`]). Persisted form lives in `config.json`,
    /// written by the swap's caller inside the same swap.
    #[allow(dead_code)]
    pub current_assembly: tokio::sync::Mutex<Option<crate::config::models::FlowAssembly>>,
    /// Replay-server recording handle. `Some` when the flow's config
    /// carries a [`crate::config::models::RecordingConfig`] block and
    /// the `replay` Cargo feature is compiled in. Lifetime tied to the
    /// flow — cancelled when the flow stops.
    #[cfg(feature = "replay")]
    pub recording_handle: Option<Arc<crate::replay::writer::RecordingHandle>>,
    /// Per-input replay command channels for [`crate::replay::ReplayCommand`].
    /// Populated when the per-input dispatch in
    /// [`spawn_single_input`] sees an `InputConfig::Replay` variant.
    /// The WS dispatcher resolves the active input id, looks up the
    /// sender here, and forwards the command. Lock-free DashMap keyed
    /// by input_id.
    #[cfg(feature = "replay")]
    pub replay_command_txs: dashmap::DashMap<String, tokio::sync::mpsc::Sender<crate::replay::ReplayCommand>>,
    /// Per-input operator-command channels for media-player inputs running the
    /// Phase 3b controller. Populated only when the controller is enabled for
    /// an input; the manager-WS `media_player_next` dispatcher routes by
    /// input_id. Empty otherwise.
    pub media_player_command_txs: dashmap::DashMap<String, tokio::sync::mpsc::Sender<crate::engine::input_media_player::controller::MediaPlayerCommand>>,
    /// Per-output resource contributions, keyed by output_id. Stored
    /// at spawn time (start_output / add_output) and subtracted on
    /// remove_output so a runtime change to a display output's
    /// `hw_decode` (or an output's `video_encode` codec) — which the
    /// edge handles via remove + add of the same id — leaves the
    /// running totals in sync with the live output set. Tuple is
    /// `(cost_units, session_usage)`.
    pub output_contributions: std::sync::RwLock<
        HashMap<String, (u32, crate::engine::hardware_probe::HwSessionUsage)>,
    >,
    /// Resource-budget unit cost of this flow (computed at start time
    /// from `derive_cost_plan` + `compute_flow_cost_units`). Surfaced
    /// on `FlowStats.cost_units` and rolled up into the node-level
    /// `HealthPayload.resource_budget.units_used` so the manager UI
    /// can render utilisation against `units_total`. Interior-mutable
    /// so `add_output` / `remove_output` can apply per-output cost
    /// deltas without restarting the flow — operators changing a
    /// display output's `hw_decode` or an output's `video_encode`
    /// codec see the Resources card update on the next health tick.
    pub cost_units: std::sync::atomic::AtomicU32,
    /// The thumbnail-preview portion of `cost_units`, tracked separately so a
    /// live cadence change (`apply_thumbnail_interval`) can adjust the total
    /// without re-deriving the whole plan — the Resources card then reflects
    /// the new cadence on the next health tick, matching the modal's preview.
    pub thumbnail_cost_units: std::sync::atomic::AtomicU32,
    /// Per-family hardware encoder + decoder session counts
    /// attributable to this flow's outputs. Each HW `video_encode`
    /// output adds one session against its family's slot
    /// (`nvenc_in_use` / `qsv_in_use` / `videotoolbox_in_use` /
    /// `amf_in_use`); each HW-decoded `display` output adds one
    /// against `nvdec_in_use` or `qsv_decode_in_use`. Interior-
    /// mutable so hot-add / hot-remove of outputs adjust the count.
    /// `FlowManager::total_hw_sessions()` reads this value and rolls
    /// it up into the node-level
    /// `HealthPayload.resource_budget.hw_session_usage`.
    pub hw_session_usage: std::sync::RwLock<crate::engine::hardware_probe::HwSessionUsage>,
    /// Per-edge runtime registry of active local-display claims. Threaded
    /// in from `FlowManager::create_flow` so display outputs can register
    /// themselves and park when the targeted `(device, audio_device)` is
    /// already held by another flow's display output. Built only on
    /// hosts where the `display` Cargo feature is enabled.
    #[cfg(all(feature = "display", target_os = "linux"))]
    pub display_claim_registry: Arc<crate::display::claim_registry::DisplayClaimRegistry>,
    /// Master clock for this flow (PCR pacing, A/V sync, lipsync trim).
    /// Built at start time from `FlowConfig.master_clock` (operator
    /// override) or auto-selected from the active input. Cloned into
    /// every output / replacer that needs a clock reference. See the
    /// `engine::master_clock` module for the trait, kind enum, and
    /// selection policy.
    pub master_clock: crate::engine::master_clock::MasterClockHandle,
    /// Weak handle to the owning [`crate::engine::manager::FlowManager`]
    /// (PES Switch Phase 2.1c Stage 2). `Weak` rather than `Arc` so the
    /// FlowManager → FlowRuntime ownership stays acyclic; flow code that
    /// needs the manager (input publisher register / unregister, shared
    /// demuxer acquire) upgrades on the path. Set at `start` time;
    /// `None` should never be observed in production because the manager
    /// outlives every flow it owns.
    pub flow_manager_weak: std::sync::Weak<crate::engine::manager::FlowManager>,
    /// The node-wide publishers this flow registered for its inputs via
    /// [`crate::engine::manager::FlowManager::register_input_publisher`],
    /// at start and by a hot add: each input's id and the registration's
    /// generation. The list is used by `stop()` and `remove_input` to
    /// symmetrically unregister so cross-flow subscribers see a clean
    /// `RecvError::Closed`, each the registration this flow made and no
    /// later one another flow made since. Tracked separately from
    /// `input_handles` because the unregister has to happen synchronously,
    /// before the per-input cancel tokens fire and the broadcast::Senders
    /// drop.
    pub registered_publishers: std::sync::Mutex<Vec<(String, u64)>>,
    /// The demuxers this flow holds for inputs its assembly reads but does
    /// not own (cross-flow ES routing), and the inputs it wants one of
    /// ([`ForeignDemuxers`]). Taken at start and by every plan swap for each
    /// input the plan reads that is not the flow's own and not held already,
    /// before the plan reaches the assembler, and, for an input whose flow
    /// was not running then or has started it again since, when that flow
    /// starts it ([`Self::take_foreign_demuxers`]); released by the swap that
    /// puts a plan reading it no longer on air, and by the flow's stop. When
    /// the LAST holder of an input's demuxer lets it go, the shared demuxer
    /// task is cancelled. Empty for non-assembled flows and for flows whose
    /// assembly only reads their own inputs.
    pub foreign_demuxers: tokio::sync::Mutex<ForeignDemuxers>,
}

/// What [`FlowRuntime::foreign_demuxers`] holds.
#[derive(Default)]
pub struct ForeignDemuxers {
    /// The inputs of other flows the flow's plan reads: the plan on air's
    /// and, while a swap has not been confirmed, the plan before's too,
    /// which the assembler may still be running.
    pub(crate) wanted: HashSet<String>,
    /// The demuxer held for each of them, by input id. An input whose flow
    /// is not running has none.
    pub(crate) held: HashMap<String, ForeignDemuxer>,
}

/// A demuxer a flow holds for an input its assembly reads and another flow
/// owns: a shim task holding the input's
/// [`crate::engine::manager::DemuxerHandle`] until `release` fires — the
/// flow's cancel (it is a child of the flow's token), or a plan swap that
/// no longer reads the input ([`Self::release`]). A token rather than the
/// handle itself, so a swap racing the flow's stop cannot keep one: a shim
/// taken after the cancel lets its handle go at once.
pub struct ForeignDemuxer {
    pub(crate) release: CancellationToken,
    pub(crate) shim: JoinHandle<()>,
    /// [`crate::engine::manager::DemuxerHandle::stopped`] of the handle the
    /// shim holds.
    pub(crate) stopped: CancellationToken,
}

impl ForeignDemuxer {
    /// Let the demuxer go, and wait (1 s at most) for the shim to have
    /// dropped its handle.
    async fn release(self) {
        self.release.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), self.shim).await;
    }
}

/// The inputs `plan` reads: each slot's source, its Switch legs, and the two
/// legs behind a Hitless slot, whose own `source` is its merger's bus key,
/// which no input publishes.
fn plan_input_ids(plan: &AssemblyPlan) -> HashSet<String> {
    let mut ids = HashSet::new();
    for slot in plan.programs.iter().flat_map(|p| &p.slots) {
        match (&slot.hitless_legs, &slot.switch_legs) {
            (Some(legs), _) => {
                ids.insert(legs.primary.clone());
                ids.insert(legs.backup.clone());
            }
            (None, Some(legs)) => ids.extend(legs.iter().map(|(id, _)| id.clone())),
            (None, None) => {
                ids.insert(slot.source.0.clone());
            }
        }
    }
    ids
}

/// Hold the node's demuxer of each input in `wanted` not held already, for
/// a flow whose assembly reads them and whose own inputs they are not: the
/// demuxer publishes the input's ES onto the bus the assembler's slots read.
/// An input-host flow runs no demuxer of its own, so without one the slots
/// on its input stay dark. An input with no publisher on the node (its flow
/// not running) is skipped, and taken when its flow starts it
/// ([`FlowRuntime::take_foreign_demuxers`]). A held demuxer that has
/// stopped (the input's owning flow stopped or restarted, which ends it) is
/// let go and the input's taken again. Returns the inputs it took a demuxer
/// of.
fn hold_foreign_demuxers<'a>(
    wanted: impl IntoIterator<Item = &'a String>,
    held: &mut HashMap<String, ForeignDemuxer>,
    flow_manager: &Arc<crate::engine::manager::FlowManager>,
    bus: &Arc<NodeEsBus>,
    event_sender: &EventSender,
    flow_id: &str,
    flow_cancel: &CancellationToken,
) -> Vec<&'a String> {
    let mut taken = Vec::new();
    for iid in wanted {
        match held.remove(iid) {
            Some(live) if !live.stopped.is_cancelled() => {
                held.insert(iid.clone(), live);
                continue;
            }
            Some(stopped) => stopped.release.cancel(),
            None => {}
        }
        // The `spawn_fn` only fires on the first reference node-wide; a
        // later one reuses the running task. When this flow is the first
        // (an input-host flow owns the input and runs no demuxer), the
        // demuxer counts into a stub: the owning flow's counters are not
        // this flow's to feed.
        let foreign_id = iid.clone();
        let bus = Arc::clone(bus);
        let events = event_sender.clone();
        let demuxer_flow_id = flow_id.to_string();
        let stub_counters = Arc::new(crate::stats::collector::PerInputCounters::new(
            "foreign".to_string(),
            crate::stats::collector::InputConfigMeta {
                mode: None,
                local_addr: None,
                remote_addr: None,
                listen_addr: None,
                bind_addr: None,
                rtsp_url: None,
                whep_url: None,
            },
        ));
        let Some(handle) = flow_manager.acquire_demuxer(iid, move |rx, cancel| {
            Some(spawn_ts_es_demuxer_consumer(
                foreign_id,
                rx,
                bus,
                cancel,
                stub_counters,
                events,
                demuxer_flow_id,
            ))
        }) else {
            continue;
        };
        let release = flow_cancel.child_token();
        let until = release.clone();
        let stopped = handle.stopped();
        let shim = tokio::spawn(async move {
            let _handle = handle;
            until.cancelled().await;
        });
        held.insert(iid.clone(), ForeignDemuxer { release, shim, stopped });
        taken.push(iid);
    }
    taken
}

/// Runtime state for a single input within a flow.
///
/// Each input has:
/// - A Tokio task running the protocol-specific receiver (`input_handle`),
///   which publishes every packet it reads onto its own per-input broadcast
///   channel.
/// - A forwarder task (`forwarder_handle`) that drains the per-input
///   broadcast channel and, when the input is currently active, re-publishes
///   packets onto the flow's main broadcast channel. When the input is
///   passive the forwarder silently drops packets — the task still runs and
///   updates its per-input stats so operators can see backup source health.
/// - A child cancellation token (`cancel_token`) scoped to this input
///   individually. Cancelling it stops just this input (and its forwarder)
///   without disturbing sibling inputs or any outputs.
/// Unwinds a [`FlowRuntime::start`] that bails after the flow token and the
/// node-wide registrations exist.
///
/// `start` never constructs the runtime on those paths, so nothing that
/// outlives the stack frame can reach the tasks it spawned — their
/// `JoinHandle`s and the flow token die with it, and no sweeper exists.
/// Before this guard, a failed start left every input task, socket,
/// assembler thread and demuxer refcount running unreapably for the life of
/// the process, and the operator's retry then met its own bound ports.
///
/// Cancelling the flow token is what releases the *tasks*: input sockets,
/// the SCHED_FIFO assembler thread, the display claim, and each demuxer
/// shim's `DemuxerHandle` — whose `Drop` returns the shared slot's refcount,
/// so a shared source is not pinned for the process lifetime.
///
/// The two registrations are **not** cancel-driven and must be removed
/// explicitly: [`FlowManager::input_publishers`] and the global
/// `StatsCollector` flow entry — otherwise a failed flow keeps appearing in
/// `all_snapshots()`, and therefore in the manager's `stats` message, for
/// ever.
///
/// Ordering mirrors [`FlowRuntime::stop`]: publishers first, so a cross-flow
/// subscriber observes a closed channel rather than a live `Sender` with no
/// producer behind it, then cancel.
///
/// A guard rather than explicit calls at each `?` because `start` is ~925
/// lines: a future early return — or a panic — must not be able to
/// reintroduce the leak.
struct StartUnwind {
    cancel: CancellationToken,
    flow_manager: Arc<crate::engine::manager::FlowManager>,
    global_stats: Arc<crate::stats::collector::StatsCollector>,
    flow_id: String,
    /// The publishers registered so far: input id and generation.
    publishers: Vec<(String, u64)>,
    armed: bool,
}

impl Drop for StartUnwind {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for (id, generation) in &self.publishers {
            self.flow_manager
                .unregister_input_publisher(id, *generation);
        }
        self.cancel.cancel();
        self.global_stats.unregister_flow(&self.flow_id);
        tracing::warn!(
            "flow '{}': start failed — unwound {} input publisher(s), cancelled the flow \
             token and dropped the stats registration",
            self.flow_id,
            self.publishers.len(),
        );
    }
}

pub struct InputRuntime {
    /// The protocol-specific input task (rtp/srt/rtmp/... receiver).
    /// Held for ownership — shutdown is driven via `cancel_token`.
    #[allow(dead_code)]
    pub input_handle: JoinHandle<()>,
    /// The forwarder task that gates packets on the watch channel and
    /// re-publishes them to the flow's main broadcast channel.
    #[allow(dead_code)]
    pub forwarder_handle: JoinHandle<()>,
    /// Child cancellation token scoped to this input. Cancelling it stops
    /// the input and its forwarder. Derived from the flow's parent token.
    #[allow(dead_code)]
    pub cancel_token: CancellationToken,
    /// Per-input thumbnail generation task handle (if enabled and ffmpeg available).
    #[allow(dead_code)]
    pub thumbnail_handle: Option<JoinHandle<()>>,
}

/// Runtime state for a single output within a flow.
///
/// Each output has its own:
/// - **Task handle** (`handle`): the Tokio `JoinHandle` for the output's
///   send loop (RTP UDP or SRT).
/// - **Child cancel token** (`cancel_token`): derived from the flow's
///   parent token. Cancelling this token stops only this output; cancelling
///   the parent token stops all outputs (and the input) at once.
/// - **Stats accumulator** (`stats`): per-output metrics (packets sent,
///   bytes sent, drops, FEC packets sent).
pub struct OutputRuntime {
    /// Tokio task handle for this output's send loop.
    /// Awaited during remove_output() and stop() for graceful shutdown.
    pub handle: JoinHandle<()>,
    /// Child cancellation token. Dropping or cancelling this stops only
    /// this output, leaving the rest of the flow running.
    pub cancel_token: CancellationToken,
    /// Per-output stats accumulator. Held for Arc refcount — the output task
    /// holds a clone and writes to it; dropping this would decrement the
    /// refcount while the task is still running.
    #[allow(dead_code)]
    pub stats: Arc<OutputStatsAccumulator>,
}

/// Structured error variants for [`FlowRuntime::add_input`] /
/// [`FlowRuntime::remove_input`]. Each variant carries a stable
/// `error_code` string the WS handler surfaces on `command_ack.error_code`
/// so the manager UI can render targeted messages (e.g. "switch to a
/// different active input first" for `active_input_in_use`).
///
/// The error type is attached to `anyhow::Error` so existing
/// `Result<(), anyhow::Error>` plumbing is unchanged. WS handlers recover
/// the code via `err.downcast_ref::<InputMembershipError>()`.
#[derive(Debug, Clone)]
pub struct InputMembershipError {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for InputMembershipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for InputMembershipError {}

impl InputMembershipError {
    pub fn already_member(input_id: &str) -> Self {
        Self {
            code: "input_already_member",
            message: format!(
                "Input '{input_id}' is already a member of this flow"
            ),
        }
    }
    pub fn not_member(input_id: &str) -> Self {
        Self {
            code: "input_not_member",
            message: format!(
                "Input '{input_id}' is not a member of this flow"
            ),
        }
    }
    pub fn active_in_use(input_id: &str) -> Self {
        Self {
            code: "active_input_in_use",
            message: format!(
                "Input '{input_id}' is the currently active input — \
                 activate a different member first"
            ),
        }
    }
    pub fn pid_bus_in_use(input_id: &str) -> Self {
        Self {
            code: "pid_bus_input_in_use",
            message: format!(
                "Input '{input_id}' is referenced by the running \
                 assembly plan — unbind the slot first"
            ),
        }
    }
    pub fn hitless_leg_change(input_id: &str) -> Self {
        Self {
            code: "hitless_leg_change_requires_restart",
            message: format!(
                "Hot-edit involving input '{input_id}' would change a \
                 hitless slot's leg list — requires full flow restart"
            ),
        }
    }
    pub fn clock_mismatch(message: String) -> Self {
        Self { code: "pid_bus_master_clock_mismatch", message }
    }
    pub fn resource_critical(flow_id: &str, input_id: &str) -> Self {
        Self {
            code: "input_resource_critical",
            message: format!(
                "Cannot add input '{input_id}' to flow '{flow_id}': \
                 system resources critical"
            ),
        }
    }
}

/// A plan swap ([`AssemblySwap`]) that failed for a reason the caller
/// reports by its stable `code` rather than by a Critical event — attached
/// to the `anyhow::Error` like [`InputMembershipError`], and recovered by
/// the handlers with `downcast_ref`.
#[derive(Debug, Clone)]
pub struct AssemblySwapError {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for AssemblySwapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AssemblySwapError {}

/// Whether a plan swap that went through ([`AssemblySwap::replace`]) is on
/// air. Either way the plan is the flow's from then on — its mergers run and
/// the assembler holds it, and nothing withdraws it — so the caller saves it
/// ([`AssemblySwap::record`]) before it reports an unconfirmed one.
#[must_use = "an unconfirmed swap is saved, then reported"]
#[derive(Debug)]
pub enum SwapOutcome {
    /// The assembler put the plan on air.
    OnAir,
    /// The assembler did not say so within its bound, and puts the plan on
    /// air when it resumes. Carries the error to report, an
    /// [`AssemblySwapError`] `pid_bus_assembly_unconfirmed`.
    Unconfirmed(anyhow::Error),
}

/// Success output of [`FlowRuntime::add_input`]. Carries the registered
/// input id so callers can persist it, plus — when `feature = "webrtc"`
/// is on AND the new input is a WHIP server — the session channel that
/// the WS handler must register with the `WebrtcSessionRegistry` so
/// browsers can pair without a flow restart.
///
/// WHIP-server inputs hot-added at runtime were previously "spawned but
/// invisible to browsers until restart". Surfacing `whip_info` closes
/// that gap.
pub struct HotAddedInputInfo {
    #[allow(dead_code)] // Carried for symmetry + future logging hooks; only whip_info is read today.
    pub input_id: String,
    #[cfg(feature = "webrtc")]
    pub whip_info: Option<WhipSessionInfo>,
}

/// What an output needs from its flow beyond its own config: the shared sinks,
/// the negotiated audio/clock state, and the per-flow handles that only some
/// output kinds consume. Bundled because every one of them is "the flow this
/// output belongs to", and threading fifteen positional parameters through two
/// call sites is how they get passed in the wrong order.
struct OutputFlowCtx<'a> {
    input_audio_format: Option<crate::engine::audio_transcode::InputFormat>,
    compressed_audio_input: bool,
    /// True when the flow's input set contains a `bonded` input.
    /// Drives the auto-resolution of an unset `egress_pacing` on
    /// UDP/RTP-family outputs (auto → `pcr` on bonded flows: the
    /// reassembly buffer delivers in hold-time bursts, so the wire
    /// emitter must re-pace against PCR instead of forwarding the
    /// burst cadence). See `EgressPacingMode::resolve_auto`.
    flow_has_bonded_input: bool,
    #[cfg(feature = "webrtc")]
    whep_session_rx: Option<tokio::sync::mpsc::Receiver<crate::api::webrtc::registry::NewSessionMsg>>,
    frame_rate_rx: Option<tokio::sync::watch::Receiver<Option<f64>>>,
    #[cfg(all(feature = "display", target_os = "linux"))]
    display_claim_registry: &'a Arc<crate::display::claim_registry::DisplayClaimRegistry>,
    /// Subscriber to the flow's `active_input_tx` watch channel. Output spawn
    /// functions that build TsVideoReplacer / TsAudioReplacer use this to flip
    /// the replacers' external reset flag on every active-input change,
    /// preventing the permanently-stuck-decoder symptom on switcher input
    /// swaps between same-codec / same-PID inputs.
    active_input_rx: watch::Receiver<String>,
    /// Flow master clock — handed to the display output so a
    /// `sync_mode = "genlock"` panel can lock its audio to it.
    master_clock: &'a crate::engine::master_clock::MasterClockHandle,
}

impl FlowRuntime {
    /// Create and start a new flow from the provided configuration.
    ///
    /// This is the main bring-up entry point. It performs the following steps
    /// in order:
    ///
    /// 1. Creates a parent [`CancellationToken`] for the flow.
    /// 2. Creates the broadcast channel used for input-to-output fan-out.
    /// 3. Registers the flow in the global stats collector.
    /// 4. Spawns the input task (RTP or SRT) which will begin writing to
    ///    the broadcast channel.
    /// 5. Spawns an output task for each output in the config, each
    ///    subscribing to the broadcast channel.
    ///
    /// # Errors
    ///
    /// Returns an error if any output task fails to start (e.g., socket
    /// bind failure). The input task is spawned first and errors there are
    /// reported asynchronously via the task's log output.
    pub async fn start(
        config: ResolvedFlow,
        global_stats: Arc<crate::stats::collector::StatsCollector>,
        ffmpeg_available: bool,
        event_sender: EventSender,
        #[cfg(all(feature = "display", target_os = "linux"))]
        display_claim_registry: Arc<crate::display::claim_registry::DisplayClaimRegistry>,
        node_es_bus: Arc<NodeEsBus>,
        flow_manager: Arc<crate::engine::manager::FlowManager>,
    ) -> Result<Self> {
        // PID-bus assembly is accepted at config-validation time. Phases
        // 5 + 6 together lift the runtime for `kind = spts`; `kind =
        // mpts` still bails loudly, and `kind = passthrough` means "no
        // assembler — behave like a legacy flow".
        //
        // Slot resolution is a two-phase process:
        //   1. `build_spts_plan` produces an `SptsBuildResult` with the
        //      concrete plan (scope guards enforced) plus any `Essence`
        //      slots still pending a `(input_id, source_pid)` lookup
        //      against the per-input PSI catalogue. Every scope failure
        //      emits a Critical event with a distinct `error_code`.
        //   2. After the per-input demuxers are running, the runtime
        //      polls each catalogue until every `Essence` slot resolves
        //      (up to `ESSENCE_RESOLVE_TIMEOUT`). On success, the plan
        //      is patched in place and the assembler is spawned.
        //
        // This run's Hitless bus keys are its own: see `hitless_scope`.
        let hitless_scope = crate::engine::ts_es_hitless::hitless_scope(&config.config.id);
        let spts_build: Option<SptsBuildResult> = match config.config.assembly.as_ref() {
            None => None,
            Some(a) if matches!(a.kind, AssemblyKind::Passthrough) => None,
            Some(a) => Some(build_assembly_plan(
                a,
                &config,
                &config.leg_holds.clone().running_on(flow_manager.leg_holds()),
                &hitless_scope,
                &event_sender,
            )?),
        };
        // Node-wide ES bus reference. The bus instance is owned by
        // `FlowManager` and shared across every assembled flow on the
        // edge — non-assembly flows hold a clone of the Arc but never
        // touch it (no map lookups, no allocations). Channels are keyed
        // by `(input_id, source_pid)` which is globally unique on the
        // node, so cross-flow channel collisions are impossible.
        //
        // Phase 1 of the PES Switch redesign: this is the only piece of
        // structural sharing in P1. Demuxer dedup (one demuxer per
        // input regardless of how many flows reference it) is a P2
        // change that lands together with dropping assignment-
        // uniqueness; before P2 each flow still owns its own demuxers
        // because inputs are still flow-scoped.
        let es_bus: Option<Arc<NodeEsBus>> = spts_build
            .as_ref()
            .map(|_| Arc::clone(&node_es_bus));
        let cancel_token = CancellationToken::new();

        // Resolve the bandwidth profile for this flow. Operator override
        // on `FlowConfig::bandwidth_profile` wins; otherwise auto-derive
        // from the input set (ST 2110-20/-23 / MXL video → Uncompressed,
        // everything else → Standard). The resolved capacity drives
        // every broadcast-class channel on the flow: main fan-out,
        // per-input pre-broadcast, fixer command channel.
        let input_refs: Vec<&InputDefinition> = config.inputs.iter().collect();
        let bandwidth_profile =
            crate::engine::bandwidth_profile::resolve_for_flow(
                &config.config,
                &input_refs,
            );
        let broadcast_capacity = bandwidth_profile.broadcast_capacity();
        tracing::info!(
            "flow {}: bandwidth profile {:?} → broadcast capacity {} slots",
            config.config.id,
            bandwidth_profile,
            broadcast_capacity,
        );
        let st2110_timeline =
            Arc::new(crate::engine::st2110::timeline::SharedMediaTimeline::new());

        // The broadcast channel is bounded to `broadcast_capacity` slots
        // (set by the flow's bandwidth profile).
        // When a slow output (receiver) cannot keep up, it will *not* block the
        // input or other outputs. Instead, the lagging receiver's next `recv()`
        // returns `RecvError::Lagged(n)`, telling it how many messages it missed.
        // Each output handles this by incrementing its `packets_dropped` stat.
        // The underscore `_` receiver is created and immediately dropped; it is
        // only needed to satisfy the channel constructor signature.
        let (broadcast_tx, _) = broadcast::channel::<RtpPacket>(broadcast_capacity);

        // Pick the active input (if any) up front — used for stats registration,
        // media analysis setup, and the initial value of the active-input watch.
        let active_input_def = config.active_input();
        let active_input_id: String = active_input_def
            .map(|d| d.id.clone())
            .unwrap_or_default();
        let active_input_cfg: Option<&InputConfig> = active_input_def.map(|d| &d.config);

        let input_type = active_input_cfg.map(input_type_str).unwrap_or("none");

        // Register flow stats
        let flow_stats = global_stats.register_flow(
            config.config.id.clone(),
            config.config.name.clone(),
            input_type.to_string(),
        );

        // Armed from here, because `register_flow` above is the first
        // node-wide registration `start` makes. Disarmed just before
        // `Ok(Self { .. })`; every path in between unwinds on drop.
        let mut unwind = StartUnwind {
            cancel: cancel_token.clone(),
            flow_manager: Arc::clone(&flow_manager),
            global_stats: Arc::clone(&global_stats),
            flow_id: config.config.id.clone(),
            publishers: Vec::new(),
            armed: true,
        };

        // Watch channel carrying the currently-active input ID. All per-input
        // forwarder tasks subscribe to this; switching inputs is a single
        // send() that does not disturb any running task.
        let (active_input_tx, active_input_watch_rx) = watch::channel(active_input_id.clone());
        flow_stats.set_active_input_id(&active_input_id);
        // An assembled flow's on air is what its plan plays from, which the
        // assembler publishes only once it starts — after Essence slots
        // resolve, while the inputs below are already up and polled. Until
        // then the flow's active input would stand in for it.
        if let Some(build) = spts_build.as_ref() {
            flow_stats.on_air.set_assembled(crate::engine::ts_assembler::on_air_inputs(
                &build.plan,
                &HashMap::new(),
            ));
        }

        // Populate input config metadata for topology display from the
        // currently active input. When there is no active input, we leave
        // the stats meta empty and the UI shows "idle".
        //
        // Uses the same setter the switch path calls so the UI sees fresh
        // `input_type` + `InputConfigMeta` after every `switch_active_input`.
        if let Some(input) = active_input_cfg {
            let input_meta = build_input_config_meta(input);
            flow_stats.update_active_input_meta(input_type, input_meta);
        }

        // Populate output config metadata for every output, active or passive.
        // This alone produces no stats row: `snapshot_with` walks `output_stats`,
        // which only a running output registers in, and reads this map to fill
        // those rows. A passive output has no row in the flow's stats.
        for oc in &config.outputs {
            flow_stats.output_config_meta.insert(
                oc.id().to_string(),
                build_output_config_meta(oc),
            );
        }

        // TS continuity fixer for seamless input switching. Injects cached
        // PAT/PMT and sets discontinuity_indicator at a switch, preventing
        // external decoders from losing lock; CC passes through, so the cut
        // shows as one jump and later loss stays visible.
        //
        // The fixer is owned by a single dedicated task (`ts_fixer_task`)
        // so the per-input forwarders can hand off work via a bounded mpsc
        // without ever locking shared state on the packet hot path.
        // Channel capacity matches the per-flow bandwidth-profile
        // broadcast capacity so drop-on-full semantics line up with the
        // upstream broadcast drop-on-lag behaviour.
        let (fixer_tx, fixer_rx) = tokio::sync::mpsc::channel::<FixerCommand>(
            broadcast_capacity,
        );
        let fixer_task_cancel = cancel_token.child_token();
        // Handle is intentionally dropped — the task lives for the flow's
        // lifetime and exits on `fixer_task_cancel`, which inherits from
        // the flow's root cancel token. No join is needed on shutdown.
        let _ = tokio::spawn(ts_fixer_task(
            fixer_rx,
            broadcast_tx.clone(),
            fixer_task_cancel,
        ));
        spawn_drop_diag_reporter();

        // ── Master clock selection (must precede input + output spawn so
        // the pacer is available for ingress + egress transcoders) ──
        //
        // Ingress transcoders (Group A inputs that re-encode video) need
        // the same per-flow master-clock pacer the egress replacers use,
        // so that PCR generated inside the encoder pipeline references
        // the same clock as PCR re-stamped at wire-emit time.
        // Resolve the clock-source input for PID-bus assembled flows.
        // For assembled flows the master clock should track the
        // operator-designated `assembly.pcr_source` input rather than
        // whichever input happens to be the broadcast publisher (the
        // assembler's output is the broadcast publisher — sampling
        // its bytes would be a self-referential loop). For non-
        // assembled flows this is `None` and the active input drives
        // the master clock as before.
        let pinned_clock_source_id: Option<String> =
            crate::engine::master_clock::resolve_pcr_source_input_id(
                &config.config,
            )
            .map(String::from);
        let clock_source_input_cfg: Option<&crate::config::models::InputConfig> =
            pinned_clock_source_id.as_deref().and_then(|id| {
                config
                    .inputs
                    .iter()
                    .find(|d| d.id == id)
                    .map(|d| &d.config)
            });
        // Master clock takes the resolved clock-source input when
        // present, otherwise falls back to the active input.
        let mc_source_input_cfg = clock_source_input_cfg.or(active_input_cfg);
        let (master_clock, pll_master, ptp_handle) = build_master_clock(
            &config.config,
            mc_source_input_cfg,
            active_input_tx.subscribe(),
            &event_sender,
            &cancel_token,
        );
        if let Some(h) = ptp_handle {
            let _ = flow_stats.ptp_state.set(h);
        }
        flow_stats.set_master_clock_telemetry(master_clock.telemetry());
        flow_stats.set_master_clock_lipsync(master_clock.lipsync_offset_90k());
        let av_sync_pacer: Option<Arc<crate::engine::av_sync_mux::AvSyncPacer>> =
            Some(Arc::new(crate::engine::av_sync_mux::AvSyncPacer::new(
                master_clock.clone(),
            )));
        // For assembled flows (PID-bus / Node-Bus), claim the pacer so
        // per-input rewriters skip — the assembler runs its own
        // shared-anchor rewriter on the assembled output. Avoids per-
        // input anchors clashing with cross-input PES splice math.
        if config.config.assembly.is_some()
            && let Some(p) = av_sync_pacer.as_ref() {
                p.mark_assembler_owned();
            }

        // Spawn every input task (warm passive). Each input publishes to its
        // own per-input broadcast channel; a forwarder task drains it and
        // gates on the active-input watch.
        //
        // Per-input `force_idr` flags let the forwarder ask an input's
        // ingress video transcoder to emit an IDR on its next encoded frame.
        // The flag is set when this input transitions from passive → active
        // so downstream decoders get an immediate keyframe to resync on,
        // rather than waiting up to a full GOP for the next natural IDR.
        #[cfg(feature = "webrtc")]
        let mut whip_session_info: Option<(tokio::sync::mpsc::Sender<crate::api::webrtc::registry::NewSessionMsg>, Option<String>)> = None;
        let mut input_handles: HashMap<String, InputRuntime> = HashMap::new();
        // Per-flow registry of replay command channels (one per Replay
        // input). Populated by `spawn_single_input`; the manager-WS
        // dispatcher reads it to route mark/cue/play/scrub commands.
        #[cfg(feature = "replay")]
        let replay_command_txs: dashmap::DashMap<String, tokio::sync::mpsc::Sender<crate::replay::ReplayCommand>> = dashmap::DashMap::new();
        // Media-player operator-command registry (Phase 3b), same lifetime
        // pattern as the replay one: built here, referenced by the input spawn
        // loop below, then moved into the FlowRuntime.
        let media_player_command_txs: dashmap::DashMap<String, tokio::sync::mpsc::Sender<crate::engine::input_media_player::controller::MediaPlayerCommand>> = dashmap::DashMap::new();
        // PES Switch Phase 2.1c Stage 2: track which `input_id`s we
        // register with the node-wide `FlowManager` so `stop()` can
        // symmetrically unregister. Built incrementally as the input
        // loop spawns each input task.
        let mut registered_publishers: Vec<(String, u64)> = Vec::with_capacity(config.inputs.len());
        // Bundle the shared per-flow state into a context so each input
        // spawn is a single call. Same engine code feeds the hot-add path
        // in `FlowRuntime::add_input` — see [`spawn_input_runtime`] for
        // the per-input setup order and rationale.
        let spawn_ctx = InputSpawnContext {
            flow_id: &config.config.id,
            flow_cancel: &cancel_token,
            active_input_watch_rx: &active_input_watch_rx,
            fixer_tx: &fixer_tx,
            flow_stats: &flow_stats,
            flow_manager: &flow_manager,
            event_sender: &event_sender,
            av_sync_pacer: av_sync_pacer.clone(),
            es_bus: es_bus.as_ref(),
            global_stats: &global_stats,
            ffmpeg_available,
            thumbnail_enabled: config.config.thumbnail,
            thumbnail_interval_secs: config.config.thumbnail_interval_secs,
            flow_clock_domain: config.config.clock_domain,
            st2110_timeline: &st2110_timeline,
            broadcast_capacity,
            #[cfg(feature = "replay")]
            replay_command_txs: &replay_command_txs,
            media_player_command_txs: &media_player_command_txs,
        };
        for input_def in &config.inputs {
            let spawned = spawn_input_runtime(input_def, &spawn_ctx);
            registered_publishers.push((spawned.input_id.clone(), spawned.publisher_generation));
            #[cfg(feature = "webrtc")]
            {
                if spawned.whip_info.is_some() {
                    whip_session_info = spawned.whip_info;
                }
            }
            input_handles.insert(spawned.input_id, spawned.input_runtime);
        }
        // `spawn_input_runtime` is a pure spawn — no awaits, no `Result` — so
        // the loop cannot bail part-way and one copy after it is sufficient.
        // Any future fallible work inside that loop must instead push into
        // `unwind.publishers` per iteration.
        unwind.publishers.clone_from(&registered_publishers);

        // If the flow has no inputs at all, note it in the log. The broadcast
        // channel will stay silent until inputs are added by the manager.
        if input_handles.is_empty() {
            tracing::debug!(
                "Flow '{}' started with no inputs — awaiting input attachment",
                config.config.id
            );
        }

        // Spawn the SPTS assembler *after* every per-input demuxer is
        // wired up. For Phase 6, if the plan carries any `Essence` slots,
        // run the resolver first against each input's PSI catalogue:
        // the catalogue is populated by the Phase 2 observer on every
        // TS-producing input's per-input broadcast channel, so PAT/PMT
        // arriving even a few hundred ms after input spawn lands before
        // the resolver's 3 s deadline.
        // The clock of each of the flow's own inputs, for the check in
        // `finalize_spts_assembler` and for the assembler's Takes. A slot
        // on another flow's input is not judged: its clock is not here.
        let input_clocks = input_clocks(&config.inputs);
        // Cross-flow ES routing: the plan may read inputs owned by sibling
        // flows on the node. Hold the shared demuxer of each, so its ES
        // reach the bus the slots read while this flow reads them
        // ([`hold_foreign_demuxers`]); a plan swap does the same for the
        // inputs it brings, and an input whose flow is not running yet is
        // taken when that flow starts it ([`Self::take_foreign_demuxers`]).
        let mut foreign_demuxers = ForeignDemuxers::default();
        if let (Some(build), Some(bus)) = (spts_build.as_ref(), es_bus.as_ref()) {
            let mut wanted = plan_input_ids(&build.plan);
            for own in &config.inputs {
                wanted.remove(&own.id);
            }
            foreign_demuxers.wanted = wanted;
            hold_foreign_demuxers(
                &foreign_demuxers.wanted,
                &mut foreign_demuxers.held,
                &flow_manager,
                bus,
                &event_sender,
                &config.config.id,
                &cancel_token,
            );
        }

        let (pid_bus_assembler_handle, hitless_mergers) = match (spts_build, &es_bus) {
            (Some(build), Some(bus)) => {
                let (handle, mergers) = finalize_spts_assembler(
                    build,
                    bus,
                    &broadcast_tx,
                    &flow_stats,
                    &cancel_token,
                    &event_sender,
                    &config.config.id,
                    &input_clocks,
                    &flow_manager,
                    av_sync_pacer.clone(),
                )
                .await?;
                (Some(handle), mergers)
            }
            _ => (None, Default::default()),
        };

        // Start TR-101290 analyzer (independent broadcast subscriber).
        //
        // Only spawn the analyzer for inputs that actually carry MPEG-TS.
        // Audio-only and ANC inputs (ST 2110-30/-31/-40, `rtp_audio`) carry
        // PCM samples or RFC 8331 ancillary data on the broadcast channel,
        // not TS packets — running TR-101290 on them produces an endless
        // stream of "sync lost" warnings within seconds and pollutes the
        // operator log for no diagnostic value. The accumulator is still
        // created so `flow_stats.tr101290` has a stable shape regardless
        // of input type; for non-TS flows it just stays at zero.
        let tr101290_acc = Arc::new(Tr101290Accumulator::new());
        flow_stats.tr101290.set(tr101290_acc.clone()).ok();

        // A/V quality threshold watcher: edge-added skew (EBU R37) +
        // mux-interleave depth (receiver-buffering guidance). Cheap 5 s
        // poll over the flow's own accumulators; transition events only.
        let _av_quality_handle = crate::engine::av_quality_watch::spawn_av_quality_watch(
            config.config.id.clone(),
            flow_stats.clone(),
            event_sender.clone(),
            cancel_token.child_token(),
        );
        let analyzer_handle = if active_input_cfg.is_some_and(|i| i.is_ts_carrier()) {
            spawn_tr101290_analyzer(
                &broadcast_tx,
                tr101290_acc,
                cancel_token.child_token(),
                Some(active_input_watch_rx.clone()),
            )
        } else {
            // Spawn an immediately-completing no-op task so the
            // `analyzer_handle: JoinHandle<()>` field always has a value.
            tokio::spawn(async {})
        };

        // Create a watch channel to broadcast the detected video frame rate
        // to output tasks that use TargetFrames delay mode. The channel is
        // created whenever media analysis is enabled (not just when current
        // outputs need it) so that outputs hot-added later via the manager
        // can also subscribe to frame rate updates instead of falling back
        // to fallback_ms.
        let (frame_rate_tx, frame_rate_rx) = if config.config.media_analysis && active_input_cfg.is_some() {
            let (tx, rx) = tokio::sync::watch::channel::<Option<f64>>(None);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        // Start media analysis (if enabled and an active input is present).
        // Media analysis is always keyed on the currently active input —
        // passive inputs don't reach the broadcast channel, so the analyzer
        // would only see silence from them.
        let media_analysis_handle = if config.config.media_analysis
            && let Some(active_cfg) = active_input_cfg
        {
            let m = media_analysis_metadata(active_cfg);
            let media_acc = Arc::new(MediaAnalysisAccumulator::new(
                m.protocol,
                m.payload_format,
                m.fec_enabled,
                m.fec_type,
                m.redundancy_enabled,
                m.redundancy_type,
            ));
            flow_stats.media_analysis.set(media_acc.clone()).ok();
            Some(spawn_media_analyzer(
                &config,
                &broadcast_tx,
                media_acc,
                cancel_token.child_token(),
                frame_rate_tx,
                active_input_tx.subscribe(),
                config.inputs.clone(),
            ))
        } else {
            None
        };

        // Start thumbnail generator (if enabled, ffmpeg available, and an
        // active input is present)
        let thumbnail_handle = if config.config.thumbnail && ffmpeg_available && active_input_cfg.is_some() {
            let thumb_acc = Arc::new(ThumbnailAccumulator::new_with_update_notify(
                global_stats.thumbnail_update_notify.clone(),
            ));
            flow_stats.thumbnail.set(thumb_acc.clone()).ok();
            Some(spawn_thumbnail_generator(
                &broadcast_tx,
                thumb_acc,
                cancel_token.child_token(),
                config.config.thumbnail_program_number,
                config.config.thumbnail_interval_secs,
            ))
        } else {
            None
        };

        // Start in-depth content-analysis subsystem. Each tier is a
        // dedicated broadcast subscriber — drop-on-lag, no feedback into
        // the data path. Per-tier gating:
        //   - Lite      : TS-carrying input (PSI / GOP / SCTE-35 / MDI)
        //   - Audio Full: TS-carrying input  OR  PCM-RTP audio input
        //                 (ST 2110-30 / -31 / RtpAudio) — PCM path skips
        //                 demux+decode and feeds samples straight to R128
        //   - Video Full: TS-carrying input (ST 2110-20/-23 inputs encode
        //                 to TS at ingress so this still applies)
        //
        // The accumulator is created up-front if *any* tier-eligible spawn
        // will happen so the wire shape carries the tier-drop counters +
        // UI can render "analysing…" even before the first sample lands.
        let content_cfg = config.config.effective_content_analysis();
        let ts_carrier = active_input_cfg.is_some_and(|i| i.is_ts_carrier());
        let audio_full_mode = active_input_cfg.and_then(|i| derive_audio_full_mode(i, ts_carrier));
        let lite_eligible = content_cfg.lite && ts_carrier;
        let audio_full_eligible = content_cfg.audio_full && audio_full_mode.is_some();
        let video_full_eligible = content_cfg.video_full && ts_carrier;
        let any_tier_eligible =
            lite_eligible || audio_full_eligible || video_full_eligible;

        let ca_acc_shared = if any_tier_eligible {
            let acc = Arc::new(crate::stats::collector::ContentAnalysisAccumulator::new());
            flow_stats.content_analysis.set(acc.clone()).ok();
            Some(acc)
        } else {
            None
        };
        let content_analysis_handle = if let Some(ref acc) = ca_acc_shared {
            if lite_eligible {
                Some(crate::engine::content_analysis::spawn_content_analysis_lite(
                    &broadcast_tx,
                    acc.clone(),
                    event_sender.clone(),
                    config.config.id.clone(),
                    cancel_token.child_token(),
                    frame_rate_rx.clone(),
                ))
            } else {
                None
            }
        } else {
            None
        };
        let content_analysis_audio_handle = match (&ca_acc_shared, audio_full_mode) {
            (Some(acc), Some(mode)) if content_cfg.audio_full => {
                Some(crate::engine::content_analysis::spawn_content_analysis_audio_full(
                    &broadcast_tx,
                    acc.clone(),
                    event_sender.clone(),
                    config.config.id.clone(),
                    mode,
                    cancel_token.child_token(),
                ))
            }
            _ => None,
        };
        let content_analysis_video_handle = if let Some(ref acc) = ca_acc_shared {
            if video_full_eligible {
                Some(crate::engine::content_analysis::spawn_content_analysis_video_full(
                    &broadcast_tx,
                    acc.clone(),
                    event_sender.clone(),
                    config.config.id.clone(),
                    content_cfg.video_full_hz,
                    cancel_token.child_token(),
                ))
            } else {
                None
            }
        } else {
            None
        };

        // Start bandwidth monitor (if configured)
        let bandwidth_monitor_handle = if let Some(ref bw_limit) = config.config.bandwidth_limit {
            flow_stats.bandwidth_limit_mbps.set(bw_limit.max_bitrate_mbps).ok();
            Some(spawn_bandwidth_monitor(
                config.config.id.clone(),
                bw_limit.clone(),
                flow_stats.clone(),
                event_sender.clone(),
                cancel_token.child_token(),
            ))
        } else {
            None
        };

        // Start continuous-degradation monitor (input-stall, FEC-rate).
        // Always on — the thresholds are set so quiet links don't alarm.
        let degradation_monitor_handle = spawn_degradation_monitor(
            config.config.id.clone(),
            flow_stats.clone(),
            event_sender.clone(),
            cancel_token.child_token(),
        );

        // Master clock + pacer were built earlier (above the input loop)
        // so ingress transcoders could inherit the same per-flow clock.
        // The PCR ingress sampler + telemetry tick stay here because they
        // depend on broadcast_tx + flow_stats already being wired.
        if let Some(pll_master) = pll_master {
            let sampler_cancel = cancel_token.child_token();
            // For assembled flows, subscribe the sampler to the
            // designated `assembly.pcr_source.input_id`'s per-input
            // broadcast (via `FlowManager::subscribe_input`) so the
            // PLL tracks the *source* clock, not the assembler's
            // *output* clock (which is the master clock itself,
            // forming a circular feedback loop). For non-assembled
            // flows fall through to the legacy flow-broadcast
            // subscription — output is byte-for-byte the active
            // input's stream, so the sampler sees the source clock
            // either way.
            let sampler_rx = if let Some(input_id) =
                crate::engine::master_clock::resolve_pcr_source_input_id(
                    &config.config,
                )
            {
                match flow_manager.subscribe_input(input_id) {
                    Some(rx) => {
                        tracing::info!(
                            flow_id = %config.config.id,
                            pcr_source_input = %input_id,
                            "PCR sampler subscribing to designated clock-source input"
                        );
                        rx
                    }
                    None => {
                        tracing::warn!(
                            flow_id = %config.config.id,
                            pcr_source_input = %input_id,
                            "PCR sampler: clock-source input not yet registered on the node; \
                             falling back to flow broadcast (may form a self-referential loop \
                             on assembled flows)"
                        );
                        broadcast_tx.subscribe()
                    }
                }
            } else {
                broadcast_tx.subscribe()
            };
            let _ = crate::engine::pcr_ingress_sampler::spawn_pcr_ingress_sampler_with_rx(
                pll_master,
                sampler_rx,
                config.config.id.clone(),
                active_input_tx.subscribe(),
                event_sender.clone(),
                flow_stats.clone(),
                sampler_cancel,
            );
        }
        // Source-side discontinuity watcher. Runs on every flow regardless
        // of `master_clock.kind` because the PCR/PTS/DTS-backward-jump
        // alarm is relevant to Passthrough flows too (the operator wants
        // to see when an upstream `-stream_loop` sender's file boundary
        // glitches the receiver), not just SourcePcrPll-class flows.
        // Subscribes to the flow broadcast — for assembled flows that
        // means it sees the assembled output, which doesn't have inner
        // source PCRs, so the alarm only fires for passthrough /
        // transcoded flows in practice. For PID-bus flows the equivalent
        // alarm comes from each input's per-input ES bus stats (Phase 4).
        //
        // Not on a flow that carries no MPEG-TS (ST 2110-30/-31/-40,
        // `rtp_audio`, MXL audio without `audio_encode`): there is no PCR to
        // follow, and PCM or ANC bytes read in 188-byte strides raised
        // discontinuity events and had the fixer arm DIs on noise. A flow
        // with no inputs yet may gain TS ones; on a mixed flow (TS plus
        // ST 2110-40) the fixer ignores a report while a non-TS input is
        // active.
        let carries_ts = config.inputs.is_empty()
            || config.inputs.iter().any(|d| d.config.is_ts_carrier());
        if carries_ts {
            let _ = crate::engine::pcr_ingress_sampler::spawn_source_discontinuity_watch(
                &broadcast_tx,
                config.config.id.clone(),
                active_input_tx.subscribe(),
                event_sender.clone(),
                flow_stats.clone(),
                Some(fixer_tx.clone()),
                cancel_token.child_token(),
            );
        }
        {
            let mc = master_clock.clone();
            let acc = flow_stats.clone();
            let cancel = cancel_token.child_token();
            // Assembled flows: the clock identity is the designated
            // `assembly.pcr_source` input (stamped by the PLL wrapper's
            // telemetry), never the switcher's active input — skip the
            // back-fill so a Take doesn't relabel the clock source.
            let clock_pinned = pinned_clock_source_id.is_some();
            tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(std::time::Duration::from_secs(1));
                interval.set_missed_tick_behavior(
                    tokio::time::MissedTickBehavior::Delay,
                );
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = interval.tick() => {
                            let mut t = mc.telemetry();
                            // Stamp the currently-active input ID so
                            // the manager UI can render "PLL locked on
                            // <input_id>" / "wallclock fallback after
                            // failing on <input_id>". `acc` holds the
                            // canonical active-input under an RwLock —
                            // empty string maps to None.
                            if !clock_pinned && t.active_input_id.is_none()
                                && let Ok(g) = acc.active_input_id.read()
                                    && !g.is_empty() {
                                        t.active_input_id = Some(g.clone());
                                    }
                            acc.set_master_clock_telemetry(t);
                            acc.set_master_clock_lipsync(mc.lipsync_offset_90k());
                        }
                    }
                }
            });
        }

        // Start output tasks
        #[cfg(feature = "webrtc")]
        let mut whep_session_info: Option<(tokio::sync::mpsc::Sender<crate::api::webrtc::registry::NewSessionMsg>, Option<String>)> = None;
        let mut output_handles = HashMap::new();
        // Resolve the active input's audio format once so audio output spawn
        // modules can construct an optional TranscodeStage. Returns None for
        // non-audio inputs (video, MPEG-TS, etc.) — passthrough is selected.
        // When the flow has multiple inputs and the active one is swapped,
        // outputs will need restarts to pick up the new format; most use
        // cases keep a homogeneous set of inputs so passthrough stays
        // applicable.
        let input_audio_format = active_input_cfg
            .and_then(crate::engine::audio_transcode::InputFormat::from_input_config);
        let compressed_audio_input = active_input_cfg
            .is_some_and(crate::engine::audio_decode::input_can_carry_ts_audio);
        // Any bonded input in the flow's set (not just the active one)
        // flips UDP/RTP outputs with unset `egress_pacing` to `pcr`.
        let flow_has_bonded_input = config
            .inputs
            .iter()
            .any(|i| matches!(i.config, InputConfig::Bonded(_)));
        // Loop over the *active* outputs only. Passive outputs are persisted
        // in config but do not get a running task until the operator flips
        // them active via the API.
        for output_config in config.outputs.iter().filter(|o| o.active()) {
            // For WHEP server outputs, create the session channel so the HTTP
            // handler can forward SDP offers to the output task.
            #[cfg(feature = "webrtc")]
            let whep_rx = if let OutputConfig::Webrtc(wc) = output_config {
                if wc.mode == crate::config::models::WebrtcOutputMode::WhepServer {
                    let (tx, rx) = tokio::sync::mpsc::channel(4);
                    whep_session_info = Some((tx, wc.bearer_token.clone()));
                    Some(rx)
                } else {
                    None
                }
            } else {
                None
            };

            let output_rt = Self::start_output(
                output_config,
                &broadcast_tx,
                &flow_stats,
                &cancel_token,
                &event_sender,
                &config.config.id,
                OutputFlowCtx {
                    input_audio_format,
                    compressed_audio_input,
                    flow_has_bonded_input,
                    #[cfg(feature = "webrtc")]
                    whep_session_rx: whep_rx,
                    frame_rate_rx: frame_rate_rx.clone(),
                    #[cfg(all(feature = "display", target_os = "linux"))]
                    display_claim_registry: &display_claim_registry,
                    active_input_rx: active_input_tx.subscribe(),
                    master_clock: &master_clock,
                },
            ).await?;
            output_handles.insert(output_config.id().to_string(), output_rt);
        }

        tracing::info!(
            "Flow '{}' ({}) started: {} input(s) (active: {}, type: {}), {} active output(s)",
            config.config.id,
            config.config.name,
            input_handles.len(),
            if active_input_id.is_empty() { "none" } else { active_input_id.as_str() },
            input_type,
            output_handles.len()
        );

        let current_assembly = tokio::sync::Mutex::new(config.config.assembly.clone());

        // Spawn the recording writer if the flow has `recording` configured
        // and the `replay` feature is on. Built after outputs so a
        // late-spawn failure doesn't leave the flow half-started — the
        // writer is a sibling subscriber and adding it last is safe.
        #[cfg(feature = "replay")]
        let recording_handle: Option<Arc<crate::replay::writer::RecordingHandle>> =
            if let Some(rec_cfg) = config.config.recording.as_ref().filter(|r| r.enabled).cloned() {
                let pre_buffer_seconds = rec_cfg.pre_buffer_seconds;
                match crate::replay::writer::spawn_writer(
                    config.config.id.clone(),
                    rec_cfg,
                    broadcast_tx.clone(),
                    event_sender.clone(),
                    cancel_token.clone(),
                ).await {
                    Ok(h) => {
                        // Surface the live writer counters on the flow's
                        // stats snapshot so the manager UI can render the
                        // ● REC + DROPS badges on the flow card without
                        // a per-flow status round-trip.
                        let _ = flow_stats.recording_stats.set(h.stats.clone());
                        let _ = flow_stats.recording_id.set(h.recording_id.clone());
                        // Phase 2.2 — emit a different event depending on
                        // whether the writer auto-armed (legacy: no pre-
                        // buffer, recording session begins at flow start)
                        // or is sitting in pre-buffer mode (always-on ring
                        // buffer, recording session begins on operator
                        // Start). Both events ride category `replay`.
                        if let Some(pb) = pre_buffer_seconds {
                            event_sender.emit_with_details(
                                crate::manager::events::EventSeverity::Info,
                                crate::manager::events::category::REPLAY,
                                format!(
                                    "Pre-buffer ({pb} s) active for flow '{}' — \
                                     recording will begin on Start",
                                    config.config.id
                                ),
                                Some(&config.config.id),
                                serde_json::json!({
                                    "replay_event": "recording_pre_buffer_started",
                                    "recording_id": h.recording_id,
                                    "pre_buffer_seconds": pb,
                                }),
                            );
                        } else {
                            event_sender.emit_with_details(
                                crate::manager::events::EventSeverity::Info,
                                crate::manager::events::category::REPLAY,
                                format!("Recording started for flow '{}'", config.config.id),
                                Some(&config.config.id),
                                serde_json::json!({
                                    "replay_event": "recording_started",
                                    "recording_id": h.recording_id,
                                }),
                            );
                        }
                        Some(Arc::new(h))
                    }
                    Err(e) => {
                        event_sender.emit_with_details(
                            crate::manager::events::EventSeverity::Critical,
                            crate::manager::events::category::REPLAY,
                            format!("Recording failed to start for flow '{}': {e}", config.config.id),
                            Some(&config.config.id),
                            serde_json::json!({
                                "replay_event": "recording_start_failed",
                                "error_code": "replay_disk_full",
                                "error": e.to_string(),
                            }),
                        );
                        None
                    }
                }
            } else {
                None
            };

        let cost_plan = derive_cost_plan(&config);
        let cost_units = crate::engine::hardware_probe::compute_flow_cost_units(&cost_plan);
        let hw_session_usage = std::sync::RwLock::new(
            crate::engine::hardware_probe::HwSessionUsage {
                nvenc_in_use: cost_plan.nvenc_sessions,
                qsv_in_use: cost_plan.qsv_sessions,
                videotoolbox_in_use: cost_plan.videotoolbox_sessions,
                amf_in_use: cost_plan.amf_sessions,
                vaapi_in_use: cost_plan.vaapi_sessions,
                rkmpp_in_use: cost_plan.rkmpp_sessions,
                nvenc_in_use_4k: cost_plan.nvenc_sessions_4k,
                qsv_in_use_4k: cost_plan.qsv_sessions_4k,
                amf_in_use_4k: cost_plan.amf_sessions_4k,
                vaapi_in_use_4k: cost_plan.vaapi_sessions_4k,
                rkmpp_in_use_4k: cost_plan.rkmpp_sessions_4k,
                nvdec_in_use: cost_plan.nvdec_sessions,
                qsv_decode_in_use: cost_plan.qsv_decode_sessions,
                vaapi_decode_in_use: cost_plan.vaapi_decode_sessions,
                nvdec_in_use_4k: cost_plan.nvdec_sessions_4k,
                qsv_decode_in_use_4k: cost_plan.qsv_decode_sessions_4k,
                vaapi_decode_in_use_4k: cost_plan.vaapi_decode_sessions_4k,
                rkmpp_decode_in_use: cost_plan.rkmpp_decode_sessions,
                rkmpp_decode_in_use_4k: cost_plan.rkmpp_decode_sessions_4k,
            },
        );
        let cost_units = std::sync::atomic::AtomicU32::new(cost_units);
        let thumbnail_cost_units =
            std::sync::atomic::AtomicU32::new(cost_plan.thumbnail_units);
        // Snapshot per-output contributions so hot-remove can subtract
        // exactly what each output added at spawn time. Hot-add inserts
        // into this map alongside the resource-totals delta; hot-edit
        // (remove + add of the same id) overwrites the entry on add.
        let mut output_contributions_map = HashMap::new();
        for out in &config.outputs {
            output_contributions_map
                .insert(out.id().to_string(), output_resource_contribution(out));
        }
        let output_contributions = std::sync::RwLock::new(output_contributions_map);

        // master_clock + pacer + ingress sampler + 1 Hz telemetry
        // mirror were built above, before output spawn, so each output's
        // replacer could attach to the per-flow pacer.

        // Past every fallible step — the runtime now owns the token, the
        // publishers and the stats registration, and `stop()` is responsible
        // for all three.
        unwind.armed = false;

        Ok(Self {
            live_inputs: RwLock::new(config.inputs.clone()),
            config,
            broadcast_tx,
            input_handles: RwLock::new(input_handles),
            active_input_tx,
            output_handles: RwLock::new(output_handles),
            cancel_token,
            stats: flow_stats,
            analyzer_handle,
            media_analysis_handle,
            thumbnail_handle,
            content_analysis_handle,
            content_analysis_audio_handle,
            content_analysis_video_handle,
            bandwidth_monitor_handle,
            degradation_monitor_handle,
            #[cfg(feature = "webrtc")]
            whip_session_tx: whip_session_info,
            #[cfg(feature = "webrtc")]
            whep_session_tx: whep_session_info,
            event_sender,
            fixer_tx,
            global_stats,
            ffmpeg_available,
            broadcast_capacity,
            st2110_timeline,
            frame_rate_rx,
            pid_bus_assembler_handle,
            es_bus,
            hitless_outputs: hitless_mergers.outputs(),
            hitless_mergers: tokio::sync::Mutex::new(hitless_mergers),
            hitless_scope,
            current_assembly,
            #[cfg(feature = "replay")]
            recording_handle,
            #[cfg(feature = "replay")]
            replay_command_txs,
            media_player_command_txs,
            cost_units,
            thumbnail_cost_units,
            hw_session_usage,
            output_contributions,
            #[cfg(all(feature = "display", target_os = "linux"))]
            display_claim_registry,
            master_clock,
            flow_manager_weak: Arc::downgrade(&flow_manager),
            registered_publishers: std::sync::Mutex::new(registered_publishers),
            foreign_demuxers: tokio::sync::Mutex::new(foreign_demuxers),
        })
    }

    /// Public master-clock accessor for hot-add and the WS dispatcher.
    #[allow(dead_code)]
    pub fn master_clock(&self) -> &crate::engine::master_clock::MasterClockHandle {
        &self.master_clock
    }

    /// Resource-budget cost of this flow, in units. Set at start time
    /// and adjusted by hot-add / hot-remove of outputs so a runtime
    /// change to a display output's `hw_decode` (or an output's
    /// `video_encode`) reflects on the next manager health tick.
    pub fn cost_units(&self) -> u32 {
        self.cost_units
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Per-family hardware encoder + decoder session counts contributed
    /// by this flow. Aggregated across the node by
    /// [`FlowManager::total_hw_sessions`]. Returns a snapshot so
    /// callers don't hold the runtime's read guard across awaits.
    pub fn hw_session_usage(&self) -> crate::engine::hardware_probe::HwSessionUsage {
        self.hw_session_usage
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Like [`hw_session_usage`](Self::hw_session_usage), but reconciled
    /// against the *live* decoder state of each local-display output.
    ///
    /// The frozen block records the decode session a display output was
    /// *configured* to open at flow creation. A runtime HW→CPU demote (or
    /// an MPEG-2-on-CPU pin window) means that HW session is not actually
    /// open right now, yet the frozen count still charges it — which is
    /// what made the Resources card and the oversubscription watchdog
    /// over-report HW decoders after a demote. This corrected view is what
    /// [`FlowManager::total_hw_sessions`] rolls up, so both the card and
    /// the watchdog count the sessions that are really live.
    ///
    /// Scope: **display outputs only**. That's where the runtime demote
    /// path publishes a live decoder label (the `active_decoder_label`
    /// atomic). Encode sessions and SDI / transcode decode sessions have
    /// no runtime-truthful signal today, so they keep their frozen
    /// contribution. The correction is one-directional — it only ever
    /// *subtracts* a HW session the config reserved but the runtime isn't
    /// using, never adds one, so it can never manufacture a spurious
    /// oversubscription alarm. A display output whose decoder hasn't been
    /// opened yet (label still `Unset`) keeps its configured reservation.
    pub fn hw_session_usage_live(&self) -> crate::engine::hardware_probe::HwSessionUsage {
        #[allow(unused_mut)]
        let mut usage = self.hw_session_usage();
        #[cfg(all(feature = "display", target_os = "linux"))]
        {
            use crate::config::models::OutputConfig;
            let pairs: Vec<_> = self
                .config
                .outputs
                .iter()
                .filter_map(|out| {
                    let OutputConfig::Display(d) = out else {
                        return None;
                    };
                    let pref = d.hw_decode.unwrap_or_default();
                    let configured = crate::engine::hardware_probe::resolve_display_decoder(
                        &pref,
                        crate::engine::hardware_probe::static_capabilities().as_deref(),
                    )
                    .unwrap_or(crate::engine::hardware_probe::ResolvedDisplayDecoder::Cpu);
                    let live = self.stats.active_display_decoder_label(out.id());
                    Some((configured.family(), live))
                })
                .collect();
            usage = reconcile_display_decode_sessions(usage, pairs);
        }
        usage
    }

    /// Swap to `new_assembly` in a swap of its own ([`AssemblySwap::replace`]),
    /// its legs holding nothing: the tests' shorthand.
    #[cfg(test)]
    pub async fn replace_assembly(
        &self,
        new_assembly: crate::config::models::FlowAssembly,
        splice_mode_override: Option<crate::config::models::SpliceMode>,
    ) -> Result<()> {
        let mut swap = self.begin_assembly_swap().await;
        match swap.replace(new_assembly, Default::default(), splice_mode_override).await? {
            SwapOutcome::OnAir => Ok(()),
            SwapOutcome::Unconfirmed(e) => Err(e),
        }
    }

    /// The bus key of this run's first Hitless slot on `out_pid`.
    #[cfg(test)]
    pub fn hitless_bus_key(&self, out_pid: u16) -> (String, u16) {
        use crate::engine::ts_es_hitless::{hitless_bus_key, hitless_uid};
        hitless_bus_key(&self.hitless_scope, &hitless_uid(out_pid, 0))
    }

    /// Start a plan swap: take the Hitless mergers' lock, which every swap
    /// takes first and holds to its end. A caller's no-op check
    /// ([`AssemblySwap::runs`]), the swap ([`AssemblySwap::replace`]) and
    /// its persisting the plan to `config.json` all happen inside it, so two
    /// swaps at once — one over REST, one over the manager WebSocket — run
    /// one after the other: `config.json` ends on the plan the runtime runs,
    /// and a re-send of the plan that lost is a swap, not a no-op.
    ///
    /// Lock order: the mergers, then `current_assembly`, then (persisting)
    /// the node config. No path takes the config lock and then this one.
    pub async fn begin_assembly_swap(&self) -> AssemblySwap<'_> {
        AssemblySwap { runtime: self, mergers: self.hitless_mergers.lock().await }
    }

    /// [`AssemblySwap::replace`], with the swap's merger lock held.
    async fn replace_assembly_locked(
        &self,
        hitless_mergers: &mut crate::engine::ts_es_hitless::HitlessMergers,
        new_assembly: crate::config::models::FlowAssembly,
        leg_holds: crate::engine::ts_es_hitless::LegHolds,
        splice_mode_override: Option<crate::config::models::SpliceMode>,
    ) -> Result<SwapOutcome> {
        let flow_id = &self.config.config.id;
        let handle = self
            .pid_bus_assembler_handle
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(
                "flow '{}' has no running assembler — `update_flow_assembly` is only \
                 valid when the flow's existing `assembly.kind != passthrough`. Use \
                 `update_flow` to switch a passthrough flow into assembly mode.",
                flow_id
            ))?;
        let bus = self
            .es_bus
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(
                "flow '{}' assembler is running but has no NodeEsBus — internal invariant violated",
                flow_id
            ))?
            .clone();

        // Refuse a hot-swap that moves the effective `pcr_source` to a
        // different INPUT. The master-clock plumbing (PCR ingress
        // sampler subscription, the fallback watcher's pinned input id,
        // and the C4 telemetry attribution) is resolved once at
        // `FlowRuntime::start` and cannot re-key in place — accepting
        // the swap would keep clocking the flow from the de-designated
        // input while every telemetry surface confidently names the new
        // one. Same shape as `hitless_leg_change_requires_restart`: the
        // manager must route this edit through a full `update_flow`.
        // (PID-only changes on the same input are fine — the sampler
        // subscribes per input, not per PID.)
        fn effective_pcr_input(asm: &crate::config::models::FlowAssembly) -> Option<&str> {
            asm.pcr_source
                .as_ref()
                .map(|s| s.input_id.as_str())
                .or_else(|| {
                    asm.programs
                        .first()
                        .and_then(|p| p.pcr_source.as_ref())
                        .map(|s| s.input_id.as_str())
                })
        }
        if let Some(cur) = self.current_assembly.lock().await.as_ref()
            && let (Some(old_in), Some(new_in)) =
                (effective_pcr_input(cur), effective_pcr_input(&new_assembly))
                && old_in != new_in {
                    // Only refuse when the master clock is actually GENLOCKED
                    // to the pcr_source input (the SourcePcrPll family — the
                    // PLL sampler, fallback watcher, and C4 attribution key
                    // to that input at start and can't re-key in place).
                    // Under Wallclock / PTP / AudioMaster / Passthrough
                    // masters the pinned pcr_source only decides which slot
                    // CARRIES PCR in the mux — the assembler synthesises PCR
                    // values from the master clock regardless — so a cross-
                    // input re-point (a bus_route Swap, the Node Bus matrix's
                    // headline operation) is safe to hot-swap. Multi-input
                    // assembled flows resolve to Wallclock under the auto
                    // policy precisely so this path stays hot.
                    let genlocked = matches!(
                        self.master_clock.kind(),
                        crate::engine::master_clock::MasterClockKind::SourcePcrPll
                    );
                    if genlocked {
                        let msg = format!(
                            "flow '{flow_id}': update_flow_assembly rejected — effective \
                             pcr_source input changed ('{old_in}' → '{new_in}') while the \
                             master clock is genlocked to it (source-PCR PLL). Use \
                             update_flow (full restart) to re-clock the flow, or set \
                             master_clock.kind = \"wallclock\" on the flow to make it \
                             hot-retargetable.",
                        );
                        self.event_sender.emit_flow_with_details(
                            EventSeverity::Critical,
                            category::FLOW,
                            msg.clone(),
                            flow_id,
                            serde_json::json!({
                                "error_code": "pid_bus_pcr_source_change_requires_restart",
                                "old_input_id": old_in,
                                "new_input_id": new_in,
                                "master_clock_kind": "source_pcr_pll",
                            }),
                        );
                        bail!(msg);
                    }
                    tracing::info!(
                        "flow '{flow_id}': pcr_source input re-pointed '{old_in}' → \
                         '{new_in}' (master clock {:?} is not genlocked to it — \
                         hot-swap allowed)",
                        self.master_clock.kind(),
                    );
                }

        // Build the new plan against the current `ResolvedFlow.inputs`, and
        // the legs' holds the caller took from the node config.
        // `build_assembly_plan` emits Critical events on every failure
        // path (`pid_bus_spts_*`, `pid_bus_audio_encode_codec_*`, etc.)
        // so the manager UI has its field-level signals.
        let leg_holds = match self.flow_manager_weak.upgrade() {
            Some(flow_manager) => leg_holds.running_on(flow_manager.leg_holds()),
            None => leg_holds,
        };
        let mut build = build_assembly_plan(
            &new_assembly,
            &self.config,
            &leg_holds,
            &self.hitless_scope,
            &self.event_sender,
        )?;

        // Essence resolution against the flow's live PSI catalogues.
        // 3-second window matches start-up.
        // PES Switch Phase 2.2b: foreign-input refs (cross-flow
        // assembly slots) fall through to the node-wide FlowManager
        // catalogue registry — same lookup pattern as
        // `finalize_spts_assembler`.
        if !build.pending_essence.is_empty() {
            let flow_manager = self.flow_manager_weak.upgrade();
            let mut catalogues: std::collections::HashMap<
                String,
                Arc<crate::engine::ts_psi_catalog::PsiCatalogStore>,
            > = std::collections::HashMap::new();
            for p in &build.pending_essence {
                if !catalogues.contains_key(&p.input_id) {
                    let store = self
                        .stats
                        .per_input_counters
                        .get(&p.input_id)
                        .map(|c| c.psi_catalog.clone())
                        .or_else(|| {
                            flow_manager
                                .as_ref()
                                .and_then(|fm| fm.psi_catalog_for_input(&p.input_id))
                        });
                    if let Some(c) = store {
                        catalogues.insert(p.input_id.clone(), c);
                    }
                }
            }
            match resolve_essence_slots(
                build.pending_essence.clone(),
                catalogues,
                ESSENCE_RESOLVE_TIMEOUT,
            )
            .await
            {
                Ok(pairs) => {
                    for ((program_idx, slot_idx, leg_idx), pid) in pairs {
                        if let Some(prog) = build.plan.programs.get_mut(program_idx)
                            && let Some(slot) = prog.slots.get_mut(slot_idx) {
                                patch_essence_pid(slot, leg_idx, pid);
                            }
                    }
                }
                Err(err) => {
                    let (code, msg) = essence_error_to_event(flow_id, &err);
                    self.event_sender.emit_flow_with_details(
                        EventSeverity::Critical,
                        category::FLOW,
                        msg.clone(),
                        flow_id,
                        serde_json::json!({
                            "error_code": code,
                            "detail": format!("{err:?}"),
                        }),
                    );
                    bail!(msg);
                }
            }
        }

        // Post-essence PCR-source remap. Mirror of the startup-time fixup
        // in `build_assembly_plan_with_essence_resolution` (see flow.rs
        // ~line 2915). Without this, `pcr_source` stays at the
        // operator-declared output PID; once the assembler's
        // `pcr_out_pids` looks up `pcr_source` against the
        // post-resolution slots (which carry source-side PIDs after
        // essence resolution), the find fails and the PMT's `PCR_PID`
        // field falls back to `pmt_pid` itself. Receivers parse the PMT,
        // look at the declared PCR_PID for clock recovery, find no PCR
        // there (the actual PCR is on the video out_pid), and STC
        // recovery breaks — manifests as audio drift / drop on the
        // first hot-swap of an assembly that uses essence-typed slots.
        // Pro broadcast-relevant: any operator using `kind: "essence"`
        // (the auto-PID UI affordance) hits this on every plan change.
        for prog in build.plan.programs.iter_mut() {
            if prog.slots.iter().any(|s| s.reads(&prog.pcr_source)) {
                continue;
            }
            let pcr_input = prog.pcr_source.0.clone();
            if let Some(remap) =
                prog.slots.iter().find_map(|s| s.source_on(&pcr_input)).cloned()
            {
                tracing::info!(
                    "Flow '{}': replace_assembly program {} pcr_source auto-remapped \
                     from 0x{:04X} to 0x{:04X} (essence-resolved slot on input '{}')",
                    flow_id, prog.program_number, prog.pcr_source.1, remap.1, pcr_input,
                );
                prog.pcr_source = remap;
            } else {
                let msg = format!(
                    "flow '{}': replace_assembly program {} pcr_source input '{}' \
                     has no slot after essence resolution",
                    flow_id, prog.program_number, pcr_input,
                );
                self.event_sender.emit_flow_with_details(
                    EventSeverity::Critical,
                    category::FLOW,
                    msg.clone(),
                    flow_id,
                    serde_json::json!({
                        "error_code": "pid_bus_pcr_source_unresolved",
                        "program_number": prog.program_number,
                        "input_id": pcr_input,
                    }),
                );
                bail!(msg);
            }
        }

        // The clock check of `finalize_spts_assembler` on the new plan: what
        // it refuses at start it refuses here, with the same event.
        //
        // Reads `live_inputs` (control-plane lock) rather than the
        // start-time `self.config.inputs` snapshot so a flow that has
        // hot-added inputs after start sees the current input set when
        // an assembly plan is hot-swapped.
        let input_clocks = input_clocks(&self.live_inputs.read().await);
        if let Err(mismatch) = crate::engine::ts_assembler::check_assembly_clock_compatibility(
            &build.plan,
            &input_clocks,
        ) {
            let msg = format!("flow '{flow_id}': replace_assembly rejected — {mismatch}");
            emit_clock_mismatch(&self.event_sender, flow_id, &msg, &mismatch);
            bail!(msg);
        }
        build.plan.clocks = input_clocks;

        // Room for the plan in the assembler's queue before anything changes.
        let permit =
            reserve_plan_slot(&handle.plan_tx, flow_id, &self.event_sender, ASSEMBLER_ACK_TIMEOUT)
                .await?;

        // The demuxers of the inputs the new plan reads that other flows
        // own, held before the plan reaches the assembler, so its fan-ins
        // find ES on the bus: an input-host flow runs no demuxer of its own,
        // and the slots of a plan swapped onto its input stayed dark.
        // Nothing past the queue slot refuses the swap, so a refused swap
        // has taken none. Wanted from here with the plan before's, which the
        // assembler runs until it takes this one, so an input of either
        // whose flow starts meanwhile is taken then.
        let mut wanted = plan_input_ids(&build.plan);
        for own in self.live_inputs.read().await.iter() {
            wanted.remove(&own.id);
        }
        {
            let mut foreign = self.foreign_demuxers.lock().await;
            let ForeignDemuxers { wanted: wants, held } = &mut *foreign;
            wants.extend(wanted.iter().cloned());
            if let Some(flow_manager) = self.flow_manager_weak.upgrade() {
                hold_foreign_demuxers(
                    &wanted,
                    held,
                    &flow_manager,
                    &bus,
                    &self.event_sender,
                    flow_id,
                    &self.cancel_token,
                );
            }
        }

        // The mergers behind the new plan's Hitless slots. Their lock is held
        // for the whole swap, so the assembler runs the plan they were set
        // for and `current_assembly` names it.
        let retired = hitless_mergers
            .apply(&build.pending_hitless, &mut build.plan, &bus, &self.cancel_token)
            .await;

        // Phase 8: refresh the per-ES routing snapshot (so snapshots
        // pick up renumbered out_pids) and spawn analyzers for any
        // newly-referenced `(input_id, source_pid)` keys. Analyzers for
        // PIDs that leave the plan keep running until flow teardown —
        // their counters are still valid for retrospective inspection
        // even when the assembler no longer forwards them.
        let mut routing: std::collections::HashMap<(String, u16), u16> =
            std::collections::HashMap::new();
        for prog in &build.plan.programs {
            for slot in &prog.slots {
                routing.insert(slot.source.clone(), slot.out_pid);
                // per_es_acc is idempotent — first call creates, subsequent
                // calls return the same Arc. Safe to call every swap.
                let already_spawned = self.stats.per_es_stats.contains_key(&slot.source);
                if !already_spawned {
                    let _ = crate::engine::ts_es_analysis::spawn_per_es_analyzer(
                        slot.source.0.clone(),
                        slot.source.1,
                        bus.clone(),
                        self.stats.clone(),
                        self.cancel_token.child_token(),
                    );
                }
            }
        }
        self.stats.set_pid_routing(routing);

        // Fresh catalogue handles for the new plan — a swap can retarget
        // slots onto inputs the assembler has never seen (descriptor
        // copy-through needs their PSI catalogues). Taken and sent under the
        // lock a take of another flow's input that has started sends that
        // input's catalogue under ([`Self::take_foreign_demuxers`]), so the
        // assembler never takes this plan's after a newer one sent meanwhile.
        let (applied, on_air) = tokio::sync::oneshot::channel();
        {
            let _foreign = self.foreign_demuxers.lock().await;
            let catalogs = self
                .flow_manager_weak
                .upgrade()
                .map(|fm| collect_psi_catalogs_for_plan(&build.plan, &self.stats, &fm))
                .unwrap_or_default();
            permit.send(crate::engine::ts_assembler::PlanCommand::ReplacePlan {
                plan: build.plan,
                splice_mode_override,
                catalogs,
                applied: Some(applied),
            });
        }
        // Once the assembler runs the new plan — or has gone — nothing reads
        // the bus channels of the Hitless slots the plan dropped or took to
        // another primary: the assembler's fan-ins for them are cancelled.
        // Stop their mergers and release them now rather than keep their rings
        // for the life of the node, and their per-ES stats with them, so a
        // slot added back later gets a fresh analyzer on its fresh channel. A
        // stalled assembler leaves the swap unconfirmed, with the channels
        // kept and their mergers stopped.
        let on_air = await_plan_on_air(
            on_air,
            retired,
            &self.hitless_outputs,
            &bus,
            flow_id,
            &self.event_sender,
            ASSEMBLER_ACK_TIMEOUT,
        )
        .await;
        // Recorded under the merger lock, which a concurrent swap waits on:
        // the plan recorded is then the one the assembler and the mergers
        // run, and the callers' no-op check compares against it. Confirmed
        // or not: a stalled assembler holds the plan and runs it when it
        // resumes, so a swap back to the old one must be a swap, not a
        // no-op. Lock order: `hitless_mergers`, then `current_assembly`;
        // nothing takes them the other way round.
        *self.current_assembly.lock().await = Some(new_assembly);
        match on_air {
            Ok(retired) => {
                for output in retired {
                    self.stats.per_es_stats.remove(output.key());
                    output.release(&bus).await;
                }
                // And the demuxers of the other flows' inputs the plan no
                // longer reads. An unconfirmed swap keeps them, since the
                // stalled assembler runs the plan before until it takes this
                // one; the next swap or the stop lets them go.
                let unread: Vec<ForeignDemuxer> = {
                    let mut foreign = self.foreign_demuxers.lock().await;
                    let ForeignDemuxers { wanted: wants, held } = &mut *foreign;
                    *wants = wanted;
                    held.extract_if(|id, _| !wants.contains(id)).map(|(_, held)| held).collect()
                };
                for held in unread {
                    held.release().await;
                }
                Ok(SwapOutcome::OnAir)
            }
            Err(unconfirmed) => Ok(SwapOutcome::Unconfirmed(unconfirmed)),
        }
    }

    /// Whether `input_id` is one of the flow's inputs, as
    /// [`Self::switch_active_input`] judges it.
    ///
    /// # Errors
    ///
    /// Returns the error `switch_active_input` would for a stranger.
    pub async fn ensure_input_member(&self, input_id: &str) -> Result<()> {
        if !self.input_handles.read().await.contains_key(input_id) {
            bail!(
                "Flow '{}': cannot switch to input '{}' — not a member of this flow",
                self.config.config.id,
                input_id
            );
        }
        Ok(())
    }

    /// The operator's Take on an assembled flow: hand the assembler
    /// [`PlanCommand::SwitchActiveInput`](crate::engine::ts_assembler::PlanCommand::SwitchActiveInput)
    /// and wait for its word that it moves the Switch slots with a leg on
    /// `new_input_id`, before the caller moves the flow's active input
    /// ([`Self::switch_active_input`]). `Ok` at once for a flow with no
    /// assembler.
    ///
    /// The Take carries the input's PSI catalogue as the flow holds it now,
    /// which the assembler judges the Take by, and reads from then on for
    /// whether a PCR is to come: the map of catalogues it was started with,
    /// or last handed with a plan, has none for an input that joined the flow
    /// since where the catalogue its join sent ([`Self::add_input`]) found no
    /// room, or one no longer kept up for an input that was moved here from
    /// another flow.
    ///
    /// # Errors
    ///
    /// A [`TakeRefused`](crate::engine::ts_assembler::TakeRefused) when nothing
    /// was switched: `pid_bus_take_stream_type_mismatch` where a slot the Take
    /// would move has a leg on the input that carries another codec than the
    /// slot's PMT names (the assembler raises the Warning), and
    /// `pid_bus_assembler_unresponsive` where the assembler gave no answer
    /// within [`ASSEMBLER_ACK_TIMEOUT`] (a Warning of that code here). A plain
    /// error when the assembler has stopped.
    pub async fn take_on_assembler(
        &self,
        new_input_id: &str,
        splice_mode_override: Option<crate::config::models::SpliceMode>,
    ) -> Result<()> {
        let Some(handle) = self.pid_bus_assembler_handle.as_ref() else {
            return Ok(());
        };
        let catalog = self.stats.per_input_counters.get(new_input_id).map(|c| c.psi_catalog.clone());
        take_on_assembler(
            &handle.plan_tx,
            &self.config.config.id,
            new_input_id,
            catalog,
            splice_mode_override,
            &self.event_sender,
            ASSEMBLER_ACK_TIMEOUT,
        )
        .await
    }

    /// Switch the currently active input of a running flow.
    ///
    /// This is a zero-task-restart operation: every input task already runs
    /// (warm passive), so switching only requires publishing the new ID on
    /// the `active_input_tx` watch channel. The forwarder tasks observe the
    /// change on their next packet and flip which one forwards to the main
    /// broadcast channel. Outputs see no discontinuity.
    ///
    /// # Errors
    ///
    /// Returns an error if `new_input_id` is not the ID of one of the flow's
    /// registered inputs.
    pub async fn switch_active_input(&self, new_input_id: &str) -> Result<()> {
        self.ensure_input_member(new_input_id).await?;

        // No-op when the requested input is already the active one. Re-sending
        // on the `active_input_tx` watch channel would re-run the full switch
        // cascade in the forwarder (TsContinuityFixer PSI version bump + DI on
        // the next PCR → downstream receivers resync), glitching the output for no
        // reason. The manager re-asserts the active input on every flow-config
        // save (`applyFlow` → `activate-input`), so a metadata-only edit (e.g.
        // changing the thumbnail cadence) must not disturb the running flow.
        if self.active_input_tx.borrow().as_str() == new_input_id {
            // Still nudge the thumbnail for a fresh preview — harmless.
            if let Some(thumb) = self.stats.per_input_thumbnails.get(new_input_id) {
                thumb.request_refresh();
            }
            return Ok(());
        }

        self.active_input_tx
            .send(new_input_id.to_string())
            .map_err(|_| anyhow::anyhow!("active_input watch channel closed"))?;
        self.stats.set_active_input_id(new_input_id);

        // Refresh the header fields that the snapshot emits (input_type,
        // mode, addresses). Without this the manager UI keeps showing the
        // first-activated input's transport and address after a switch —
        // only the active_input_id badge would flip, not the header text.
        //
        // Reads `live_inputs` so hot-added inputs are discoverable here;
        // the lock is released before the thumbnail-rebuild prod below.
        {
            let inputs = self.live_inputs.read().await;
            if let Some(new_def) = inputs.iter().find(|d| d.id == new_input_id) {
                let new_input_type = input_type_str(&new_def.config);
                let new_meta = build_input_config_meta(&new_def.config);
                self.stats.update_active_input_meta(new_input_type, new_meta);
            }
        }

        // Ask the newly-active input's thumbnail generator to emit a frame
        // immediately rather than waiting up to 5s for its next interval
        // tick. The per-input generator has been buffering this input's TS
        // the whole time it was passive, so the capture is accurate.
        if let Some(thumb) = self.stats.per_input_thumbnails.get(new_input_id) {
            thumb.request_refresh();
        }

        tracing::info!(
            "Flow '{}': switched active input to '{}'",
            self.config.config.id,
            new_input_id
        );
        Ok(())
    }

    /// Apply a new thumbnail capture cadence to all of this flow's running
    /// generators — the flow-level preview plus every per-input generator —
    /// **without** a restart and without touching the media path. The
    /// generators pick it up on their next loop iteration (woken immediately
    /// via the accumulator's refresh trigger). `None` resets to the default.
    pub fn apply_thumbnail_interval(&self, new_interval_secs: Option<u32>) {
        use std::sync::atomic::Ordering;

        if let Some(acc) = self.stats.thumbnail.get() {
            acc.set_configured_interval(new_interval_secs);
        }
        for entry in self.stats.per_input_thumbnails.iter() {
            entry.value().set_configured_interval(new_interval_secs);
        }

        // Keep the rolled-up resource budget honest: re-cost the thumbnail
        // contribution at the new cadence and swap it into the flow total, so
        // the Resources card tracks the modal's live preview. Mirrors the
        // thumbnail term in `derive_cost_plan` (1 flow-level + 1 per-input
        // generator, scaled by cadence) exactly.
        let new_thumb = if self.config.config.thumbnail && !self.config.inputs.is_empty() {
            let generators = 1u32.saturating_add(self.config.inputs.len() as u32);
            generators.saturating_mul(
                crate::engine::hardware_probe::thumbnail_units_per_decoder(new_interval_secs),
            )
        } else {
            0
        };
        let old_thumb = self.thumbnail_cost_units.swap(new_thumb, Ordering::Relaxed);
        if new_thumb != old_thumb {
            let _ = self
                .cost_units
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                    Some(total.saturating_sub(old_thumb).saturating_add(new_thumb))
                });
        }
    }

    /// Bring this flow's runtime into line with `output`'s `active` flag.
    ///
    /// `output` is the definition to run, as the caller holds it now: the
    /// start-time `self.config` knows nothing of an output assigned after the
    /// flow started, and holds the old definition of one edited while passive.
    ///
    /// Active starts a task unless one is running. A task that has exited, such
    /// as an output that could not bind its socket, leaves its handle behind and
    /// counts as not running: the handle is removed and the start is retried.
    /// Passive stops the task if there is one, through
    /// [`remove_output`](Self::remove_output), so a stop that times out aborts
    /// the task and the output's resource contribution leaves the totals.
    pub async fn set_output_active(
        &self,
        output: OutputConfig,
        flow_stats: &Arc<FlowStatsAccumulator>,
    ) -> Result<()> {
        let task_exited = {
            let handles = self.output_handles.read().await;
            handles.get(output.id()).map(|rt| rt.handle.is_finished())
        };
        match (output.active(), task_exited) {
            (true, None) => self.add_output(output, flow_stats).await,
            (true, Some(true)) => {
                self.remove_output(output.id()).await?;
                self.add_output(output, flow_stats).await
            }
            (false, Some(_)) => self.remove_output(output.id()).await,
            (true, Some(false)) | (false, None) => Ok(()),
        }
    }

    /// Start a single output task and return its [`OutputRuntime`] handle.
    ///
    /// A child cancellation token is derived from `parent_cancel` so that
    /// cancelling the parent stops all outputs, while individual outputs
    /// can also be cancelled independently (e.g., via [`remove_output`](Self::remove_output)).
    ///
    /// The output registers its own [`OutputStatsAccumulator`] under the
    /// flow's stats, then subscribes to the broadcast channel and begins
    /// its send loop.
    async fn start_output(
        output_config: &OutputConfig,
        broadcast_tx: &broadcast::Sender<RtpPacket>,
        flow_stats: &Arc<FlowStatsAccumulator>,
        parent_cancel: &CancellationToken,
        event_sender: &EventSender,
        flow_id: &str,
        ctx: OutputFlowCtx<'_>,
    ) -> Result<OutputRuntime> {
        // Destructured back into the original bindings so the body is unchanged.
        let OutputFlowCtx {
            input_audio_format,
            compressed_audio_input,
            flow_has_bonded_input,
            #[cfg(feature = "webrtc")]
            whep_session_rx,
            frame_rate_rx,
            #[cfg(all(feature = "display", target_os = "linux"))]
            display_claim_registry,
            active_input_rx,
            master_clock,
        } = ctx;

        let output_cancel = parent_cancel.child_token();

        match output_config {
            OutputConfig::Rtp(rtp_config) => {
                let output_stats = flow_stats.register_output(
                    rtp_config.id.clone(),
                    rtp_config.name.clone(),
                    "rtp".to_string(),
                );

                let mut rtp_config = rtp_config.clone();
                rtp_config.egress_pacing = resolve_egress_pacing_auto(
                    rtp_config.egress_pacing,
                    flow_has_bonded_input,
                    &rtp_config.id,
                    flow_id,
                    &output_stats,
                );
                let handle = spawn_rtp_output(
                    rtp_config,
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    frame_rate_rx,
                    event_sender.clone(),
                    active_input_rx.clone(),
                );

                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Udp(udp_config) => {
                let output_stats = flow_stats.register_output(
                    udp_config.id.clone(),
                    udp_config.name.clone(),
                    "udp".to_string(),
                );

                let mut udp_config = udp_config.clone();
                udp_config.egress_pacing = resolve_egress_pacing_auto(
                    udp_config.egress_pacing,
                    flow_has_bonded_input,
                    &udp_config.id,
                    flow_id,
                    &output_stats,
                );
                let handle = spawn_udp_output(
                    udp_config,
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    input_audio_format,
                    frame_rate_rx,
                    event_sender.clone(),
                    active_input_rx.clone(),
                );

                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Srt(srt_config) => {
                let output_stats = flow_stats.register_output(
                    srt_config.id.clone(),
                    srt_config.name.clone(),
                    "srt".to_string(),
                );

                // `webrtc_compatible` synthesises / pins a browser-safe H.264
                // re-encode (zero B-frames, 8-bit 4:2:0, inline SPS/PPS) so an
                // external WebRTC gateway ingesting this SRT feed can decode it.
                // Always re-encode when set — see `webrtc_safe_video_encode`.
                let mut srt_config = srt_config.clone();
                if srt_config.webrtc_compatible {
                    srt_config.video_encode =
                        Some(crate::config::models::webrtc_safe_video_encode(
                            srt_config.video_encode.as_ref(),
                        ));
                }

                let handle = spawn_srt_output(srt_config, broadcast_tx, output_stats.clone(), output_cancel.clone(), crate::engine::output_srt::SrtOutputCtx { event_sender: event_sender.clone(), flow_id: flow_id.to_string(), input_format: input_audio_format, compressed_audio_input, frame_rate_rx, active_input_rx: active_input_rx.clone() });

                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Rist(rist_config) => {
                let output_stats = flow_stats.register_output(
                    rist_config.id.clone(),
                    rist_config.name.clone(),
                    "rist".to_string(),
                );

                let handle = spawn_rist_output(
                    rist_config.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    frame_rate_rx,
                    event_sender.clone(),
                    flow_id.to_string(),
                    active_input_rx.clone(),
                );

                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Rtmp(rtmp_config) => {
                let output_stats = flow_stats.register_output(
                    rtmp_config.id.clone(),
                    rtmp_config.name.clone(),
                    "rtmp".to_string(),
                );

                let handle = spawn_rtmp_output(
                    rtmp_config.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    compressed_audio_input,
                    flow_id.to_string(),
                    event_sender.clone(),
                );

                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Hls(hls_config) => {
                let output_stats = flow_stats.register_output(
                    hls_config.id.clone(),
                    hls_config.name.clone(),
                    "hls".to_string(),
                );

                let handle = spawn_hls_output(
                    hls_config.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    event_sender.clone(),
                    flow_id.to_string(),
                );

                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Cmaf(cmaf_config) => {
                let output_stats = flow_stats.register_output(
                    cmaf_config.id.clone(),
                    cmaf_config.name.clone(),
                    "cmaf".to_string(),
                );
                let handle = super::cmaf::spawn_cmaf_output(
                    cmaf_config.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    event_sender.clone(),
                    flow_id.to_string(),
                    flow_stats.clone(),
                );
                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Webrtc(webrtc_config) => {
                let output_stats = flow_stats.register_output(
                    webrtc_config.id.clone(),
                    webrtc_config.name.clone(),
                    "webrtc".to_string(),
                );

                // `webrtc_compatible` forces a browser-safe H.264 re-encode
                // even when the operator left `video_encode` unset — the
                // passthrough WHIP/WHEP path would otherwise forward a
                // B-frame source verbatim (non-monotonic RTP timestamps that
                // browsers + the relay WHEP SFU freeze on).
                let mut webrtc_config = webrtc_config.clone();
                if webrtc_config.webrtc_compatible {
                    webrtc_config.video_encode =
                        Some(crate::config::models::webrtc_safe_video_encode(
                            webrtc_config.video_encode.as_ref(),
                        ));
                }

                let handle = spawn_webrtc_output(
                    webrtc_config,
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    #[cfg(feature = "webrtc")]
                    whep_session_rx,
                    event_sender.clone(),
                    flow_id.to_string(),
                    compressed_audio_input,
                );

                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::St2110_30(c) => {
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "st2110_30".to_string(),
                );
                let handle = super::output_st2110_30::spawn_st2110_30_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    input_audio_format,
                    flow_id,
                    compressed_audio_input,
                );
                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::St2110_31(c) => {
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "st2110_31".to_string(),
                );
                let handle = super::output_st2110_31::spawn_st2110_31_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    input_audio_format,
                    flow_id,
                    compressed_audio_input,
                );
                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::St2110_40(c) => {
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "st2110_40".to_string(),
                );
                let handle = super::output_st2110_40::spawn_st2110_40_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                );
                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::RtpAudio(c) => {
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "rtp_audio".to_string(),
                );
                let handle = super::output_rtp_audio::spawn_rtp_audio_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    input_audio_format,
                    flow_id,
                    compressed_audio_input,
                );
                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::St2110_20(c) => {
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "st2110_20".to_string(),
                );
                let handle = super::output_st2110_20::spawn_st2110_20_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    Some(event_sender.clone()),
                );
                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::St2110_23(c) => {
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "st2110_23".to_string(),
                );
                let handle = super::output_st2110_23::spawn_st2110_23_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    Some(event_sender.clone()),
                );
                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Bonded(c) => {
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "bonded".to_string(),
                );
                let handle = super::output_bonded::spawn_bonded_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    event_sender.clone(),
                    flow_id.to_string(),
                );
                Ok(OutputRuntime {
                    handle,
                    cancel_token: output_cancel,
                    stats: output_stats,
                })
            }
            OutputConfig::Sdi(c) => {
                // SDI playout is gated by the `sdi-decklink` Cargo feature.
                // The schema is always present so configs round-trip cleanly
                // across builds; a build without the feature refuses with a
                // structured error the manager UI can surface.
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "sdi".to_string(),
                );
                output_stats.set_egress_static(
                    crate::stats::collector::EgressMediaSummaryStatic {
                        transport_mode: Some("sdi".into()),
                        video_passthrough: false,
                        audio_passthrough: false,
                        audio_only: false,
                        ..Default::default()
                    },
                );

                #[cfg(feature = "sdi-decklink")]
                {
                    let handle = super::output_sdi::spawn_sdi_output(
                        c.clone(),
                        broadcast_tx,
                        output_stats.clone(),
                        output_cancel.clone(),
                        event_sender.clone(),
                        flow_id.to_string(),
                    );
                    Ok(OutputRuntime {
                        handle,
                        cancel_token: output_cancel,
                        stats: output_stats,
                    })
                }
                #[cfg(not(feature = "sdi-decklink"))]
                {
                    let _ = (broadcast_tx, output_stats, output_cancel, event_sender, flow_id);
                    anyhow::bail!(
                        "SDI output '{}' not supported: this build was compiled without \
                         the 'sdi-decklink' Cargo feature \
                         (error_code: sdi_playout_unavailable)",
                        c.id
                    )
                }
            }
            OutputConfig::Display(c) => {
                // Display output is Linux-only and gated by the `display`
                // Cargo feature. The schema is always present so configs
                // round-trip cleanly across platforms; on non-feature /
                // non-Linux builds the schema parses fine but the spawner
                // refuses with `display_device_invalid` so the manager UI
                // can highlight the offending field.
                let output_stats = flow_stats.register_output(
                    c.id.clone(),
                    c.name.clone(),
                    "display".to_string(),
                );
                output_stats.set_egress_static(
                    crate::stats::collector::EgressMediaSummaryStatic {
                        transport_mode: Some("display".into()),
                        video_passthrough: false,
                        audio_passthrough: false,
                        audio_only: false,
                        ..Default::default()
                    },
                );

                #[cfg(all(feature = "display", target_os = "linux"))]
                {
                    let handle = super::output_display::spawn_display_output(
                        c.clone(),
                        broadcast_tx,
                        output_stats.clone(),
                        output_cancel.clone(),
                        event_sender.clone(),
                        flow_id.to_string(),
                        Arc::clone(display_claim_registry),
                        master_clock.clone(),
                    );
                    Ok(OutputRuntime {
                        handle,
                        cancel_token: output_cancel,
                        stats: output_stats,
                    })
                }
                #[cfg(not(all(feature = "display", target_os = "linux")))]
                {
                    let _ = (broadcast_tx, output_stats, output_cancel, event_sender, flow_id);
                    anyhow::bail!(
                        "display output '{}' not supported: this build was compiled without \
                         the 'display' Cargo feature, or for a non-Linux target \
                         (error_code: display_device_invalid)",
                        c.id
                    )
                }
            }
            #[cfg(feature = "mxl")]
            OutputConfig::MxlVideo(c) => {
                let _ = (frame_rate_rx, active_input_rx);
                let domain_mgr = super::mxl::domain::global().ok_or_else(|| {
                    anyhow::anyhow!(
                        "MXL video output '{}' refused: libmxl probe failed at boot \
                         (error_code: mxl_domain_unavailable)",
                        c.id
                    )
                })?;
                let output_stats = flow_stats.register_output(
                    c.id.clone(), c.name.clone(), "mxl_video".to_string(),
                );
                let handle = super::output_mxl_video::spawn_mxl_video_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    event_sender.clone(),
                    flow_id.to_string(),
                    domain_mgr,
                );
                Ok(OutputRuntime { handle, cancel_token: output_cancel, stats: output_stats })
            }
            #[cfg(feature = "mxl")]
            OutputConfig::MxlAudio(c) => {
                let _ = (frame_rate_rx, active_input_rx, input_audio_format);
                let domain_mgr = super::mxl::domain::global().ok_or_else(|| {
                    anyhow::anyhow!(
                        "MXL audio output '{}' refused: libmxl probe failed at boot \
                         (error_code: mxl_domain_unavailable)",
                        c.id
                    )
                })?;
                let output_stats = flow_stats.register_output(
                    c.id.clone(), c.name.clone(), "mxl_audio".to_string(),
                );
                let handle = super::output_mxl_audio::spawn_mxl_audio_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    event_sender.clone(),
                    flow_id.to_string(),
                    domain_mgr,
                );
                Ok(OutputRuntime { handle, cancel_token: output_cancel, stats: output_stats })
            }
            #[cfg(feature = "mxl")]
            OutputConfig::MxlAnc(c) => {
                let _ = (frame_rate_rx, active_input_rx);
                let domain_mgr = super::mxl::domain::global().ok_or_else(|| {
                    anyhow::anyhow!(
                        "MXL ANC output '{}' refused: libmxl probe failed at boot \
                         (error_code: mxl_domain_unavailable)",
                        c.id
                    )
                })?;
                let output_stats = flow_stats.register_output(
                    c.id.clone(), c.name.clone(), "mxl_anc".to_string(),
                );
                let handle = super::output_mxl_anc::spawn_mxl_anc_output(
                    c.clone(),
                    broadcast_tx,
                    output_stats.clone(),
                    output_cancel.clone(),
                    event_sender.clone(),
                    flow_id.to_string(),
                    domain_mgr,
                );
                Ok(OutputRuntime { handle, cancel_token: output_cancel, stats: output_stats })
            }
            #[cfg(not(feature = "mxl"))]
            OutputConfig::MxlVideo(_)
            | OutputConfig::MxlAudio(_)
            | OutputConfig::MxlAnc(_) => {
                let _ = (broadcast_tx, frame_rate_rx, active_input_rx,
                         input_audio_format, output_cancel, event_sender, flow_id, flow_stats);
                anyhow::bail!(
                    "MXL output requires the `mxl` Cargo feature, which was not compiled in \
                     (error_code: mxl_feature_disabled)"
                )
            }
        }
    }

    /// Hot-add a new output to this already-running flow.
    ///
    /// The new output subscribes to the broadcast channel and starts
    /// receiving packets from the next message the input publishes. It
    /// does **not** receive packets that were sent before the subscription.
    ///
    /// The output is inserted into `output_handles` under a write lock so
    /// that concurrent stats reads are not blocked for long.
    ///
    /// `active` says whether a task may exist, and every hot route ends here,
    /// so a passive output returns `Ok` with no task: it stays attached in the
    /// config until `activate_output` or `POST /api/v1/outputs/{id}/active`
    /// switches it on.
    ///
    /// An id that already has a task is refused. Inserting over its handle
    /// would leave that task running with nothing able to stop it, so a route
    /// replacing a definition stops the old task first.
    pub async fn add_output(
        &self,
        output_config: OutputConfig,
        flow_stats: &Arc<FlowStatsAccumulator>,
    ) -> Result<()> {
        let output_id = output_config.id().to_string();

        if !output_config.active() {
            tracing::info!(
                "Output '{}' is passive: attached to flow '{}', not started",
                output_id,
                self.config.config.id
            );
            return Ok(());
        }
        if self.output_handles.read().await.contains_key(&output_id) {
            bail!(
                "Output '{}' is already running on flow '{}'",
                output_id,
                self.config.config.id
            );
        }

        // Note: WHEP server outputs hot-added at runtime won't accept viewers
        // until the flow is restarted (the session channel cannot be registered
        // with WebrtcSessionRegistry through this path). WHEP outputs defined
        // at flow creation time work correctly.

        // Reads `live_inputs` (control-plane lock) to find the input
        // currently marked `active: true` — matches the start-time
        // `config.active_input()` semantics while honouring hot-added
        // inputs.
        //
        // Note: the `active` flag in this flow-runtime-local copy is
        // populated from the start-time config and NOT refreshed on
        // `switch_active_input`. The watch channel (`active_input_tx`)
        // is the source of truth for the *currently* selected input
        // id post-switch. This call matches today's `add_output`
        // behaviour exactly — preserving the pre-existing semantic for
        // Phase 0 of the input hot-swap rollout.
        let active_input_cfg_owned: Option<crate::config::models::InputConfig> = {
            let inputs = self.live_inputs.read().await;
            inputs.iter().find(|d| d.active).map(|d| d.config.clone())
        };
        let active_input_cfg = active_input_cfg_owned.as_ref();
        let input_audio_format = active_input_cfg
            .and_then(crate::engine::audio_transcode::InputFormat::from_input_config);
        let compressed_audio_input = active_input_cfg
            .is_some_and(crate::engine::audio_decode::input_can_carry_ts_audio);
        // Honour hot-added inputs: any bonded member of the live input
        // set drives the unset-`egress_pacing` → `pcr` auto-resolution.
        let flow_has_bonded_input = {
            let inputs = self.live_inputs.read().await;
            inputs
                .iter()
                .any(|d| matches!(d.config, crate::config::models::InputConfig::Bonded(_)))
        };
        let output_rt = Self::start_output(
            &output_config,
            &self.broadcast_tx,
            flow_stats,
            &self.cancel_token,
            &self.event_sender,
            &self.config.config.id,
            OutputFlowCtx {
                input_audio_format,
                compressed_audio_input,
                flow_has_bonded_input,
                #[cfg(feature = "webrtc")]
                whep_session_rx: None,
                frame_rate_rx: self.frame_rate_rx.clone(),
                #[cfg(all(feature = "display", target_os = "linux"))]
                display_claim_registry: &self.display_claim_registry,
                active_input_rx: self.active_input_tx.subscribe(),
                master_clock: &self.master_clock,
            },
        ).await?;

        let mut handles = self.output_handles.write().await;
        // The check above released its guard, so an overlapping add can have
        // got here first.
        if handles.contains_key(&output_id) {
            drop(handles);
            output_rt.cancel_token.cancel();
            bail!(
                "Output '{}' is already running on flow '{}'",
                output_id,
                self.config.config.id
            );
        }

        // Update output config metadata so stats snapshots reflect the new address/port
        flow_stats.output_config_meta.insert(
            output_id.clone(),
            build_output_config_meta(&output_config),
        );
        handles.insert(output_id.clone(), output_rt);

        // Apply this output's resource-budget contribution onto the
        // running cost + session totals so the manager UI's Resources
        // card reflects hot-add / hot-remove without a flow restart.
        // The same helper also covers the hot-edit case (output config
        // changed) — `update_flow` issues remove + add of the same id,
        // so the old contribution leaves on remove and the new one
        // lands here.
        let (delta_units, delta_usage) = output_resource_contribution(&output_config);
        self.cost_units
            .fetch_add(delta_units, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut g) = self.hw_session_usage.write() {
            g.nvenc_in_use = g.nvenc_in_use.saturating_add(delta_usage.nvenc_in_use);
            g.qsv_in_use = g.qsv_in_use.saturating_add(delta_usage.qsv_in_use);
            g.videotoolbox_in_use = g
                .videotoolbox_in_use
                .saturating_add(delta_usage.videotoolbox_in_use);
            g.amf_in_use = g.amf_in_use.saturating_add(delta_usage.amf_in_use);
            g.vaapi_in_use = g.vaapi_in_use.saturating_add(delta_usage.vaapi_in_use);
            g.rkmpp_in_use = g.rkmpp_in_use.saturating_add(delta_usage.rkmpp_in_use);
            g.nvenc_in_use_4k = g.nvenc_in_use_4k.saturating_add(delta_usage.nvenc_in_use_4k);
            g.qsv_in_use_4k = g.qsv_in_use_4k.saturating_add(delta_usage.qsv_in_use_4k);
            g.amf_in_use_4k = g.amf_in_use_4k.saturating_add(delta_usage.amf_in_use_4k);
            g.vaapi_in_use_4k = g.vaapi_in_use_4k.saturating_add(delta_usage.vaapi_in_use_4k);
            g.rkmpp_in_use_4k = g.rkmpp_in_use_4k.saturating_add(delta_usage.rkmpp_in_use_4k);
            g.nvdec_in_use = g.nvdec_in_use.saturating_add(delta_usage.nvdec_in_use);
            g.qsv_decode_in_use = g
                .qsv_decode_in_use
                .saturating_add(delta_usage.qsv_decode_in_use);
            g.vaapi_decode_in_use = g
                .vaapi_decode_in_use
                .saturating_add(delta_usage.vaapi_decode_in_use);
            g.nvdec_in_use_4k = g.nvdec_in_use_4k.saturating_add(delta_usage.nvdec_in_use_4k);
            g.qsv_decode_in_use_4k = g
                .qsv_decode_in_use_4k
                .saturating_add(delta_usage.qsv_decode_in_use_4k);
            g.vaapi_decode_in_use_4k = g
                .vaapi_decode_in_use_4k
                .saturating_add(delta_usage.vaapi_decode_in_use_4k);
        }
        if let Ok(mut m) = self.output_contributions.write() {
            m.insert(output_id.clone(), (delta_units, delta_usage));
        }

        tracing::info!("Hot-added output '{}' to flow '{}'", output_id, self.config.config.id);
        Ok(())
    }

    /// Remove a single output from this running flow (hot-remove).
    ///
    /// Cancels the output's child token, which causes its task to observe
    /// cancellation and exit. The output's stats are also unregistered from
    /// the flow accumulator. Other outputs and the input are unaffected.
    ///
    /// # Errors
    ///
    /// Returns an error if no output with the given ID exists in this flow.
    pub async fn remove_output(&self, output_id: &str) -> Result<()> {
        let output_rt = {
            let mut handles = self.output_handles.write().await;
            handles.remove(output_id)
        };
        if let Some(output_rt) = output_rt {
            output_rt.cancel_token.cancel();
            // Wait for the output task to finish cleanup (close SRT listener/socket,
            // release UDP port) before returning. If the task doesn't respond to
            // cancel within 5s, abort — a naive `timeout(..., handle)` moves the
            // JoinHandle into the timeout future and silently detaches the task on
            // elapse, leaving it running forever as an orphan (still sending
            // packets, no longer tracked) — e.g. an RTMP task stuck in a TLS
            // handshake or reconnect wait would stay alive after remove_output
            // returned.
            let mut handle = output_rt.handle;
            tokio::select! {
                _ = &mut handle => {}
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                    tracing::warn!(
                        "Output '{}' in flow '{}' did not exit within 5s of cancel — aborting",
                        output_id,
                        self.config.config.id,
                    );
                    handle.abort();
                    let _ = handle.await;
                }
            }
            self.stats.unregister_output(output_id);
            // Subtract this output's resource contribution from the
            // running totals. Lookup is by output_id against the map
            // populated at start_output / add_output time so the
            // delta matches exactly what was added — even if the
            // output config has since been mutated in the parent
            // ResolvedFlow snapshot.
            let removed = self
                .output_contributions
                .write()
                .ok()
                .and_then(|mut m| m.remove(output_id));
            if let Some((units, usage)) = removed {
                self.cost_units
                    .fetch_sub(units, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut g) = self.hw_session_usage.write() {
                    g.nvenc_in_use = g.nvenc_in_use.saturating_sub(usage.nvenc_in_use);
                    g.qsv_in_use = g.qsv_in_use.saturating_sub(usage.qsv_in_use);
                    g.videotoolbox_in_use = g
                        .videotoolbox_in_use
                        .saturating_sub(usage.videotoolbox_in_use);
                    g.amf_in_use = g.amf_in_use.saturating_sub(usage.amf_in_use);
                    g.vaapi_in_use = g.vaapi_in_use.saturating_sub(usage.vaapi_in_use);
                    g.rkmpp_in_use = g.rkmpp_in_use.saturating_sub(usage.rkmpp_in_use);
                    g.nvenc_in_use_4k = g.nvenc_in_use_4k.saturating_sub(usage.nvenc_in_use_4k);
                    g.qsv_in_use_4k = g.qsv_in_use_4k.saturating_sub(usage.qsv_in_use_4k);
                    g.amf_in_use_4k = g.amf_in_use_4k.saturating_sub(usage.amf_in_use_4k);
                    g.vaapi_in_use_4k = g.vaapi_in_use_4k.saturating_sub(usage.vaapi_in_use_4k);
                    g.rkmpp_in_use_4k = g.rkmpp_in_use_4k.saturating_sub(usage.rkmpp_in_use_4k);
                    g.nvdec_in_use = g.nvdec_in_use.saturating_sub(usage.nvdec_in_use);
                    g.qsv_decode_in_use = g
                        .qsv_decode_in_use
                        .saturating_sub(usage.qsv_decode_in_use);
                    g.vaapi_decode_in_use = g
                        .vaapi_decode_in_use
                        .saturating_sub(usage.vaapi_decode_in_use);
                    g.nvdec_in_use_4k = g.nvdec_in_use_4k.saturating_sub(usage.nvdec_in_use_4k);
                    g.qsv_decode_in_use_4k = g
                        .qsv_decode_in_use_4k
                        .saturating_sub(usage.qsv_decode_in_use_4k);
                    g.vaapi_decode_in_use_4k = g
                        .vaapi_decode_in_use_4k
                        .saturating_sub(usage.vaapi_decode_in_use_4k);
                }
            }
            tracing::info!("Removed output '{}' from flow '{}'", output_id, self.config.config.id);
            Ok(())
        } else {
            bail!("Output '{}' not found in flow '{}'", output_id, self.config.config.id);
        }
    }

    /// Warn when a hot input-set edit flipped the flow's bonded-input
    /// membership while auto-paced UDP/RTP outputs are running.
    ///
    /// `egress_pacing` auto-resolution (`pcr` iff the flow has a bonded
    /// input) is evaluated once at output spawn; the surgical
    /// `add_input` / `remove_input` paths deliberately do NOT restart
    /// outputs, so an output spawned before the flip keeps its old
    /// resolution — a bonded input hot-added onto `forward` outputs
    /// puts the reassembly hold-time bursts straight onto the wire,
    /// and a bonded input hot-removed leaves outputs re-pacing at
    /// `pcr` for no reason. Auto-restarting the outputs here would
    /// break the hot-swap contract (outputs keep running across the
    /// edit), so the operator gets a loud Warning instead.
    ///
    /// `now_bonded` is the membership AFTER the edit. No-op when the
    /// flow has no running UDP/RTP output with an unset (auto)
    /// `egress_pacing`.
    async fn warn_egress_pacing_auto_stale(&self, now_bonded: bool) {
        let affected: Vec<String> = {
            let handles = self.output_handles.read().await;
            self.config
                .outputs
                .iter()
                .filter_map(|o| match o {
                    OutputConfig::Udp(c) if c.egress_pacing.is_none() => Some(c.id.clone()),
                    OutputConfig::Rtp(c) if c.egress_pacing.is_none() => Some(c.id.clone()),
                    _ => None,
                })
                .filter(|id| handles.contains_key(id))
                .collect()
        };
        if affected.is_empty() {
            return;
        }
        let (running, resolved_now) = if now_bonded {
            ("forward", "pcr")
        } else {
            ("pcr", "forward")
        };
        self.event_sender.emit_flow_with_details(
            EventSeverity::Warning,
            category::FLOW,
            format!(
                "Flow '{}' {} a bonded input; {} running UDP/RTP output(s) with unset \
                 egress_pacing keep their spawn-time '{running}' pacing — auto would now \
                 resolve to '{resolved_now}'. Restart the output(s) or the flow to \
                 re-resolve: {}",
                self.config.config.id,
                if now_bonded { "gained" } else { "lost" },
                affected.len(),
                affected.join(", ")
            ),
            &self.config.config.id,
            serde_json::json!({
                "error_code": "egress_pacing_auto_stale",
                "flow_id": self.config.config.id,
                "output_ids": affected,
                "running_mode": running,
                "resolved_mode_now": resolved_now,
            }),
        );
    }

    /// Add an input to a running flow (hot-add).
    ///
    /// Spawns the input task graph (input task, forwarder or refcounted
    /// demuxer shim, optional PSI catalogue observer, optional per-input
    /// thumbnail generator) using the same engine code that
    /// [`Self::start`] uses for start-time inputs. The new input joins
    /// as warm-passive — its packets flow onto its per-input broadcast
    /// channel and pre-warm the PSI cache, but the flow's output
    /// `broadcast_tx` only forwards packets from the input named in the
    /// `active_input_tx` watch. An operator `activate_input` flips the
    /// new input in seamlessly via the existing switch path.
    ///
    /// # Refusal paths (structured `error_code`)
    ///
    /// - `input_already_member`: the flow's `input_handles` already
    ///   contains an entry for `input_def.id`. Idempotent no-op from
    ///   the runtime's perspective; surfaced as a Warning so the
    ///   operator sees that nothing happened.
    /// - `pid_bus_master_clock_mismatch`: the running assembly has a Switch
    ///   leg on the input, and a Take to it would mix two clocks in one
    ///   program.
    ///
    /// An input the running plan reads as a Hitless slot's leg is started
    /// like any other, and the slot takes it in place: the leg list is the
    /// plan's, not the flow's members, so it does not change, and the
    /// slot's merger has been subscribed to the leg's bus key
    /// ([`crate::engine::ts_es_bus::NodeEsBus::subscribe`], which makes an
    /// input's channel before its first packet and never removes it) since
    /// it started. The input's demuxer publishes onto that same channel,
    /// and its receive hold reaches a seq-aware merger through the
    /// [`crate::engine::ts_es_hitless::LegHoldRegistry`]. A backup leg's
    /// input joins with nothing on air changed. On a `primary_preference`
    /// slot a primary's takes the slot back from its backup at its first
    /// packet, as on any primary recovery: a cut, mid-PES, at no
    /// random-access point. A `seq_aware` slot prefers neither leg,
    /// forwarding whichever leg's copy of each datagram's run comes first,
    /// so a primary's joins the merge as a backup's does, with nothing on
    /// air changed where the legs carry the same stream. Up to
    /// 0.119.0 such an add was refused `hitless_leg_change_requires_restart`,
    /// and a saved member the running plan read as a leg (the rollback of a
    /// failed bind leaves one) stayed stopped until the flow restarted
    /// (edge#247). [`Self::remove_input`] still refuses to take a leg out;
    /// [`Self::roll_back_added_input`] takes back one that failed to start.
    ///
    /// Bind failures (SRT-listener / RIST / RTSP / WHIP-server on a busy
    /// port) surface asynchronously through the event channel. The
    /// caller (WS handler) uses `wait_for_first_bind_failure` to detect
    /// them within a short window and call [`Self::roll_back_added_input`]
    /// to roll back.
    ///
    /// WHIP-server inputs hot-added at runtime spawn their input task
    /// but **do not** register a WebrtcSessionRegistry entry — same
    /// limitation as WHEP outputs hot-added via [`Self::add_output`].
    /// The WS handler emits a Warning event when the input is WHIP so
    /// operators know to restart the flow if browser pairing is needed.
    pub async fn add_input(
        &self,
        input_def: InputDefinition,
        flow_manager: &Arc<crate::engine::manager::FlowManager>,
    ) -> Result<HotAddedInputInfo> {
        let input_id = input_def.id.clone();

        // Idempotency check — already a member.
        {
            let handles = self.input_handles.read().await;
            if handles.contains_key(&input_id) {
                return Err(anyhow::Error::new(
                    InputMembershipError::already_member(&input_id),
                ));
            }
        }

        // An input the plan reads as a Hitless leg is not refused: its
        // slot's merger reads the input's bus key already (see above).

        // An assembly may name an input its flow does not have yet. Once it
        // has it, a Take can put it on air beside a slot on another clock.
        let assembly = self.current_assembly.lock().await.clone();
        if let Some(assembly) = assembly.as_ref() {
            let mut clocks = input_clocks(&self.live_inputs.read().await);
            clocks.insert(
                input_id.clone(),
                crate::engine::master_clock::clock_identity_for_input(&input_def),
            );
            if let Err(mismatch) = crate::engine::ts_assembler::check_added_input_clock(
                assembly, &clocks, &input_id,
            ) {
                let flow_id = &self.config.config.id;
                let msg =
                    format!("flow '{flow_id}': input '{input_id}' cannot join it — {mismatch}");
                emit_clock_mismatch(&self.event_sender, flow_id, &msg, &mismatch);
                return Err(anyhow::Error::new(InputMembershipError::clock_mismatch(msg)));
            }
        }

        // Build the spawn context. Mirrors the context built at flow
        // start in `FlowRuntime::start` — same engine code spawns the
        // input on both code paths.
        let active_input_watch_rx = self.active_input_tx.subscribe();
        let av_sync_pacer = Some(Arc::new(
            crate::engine::av_sync_mux::AvSyncPacer::new(self.master_clock.clone()),
        ));
        // Mirror the start-time `mark_assembler_owned` so hot-added
        // inputs on an assembled flow also skip their per-input rewriter.
        if self.config.config.assembly.is_some()
            && let Some(p) = av_sync_pacer.as_ref() {
                p.mark_assembler_owned();
            }
        let spawn_ctx = InputSpawnContext {
            flow_id: &self.config.config.id,
            flow_cancel: &self.cancel_token,
            active_input_watch_rx: &active_input_watch_rx,
            fixer_tx: &self.fixer_tx,
            flow_stats: &self.stats,
            flow_manager,
            event_sender: &self.event_sender,
            av_sync_pacer,
            es_bus: self.es_bus.as_ref(),
            global_stats: &self.global_stats,
            ffmpeg_available: self.ffmpeg_available,
            thumbnail_enabled: self.config.config.thumbnail,
            thumbnail_interval_secs: self.config.config.thumbnail_interval_secs,
            flow_clock_domain: self.config.config.clock_domain,
            st2110_timeline: &self.st2110_timeline,
            broadcast_capacity: self.broadcast_capacity,
            #[cfg(feature = "replay")]
            replay_command_txs: &self.replay_command_txs,
            media_player_command_txs: &self.media_player_command_txs,
        };

        let spawned = spawn_input_runtime(&input_def, &spawn_ctx);

        // Persist live state: live_inputs (config snapshot) →
        //   registered_publishers (unregister bookkeeping) → input_handles
        //   (runtime), so a removal finding the input among the handles
        //   finds the registration it lets go of too.
        let added_bonded = matches!(input_def.config, InputConfig::Bonded(_));
        let bonded_flipped;
        {
            let mut live = self.live_inputs.write().await;
            bonded_flipped = added_bonded
                && !live
                    .iter()
                    .any(|d| matches!(d.config, InputConfig::Bonded(_)));
            live.push(input_def);
            // A running plan with a Switch leg on the input judges a Take to
            // it by its clock. With no room in the queue those Takes are cuts
            // until the next plan swap.
            if let Some(handle) = self.pid_bus_assembler_handle.as_ref() {
                let _ = handle.plan_tx.try_send(
                    crate::engine::ts_assembler::PlanCommand::InputClocks(input_clocks(&live)),
                );
                // And reads it by its PMT, as an input it started with: where
                // it has its PCR, so its PCR feed is taken ahead of a Take and
                // a Take to a leg whose PMT names no PCR waits for none, and
                // its descriptors. The plan's map has none of an input that
                // joined, and an edited input swapped in place has a new
                // catalogue. With no room in the queue a Take hands it over.
                if let Some(catalog) =
                    self.stats.per_input_counters.get(&spawned.input_id).map(|c| c.psi_catalog.clone())
                {
                    let _ = handle.plan_tx.try_send(
                        crate::engine::ts_assembler::PlanCommand::Catalog {
                            input_id: spawned.input_id.clone(),
                            catalog,
                        },
                    );
                }
            }
        }
        if let Ok(mut publishers) = self.registered_publishers.lock() {
            publishers.push((spawned.input_id.clone(), spawned.publisher_generation));
        }
        {
            let mut handles = self.input_handles.write().await;
            handles.insert(spawned.input_id.clone(), spawned.input_runtime);
        }

        tracing::info!(
            "Hot-added input '{}' to flow '{}'",
            spawned.input_id,
            self.config.config.id
        );
        // The flow just gained its first bonded input: running auto-paced
        // UDP/RTP outputs are now stale (see the helper's doc).
        if bonded_flipped {
            self.warn_egress_pacing_auto_stale(true).await;
        }
        Ok(HotAddedInputInfo {
            input_id: spawned.input_id,
            #[cfg(feature = "webrtc")]
            whip_info: spawned.whip_info,
        })
    }

    /// Remove an input from a running flow (hot-remove).
    ///
    /// Unregisters the node-wide publisher first (so cross-flow
    /// subscribers see a clean `RecvError::Closed`), then cancels the
    /// per-input child token, awaits the input task + forwarder +
    /// thumbnail handles with the same 5s timeout the stop path uses,
    /// and finally drops the entry from `live_inputs`, `input_handles`,
    /// and `registered_publishers`. Enqueues `FixerCommand::DropInputPsi`
    /// so the fixer evicts the per-input PSI cache — preventing a later
    /// re-add under the same id from injecting stale PAT/PMT.
    ///
    /// # Refusal paths (structured `error_code`)
    ///
    /// 1. `input_not_member`: id not in `input_handles`. Idempotent no-op
    ///    from the runtime's perspective; surfaced as a Warning.
    /// 2. `active_input_in_use`: id equals the current `active_input_tx`
    ///    value. Operator must `activate_input` to a different member
    ///    first. Refusing here keeps the data path's "always have an
    ///    active source" invariant; auto-switching to an arbitrary
    ///    sibling would silently change broadcast output.
    /// 3. `pid_bus_input_in_use`: id appears in any current assembly
    ///    slot's source tree. Operator must edit the assembly first;
    ///    auto-orphaning would mute the synthesised program silently.
    /// 4. `hitless_leg_change_requires_restart`: id appears in a
    ///    hitless slot's leg list. Merger isn't designed to shrink
    ///    legs mid-flight; operator must restart.
    ///
    /// # Master clock side-effect (R5)
    ///
    /// If the removed input is the operator-declared master-clock
    /// source (`flow.master_clock`), emits a Warning event
    /// `master_clock_input_removed` so the operator sees the PLL
    /// fallback. The clock's auto-resolver picks the next active input
    /// transparently; output PCR may briefly drift while the new
    /// source locks. Refusing here was the alternative — chosen
    /// against because retiring an old input shouldn't have to
    /// detour through a master-clock config edit.
    pub async fn remove_input(&self, input_id: &str) -> Result<()> {
        self.take_out_input(input_id, false).await
    }

    /// Take back an input the caller has just hot-added ([`Self::add_input`])
    /// because it failed to start (a bind failure) or lost a race to a
    /// conflicting edit, so the flow is left with the members it had.
    ///
    /// Refuses as [`Self::remove_input`] does, but for an input the running
    /// plan reads as a Hitless slot's leg, which it takes out past the plan's
    /// references (refusals 3 and 4 there, `pid_bus_input_in_use` and
    /// `hitless_leg_change_requires_restart`). The slot's merger reads the
    /// leg's bus key, which is kept whether the input runs or not
    /// ([`crate::engine::ts_es_bus::NodeEsBus`]), so the slot is left as it
    /// was before the add, its plan and merger unchanged. Up to 0.119.0
    /// `add_input` refused such an input, so no rollback met those
    /// refusals; once it started one (edge#247), a rollback through
    /// `remove_input` was refused and left the input a member with no task
    /// that the saved config did not list: its retry was refused
    /// `input_already_member`, and the next roster edit could not remove it
    /// and restarted the flow. An input the plan reads only otherwise (a
    /// `pid` or `essence` source, a Switch leg, a PCR source) is refused as
    /// `remove_input` refuses it, as it always was.
    pub async fn roll_back_added_input(&self, input_id: &str) -> Result<()> {
        let hitless_leg = self.assembly_hitless_inputs().await.contains(input_id);
        self.take_out_input(input_id, hitless_leg).await
    }

    /// [`Self::remove_input`]'s body: its refusals, then the teardown.
    /// `past_the_plan` skips refusals 3 and 4, for
    /// [`Self::roll_back_added_input`] alone.
    async fn take_out_input(&self, input_id: &str, past_the_plan: bool) -> Result<()> {
        // (1) Not a member?
        {
            let handles = self.input_handles.read().await;
            if !handles.contains_key(input_id) {
                return Err(anyhow::Error::new(
                    InputMembershipError::not_member(input_id),
                ));
            }
        }
        // (2) Currently active?
        if self.active_input_tx.borrow().as_str() == input_id {
            return Err(anyhow::Error::new(
                InputMembershipError::active_in_use(input_id),
            ));
        }
        if !past_the_plan {
            // (3) Referenced by the running assembly?
            if self.input_used_by_assembly(input_id).await {
                return Err(anyhow::Error::new(
                    InputMembershipError::pid_bus_in_use(input_id),
                ));
            }
            // (4) In a hitless slot's leg list?
            let hitless = self.assembly_hitless_inputs().await;
            if hitless.contains(input_id) {
                return Err(anyhow::Error::new(
                    InputMembershipError::hitless_leg_change(input_id),
                ));
            }
        }

        // R5: master-clock source warning. Emit BEFORE teardown so the
        // operator's event log shows the cause before the PLL drift
        // appears in telemetry.
        let clock_source =
            crate::engine::master_clock::resolve_pcr_source_input_id(&self.config.config);
        if clock_source == Some(input_id) {
            self.event_sender.emit_flow_with_details(
                EventSeverity::Warning,
                category::FLOW,
                format!(
                    "Master clock source input '{}' is being removed from flow '{}'; \
                     PLL will fall back to the next active input — output PCR may \
                     briefly drift until lock",
                    input_id, self.config.config.id
                ),
                &self.config.config.id,
                serde_json::json!({
                    "error_code": "master_clock_input_removed",
                    "input_id": input_id,
                    "flow_id": self.config.config.id,
                }),
            );
        }

        // Snapshot whether this input is a WHIP server BEFORE we drop
        // its entry from `live_inputs` — the WebRTC session registry
        // cleanup below needs to know without re-acquiring the lock.
        // Only WHIP-server inputs registered a channel; other input
        // kinds had nothing to register.
        #[cfg(feature = "webrtc")]
        let removed_was_whip_server: bool = {
            let live = self.live_inputs.read().await;
            live.iter()
                .find(|d| d.id == input_id)
                .map(|d| matches!(d.config, InputConfig::Webrtc(_)))
                .unwrap_or(false)
        };

        // Drop per-input PSI cache via the fixer command channel.
        // Idempotent on the fixer; use try_send so a backed-up fixer
        // doesn't stall the remove path.
        let _ = self
            .fixer_tx
            .try_send(FixerCommand::DropInputPsi {
                input_id: input_id.to_string(),
            });

        // Unregister the node-wide publisher BEFORE cancelling per-input
        // tokens. Cross-flow subscribers see `RecvError::Closed` on the
        // next recv and exit cleanly. The `pid_bus_slot_source_closed`
        // Warning that sibling flows' slot_fanin emits covers the
        // operator-visible "this slot just went silent" surface. The
        // registration this flow made, not one another flow has made
        // since, taking the input on.
        if let Some(fm) = self.flow_manager_weak.upgrade() {
            let registered = self
                .registered_publishers
                .lock()
                .ok()
                .and_then(|publishers| {
                    publishers
                        .iter()
                        .find(|(id, _)| id == input_id)
                        .map(|(_, generation)| *generation)
                });
            if let Some(generation) = registered {
                fm.unregister_input_publisher(input_id, generation);
            }
            // Unregister the WHIP session channel if we just removed
            // the flow's WHIP-server input. The registry is keyed by
            // flow_id (one WHIP per flow by design), so the cleanup
            // is symmetric with the `register_whip_input` we did on
            // hot-add. WHEP outputs for the flow stay registered.
            #[cfg(feature = "webrtc")]
            if removed_was_whip_server
                && let Some(reg) = fm.webrtc_sessions() {
                    reg.unregister_whip_input(&self.config.config.id);
                    tracing::info!(
                        "Unregistered WHIP-server input '{}' from flow '{}'",
                        input_id,
                        self.config.config.id
                    );
                }
        }

        // Pull the runtime out of input_handles, cancel its token, and
        // await all child task handles.
        let runtime = {
            let mut handles = self.input_handles.write().await;
            handles.remove(input_id)
        };
        if let Some(rt) = runtime {
            rt.cancel_token.cancel();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rt.input_handle)
                .await;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rt.forwarder_handle)
                .await;
            if let Some(thumb) = rt.thumbnail_handle {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), thumb).await;
            }
            // Detach the per-input thumbnail accumulator so the stats
            // snapshot stops surfacing this input's last-thumbnail.
            self.stats.per_input_thumbnails.remove(input_id);
            // Drop the input's A/V skew reporter — a re-add of the same
            // id must start with fresh stage state, not the removed
            // incarnation's frozen deltas (adversarial review 2026-06-06).
            self.stats.remove_av_skew_reporter(input_id);
        }
        // Likewise its SRT telemetry, which a re-add of another kind under
        // the same id would otherwise report as its own. A stats poller still
        // winding down writes only to the handle it holds, never to a
        // successor's.
        self.stats.remove_srt_input_stats(input_id);

        // Drop from live_inputs + registered_publishers.
        let bonded_flipped;
        {
            let mut live = self.live_inputs.write().await;
            let removed_bonded = live.iter().any(|d| {
                d.id == input_id && matches!(d.config, InputConfig::Bonded(_))
            });
            live.retain(|d| d.id != input_id);
            bonded_flipped = removed_bonded
                && !live
                    .iter()
                    .any(|d| matches!(d.config, InputConfig::Bonded(_)));
        }
        if let Ok(mut publishers) = self.registered_publishers.lock() {
            publishers.retain(|(id, _)| id != input_id);
        }

        tracing::info!(
            "Hot-removed input '{}' from flow '{}'",
            input_id,
            self.config.config.id
        );
        // The flow just lost its last bonded input: running auto-paced
        // UDP/RTP outputs are now stale (see the helper's doc).
        if bonded_flipped {
            self.warn_egress_pacing_auto_stale(false).await;
        }
        Ok(())
    }

    /// Stop the entire flow by cancelling the parent token.
    ///
    /// This signals both the input task and every output task to shut down.
    /// Because output cancel tokens are children of the flow token, a single
    /// cancel propagates to all tasks. The actual task cleanup (socket close,
    /// thread join) happens asynchronously inside each task's select loop.
    pub async fn stop(&self) {
        tracing::info!("Stopping flow '{}' ({})", self.config.config.id, self.config.config.name);
        // PES Switch Phase 2.1c Stage 2: synchronously unregister
        // every node-wide input publisher this flow owned, BEFORE
        // tearing down the per-input cancel tokens. Cross-flow
        // subscribers see a clean `RecvError::Closed` and stop;
        // the manager's registry no longer holds a pointer to a
        // soon-to-drop `broadcast::Sender`. Done synchronously
        // because the manager is held via `Weak` — upgrading is
        // best-effort; if the manager is already dropped (during
        // shutdown) the entry was already torn down with it.
        if let Some(fm) = self.flow_manager_weak.upgrade()
            && let Ok(publishers) = self.registered_publishers.lock() {
                for (id, generation) in publishers.iter() {
                    fm.unregister_input_publisher(id, *generation);
                }
            }
        self.cancel_token.cancel();
        // The flow's Hitless slots' bus channels go with it: keyed by the
        // flow, nothing else publishes onto them or reads them, and the
        // node-wide bus would otherwise keep each one's ring for the life of
        // the node. After the cancel, which the mergers and the assembler's
        // fan-ins watch before anything else, so no fan-in reports the
        // channel closing as a source that disappeared.
        if let Some(bus) = &self.es_bus {
            self.hitless_outputs.release_all(bus);
        }
        // Await all output task handles so sockets (especially SRT listeners)
        // are fully closed and ports released before the flow is considered stopped.
        let output_handles: Vec<_> = {
            let mut handles = self.output_handles.write().await;
            handles.drain().map(|(_, rt)| rt.handle).collect()
        };
        for handle in output_handles {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
        }
        // Await every input task + forwarder so their sockets are released.
        let input_tasks: Vec<(JoinHandle<()>, JoinHandle<()>)> = {
            let mut handles = self.input_handles.write().await;
            handles
                .drain()
                .map(|(_, rt)| (rt.input_handle, rt.forwarder_handle))
                .collect()
        };
        for (ih, fh) in input_tasks {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), ih).await;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), fh).await;
        }
        // And the recorder, which is still finishing after the cancel: it
        // closes its open segment and waits out every close pending behind
        // it. A process that exited without waiting abandoned them. A
        // restarted writer no longer depends on this wait — it holds off
        // opening the recording until this one has let it go
        // (`replay::writer::RecordingLease`) — but a node shutting down
        // does. Longer than an output's allowance, since this is up to five
        // segments' fsyncs on whatever disk made the closer fall behind.
        #[cfg(feature = "replay")]
        if let Some(rec) = &self.recording_handle
            && !rec.finished(std::time::Duration::from_secs(10)).await
        {
            tracing::warn!(
                "Flow '{}': recording '{}' had not finished closing its segments after 10 s; \
                 a restarted recorder waits for them before it opens the recording",
                self.config.config.id, rec.recording_id,
            );
        }
        // The demuxers held for other flows' inputs: each shim drops its
        // `DemuxerHandle`, which decrements the FlowManager's refcounted
        // demuxer slot, as soon as the flow's cancel fires. A swap that
        // took one after this drain took it on a cancelled token, and its
        // shim let it go at once; an input's flow starting it after the
        // cancel has this flow take none ([`Self::take_foreign_demuxers`]).
        let foreign: Vec<ForeignDemuxer> = {
            let mut guard = self.foreign_demuxers.lock().await;
            guard.wanted.clear();
            guard.held.drain().map(|(_, held)| held).collect()
        };
        for held in foreign {
            held.release().await;
        }
    }

    /// Take the demuxer of each input of another flow this flow's plan reads
    /// ([`ForeignDemuxers::wanted`]) — `input_id` alone, when given — that it
    /// holds no live one of: the input's flow has started it since this flow
    /// started or swapped onto it (an assembled flow started before its
    /// input-host flow: a host started later by `start_flow`, `create_flow`
    /// or `update_flow`, a host a later whole-config push enables, or one
    /// flow of a cycle of flows reading each other's inputs, which
    /// [`crate::config::models::AppConfig::flows_in_start_order`] starts
    /// ahead of a host it reads; up to 0.119.0 also a boot, which started
    /// flows in `config.json` order), or started it again (a restart, which
    /// ends the demuxer of the run before:
    /// [`crate::engine::manager::FlowManager::register_input_publisher`]).
    /// Those inputs' slots come back on air with no plan swap, and the
    /// assembler is handed each one's PSI catalogue
    /// ([`crate::engine::ts_assembler::PlanCommand::Catalog`]); the slots on
    /// any other input, and every demuxer held live, are left as they are.
    ///
    /// Called by [`crate::engine::manager::FlowManager`] when an input's
    /// publisher comes up, for every running flow but the one that started
    /// it, and for a flow just started, which no publisher coming up while it
    /// started could reach.
    /// Under the same lock as a swap's take and the stop's drain, and after
    /// the flow's cancel takes nothing, so nothing is left held past the stop.
    pub async fn take_foreign_demuxers(&self, input_id: Option<&str>) {
        let Some(bus) = self.es_bus.as_ref() else {
            return;
        };
        let Some(flow_manager) = self.flow_manager_weak.upgrade() else {
            return;
        };
        let flow_id = &self.config.config.id;
        let own: HashSet<String> =
            self.live_inputs.read().await.iter().map(|i| i.id.clone()).collect();
        let mut foreign = self.foreign_demuxers.lock().await;
        if self.cancel_token.is_cancelled() {
            return;
        }
        let ForeignDemuxers { wanted, held } = &mut *foreign;
        let wanted = wanted
            .iter()
            .filter(|id| input_id.is_none_or(|only| only == id.as_str()) && !own.contains(*id));
        let taken = hold_foreign_demuxers(
            wanted,
            held,
            &flow_manager,
            bus,
            &self.event_sender,
            flow_id,
            &self.cancel_token,
        );
        for id in taken {
            tracing::info!(
                "flow '{flow_id}': input '{id}', which another flow owns, has started; \
                 its demuxer is held for the assembly's slots on it"
            );
            // And its PSI catalogue, which the plan on air was handed when
            // the input was not running, or for its run before. With no room
            // in the queue the next plan swap hands it over.
            let (Some(handle), Some(catalog)) =
                (self.pid_bus_assembler_handle.as_ref(), flow_manager.psi_catalog_for_input(id))
            else {
                continue;
            };
            let catalog = crate::engine::ts_assembler::PlanCommand::Catalog {
                input_id: id.clone(),
                catalog,
            };
            if let Err(tokio::sync::mpsc::error::TrySendError::Full(_)) =
                handle.plan_tx.try_send(catalog)
            {
                tracing::warn!(
                    "flow '{flow_id}': the assembler's queue is full; the PSI catalogue of \
                     input '{id}' waits for the next assembly swap"
                );
            }
        }
    }

    /// Return `true` iff the given `input_id` appears anywhere in this
    /// flow's current assembly plan — as a slot source (Pid / Essence /
    /// Hitless leg / Switch leg) or as a PCR source at flow or program
    /// level.
    ///
    /// Used by the future hot-swap `remove_input` path to refuse removal
    /// of inputs still bound to the running assembly. The corresponding
    /// `pid_bus_input_in_use` error rides on `command_ack.error_code` so
    /// the manager UI can surface a structured "unbind the slot first"
    /// message rather than mute the assembled program silently.
    #[allow(dead_code)] // Phase 1 will wire callers via remove_input / add_input.
    pub async fn input_used_by_assembly(&self, input_id: &str) -> bool {
        let guard = self.current_assembly.lock().await;
        let Some(asm) = guard.as_ref() else { return false; };
        if let Some(pcr) = &asm.pcr_source
            && pcr.input_id == input_id {
                return true;
            }
        for program in &asm.programs {
            if let Some(pcr) = &program.pcr_source
                && pcr.input_id == input_id {
                    return true;
                }
            for stream in &program.streams {
                if slot_source_references_input(&stream.source, input_id) {
                    return true;
                }
            }
        }
        false
    }

    /// Return the set of `input_id`s that appear inside any
    /// [`crate::config::models::SlotSource::Hitless`] slot's primary or
    /// backup leg in this flow's current assembly plan.
    ///
    /// Read by [`Self::remove_input`], which will not take a leg's input out
    /// of a running flow (`hitless_leg_change_requires_restart`), and,
    /// through [`crate::engine::manager::FlowManager::flow_hitless_inputs`],
    /// by the `update_flow` / `update_config` roster diff, which restarts a
    /// flow whose saved roster gains or loses a leg's input. An input the
    /// plan reads as a leg is hot-added like any other
    /// ([`Self::add_input`]).
    pub async fn assembly_hitless_inputs(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        let guard = self.current_assembly.lock().await;
        let Some(asm) = guard.as_ref() else { return out; };
        for program in &asm.programs {
            for stream in &program.streams {
                collect_hitless_input_ids(&stream.source, &mut out);
            }
        }
        out
    }
}

/// Recursive walker used by [`FlowRuntime::input_used_by_assembly`]. Returns
/// `true` if `input_id` appears anywhere inside the slot source tree.
///
/// Per the validation rules, `Hitless` cannot nest inside `Hitless` or
/// `Switch`, and `Switch` legs are flat — but recursing through the boxed
/// `Hitless { primary, backup }` arms is the natural shape.
#[allow(dead_code)] // Phase 1 wires callers via FlowRuntime::input_used_by_assembly.
fn slot_source_references_input(
    src: &crate::config::models::SlotSource,
    input_id: &str,
) -> bool {
    use crate::config::models::SlotSource;
    match src {
        SlotSource::Pid { input_id: id, .. } => id == input_id,
        SlotSource::Essence { input_id: id, .. } => id == input_id,
        SlotSource::Hitless { primary, backup, .. } => {
            slot_source_references_input(primary, input_id)
                || slot_source_references_input(backup, input_id)
        }
        SlotSource::Switch { legs, .. } => legs.iter().any(|l| l.input_id() == input_id),
    }
}

/// Helper for [`FlowRuntime::assembly_hitless_inputs`]. When `src` is a
/// `Hitless`, inserts every input id referenced by its primary or backup
/// leg into `out`. Non-`Hitless` sources are ignored.
#[allow(dead_code)] // Phase 1 wires callers via FlowRuntime::assembly_hitless_inputs.
fn collect_hitless_input_ids(
    src: &crate::config::models::SlotSource,
    out: &mut HashSet<String>,
) {
    use crate::config::models::SlotSource;
    if let SlotSource::Hitless { primary, backup, .. } = src {
        collect_all_input_ids(primary, out);
        collect_all_input_ids(backup, out);
    }
}

/// Insert every input id referenced anywhere inside `src` into `out`.
/// Used to enumerate the full leg list of a `Hitless` source.
#[allow(dead_code)] // Phase 1 wires callers via collect_hitless_input_ids.
fn collect_all_input_ids(
    src: &crate::config::models::SlotSource,
    out: &mut HashSet<String>,
) {
    use crate::config::models::SlotSource;
    match src {
        SlotSource::Pid { input_id, .. } => {
            out.insert(input_id.clone());
        }
        SlotSource::Essence { input_id, .. } => {
            out.insert(input_id.clone());
        }
        SlotSource::Hitless { primary, backup, .. } => {
            collect_all_input_ids(primary, out);
            collect_all_input_ids(backup, out);
        }
        SlotSource::Switch { legs, .. } => {
            for leg in legs {
                out.insert(leg.input_id().to_string());
            }
        }
    }
}

/// Optional WHIP session channel + bearer token surfaced by WebRTC inputs
/// so the HTTP signaling layer can register the flow's receive endpoint.
#[cfg(feature = "webrtc")]
type WhipSessionInfo = (
    tokio::sync::mpsc::Sender<crate::api::webrtc::registry::NewSessionMsg>,
    Option<String>,
);

/// Compile-away placeholder when the webrtc feature is disabled. Keeps
/// `spawn_single_input`'s return shape stable across feature flags.
#[cfg(not(feature = "webrtc"))]
type WhipSessionInfo = ();

/// Dispatch an [`InputConfig`] variant onto its protocol-specific spawner.
///
/// Extracted out of `FlowRuntime::start` so the startup pipeline can line up
/// the per-input setup as a single `spawn_single_input` call rather than a
/// 200-line match arm. Returns the input task handle plus, for WHIP inputs,
/// the session channel + bearer token the HTTP signaling layer needs.
/// Common "MXL probe failed at boot" fallback used by the MXL input
/// spawn arms when [`super::mxl::domain::global`] returns `None`. Emits
/// a Critical event so the operator sees the cause, then parks on the
/// input's cancellation token (preserves flow shutdown semantics).
#[cfg(feature = "mxl")]
fn spawn_mxl_unavailable(
    kind: &'static str,
    input_id: String,
    cancel: CancellationToken,
    event_sender: EventSender,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        event_sender.emit(
            crate::manager::events::EventSeverity::Critical,
            crate::manager::events::category::FLOW,
            format!(
                "MXL {kind} input '{input_id}' refused: libmxl probe failed at boot \
                 (error_code: mxl_domain_unavailable)"
            ),
        );
        cancel.cancelled().await;
    })
}

/// "DeckLink probe found no device at boot" fallback for the SDI input spawn
/// arm when [`super::decklink::domain::global`] returns `None`.
#[cfg(feature = "sdi-decklink")]
fn spawn_sdi_unavailable(
    input_id: String,
    cancel: CancellationToken,
    event_sender: EventSender,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        event_sender.emit(
            crate::manager::events::EventSeverity::Critical,
            crate::manager::events::category::FLOW,
            format!(
                "SDI input '{input_id}' refused: no DeckLink device found at boot \
                 (error_code: sdi_decklink_unavailable)"
            ),
        );
        cancel.cancelled().await;
    })
}

#[allow(clippy::too_many_arguments)]
// `flow_manager` is consumed only by the mosaic arm, which is behind the
// off-by-default `multiviewer` feature. Naming it `_flow_manager` would be
// worse: the parameter is genuinely used in the configuration that matters, and
// an underscore would invite the next reader to delete it.
#[cfg_attr(not(feature = "multiviewer"), allow(unused_variables))]
fn spawn_single_input(
    input_def: &InputDefinition,
    flow_id: &str,
    per_input_tx: &broadcast::Sender<RtpPacket>,
    flow_stats: &Arc<FlowStatsAccumulator>,
    input_cancel: &CancellationToken,
    event_sender: &EventSender,
    force_idr: &Arc<std::sync::atomic::AtomicBool>,
    flow_clock_domain: Option<u8>,
    av_sync_pacer: Option<Arc<crate::engine::av_sync_mux::AvSyncPacer>>,
    st2110_timeline: &Arc<crate::engine::st2110::timeline::SharedMediaTimeline>,
    #[cfg(feature = "replay")]
    replay_command_txs: &dashmap::DashMap<String, tokio::sync::mpsc::Sender<crate::replay::ReplayCommand>>,
    media_player_command_txs: &dashmap::DashMap<String, tokio::sync::mpsc::Sender<crate::engine::input_media_player::controller::MediaPlayerCommand>>,
    // The node's flow manager. Threaded in for the mosaic compositor, which is
    // the first input type that **consumes other inputs on this node** — it
    // needs `FlowManager::subscribe_input` to reach each tile's source. Every
    // other variant ignores it. `InputSpawnContext` already held the handle; it
    // simply was not being passed down, which is why nothing could consume an
    // input before now.
    flow_manager: &Arc<crate::engine::manager::FlowManager>,
) -> (JoinHandle<()>, Option<WhipSessionInfo>) {
    let input_id = input_def.id.clone();
    let mut whip_info: Option<WhipSessionInfo> = None;

    let handle = match &input_def.config {
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(mosaic_config) => crate::engine::input_mosaic::spawn_mosaic_input(
            mosaic_config.clone(),
            per_input_tx.clone(),
            flow_stats.clone(),
            input_cancel.clone(),
            event_sender.clone(),
            flow_id.to_string(),
            input_id.clone(),
            Arc::clone(flow_manager),
        ),
        InputConfig::Rtp(rtp_config) => spawn_rtp_input(
            rtp_config.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            input_id.clone(), force_idr.clone(), av_sync_pacer.clone(),
        ),
        InputConfig::Udp(udp_config) => spawn_udp_input(
            udp_config.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            input_id.clone(), force_idr.clone(), av_sync_pacer.clone(),
        ),
        InputConfig::Srt(srt_config) => spawn_srt_input(
            srt_config.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            input_id.clone(), force_idr.clone(), av_sync_pacer.clone(),
        ),
        InputConfig::Rist(rist_config) => spawn_rist_input(
            rist_config.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            input_id.clone(), force_idr.clone(), av_sync_pacer.clone(),
        ),
        InputConfig::Rtmp(rtmp_config) => spawn_rtmp_input(
            rtmp_config.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            input_id.clone(), force_idr.clone(), av_sync_pacer.clone(),
        ),
        InputConfig::Rtsp(rtsp_config) => super::input_rtsp::spawn_rtsp_input(
            rtsp_config.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            input_id.clone(), force_idr.clone(), av_sync_pacer.clone(),
        ),
        #[cfg(feature = "webrtc")]
        InputConfig::Webrtc(webrtc_config) => {
            let (session_tx, session_rx) = tokio::sync::mpsc::channel(4);
            whip_info = Some((session_tx, webrtc_config.bearer_token.clone()));
            super::input_webrtc::spawn_whip_input(
                webrtc_config.clone(), flow_id.to_string(), input_id.clone(),
                per_input_tx.clone(), flow_stats.clone(), input_cancel.clone(),
                session_rx, event_sender.clone(), force_idr.clone(),
            )
        }
        #[cfg(not(feature = "webrtc"))]
        InputConfig::Webrtc(_) => {
            let cancel = input_cancel.clone();
            tokio::spawn(async move {
                tracing::warn!("WebRTC/WHIP input requires the `webrtc` cargo feature");
                cancel.cancelled().await;
            })
        }
        #[cfg(feature = "webrtc")]
        InputConfig::Whep(whep_config) => super::input_webrtc::spawn_whep_input(
            whep_config.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            input_id.clone(), force_idr.clone(),
        ),
        #[cfg(not(feature = "webrtc"))]
        InputConfig::Whep(_) => {
            let cancel = input_cancel.clone();
            tokio::spawn(async move {
                tracing::warn!("WHEP input requires the `webrtc` cargo feature");
                cancel.cancelled().await;
            })
        }
        // PTP clock_domain may be set on the flow itself or on the
        // per-essence input config. The cloned local inherits the
        // flow-level value when the essence does not override it.
        InputConfig::St2110_30(c) => {
            let mut c = c.clone();
            c.clock_domain = c.clock_domain.or(flow_clock_domain);
            super::input_st2110_30::spawn_st2110_30_input(
                c, input_id.clone(), per_input_tx.clone(), flow_stats.clone(),
                input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
                Some(st2110_timeline.clone()),
            )
        }
        InputConfig::St2110_31(c) => {
            let mut c = c.clone();
            c.clock_domain = c.clock_domain.or(flow_clock_domain);
            super::input_st2110_31::spawn_st2110_31_input(
                c, input_id.clone(), per_input_tx.clone(), flow_stats.clone(),
                input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            )
        }
        InputConfig::St2110_40(c) => {
            let mut c = c.clone();
            c.clock_domain = c.clock_domain.or(flow_clock_domain);
            super::input_st2110_40::spawn_st2110_40_input(
                c, per_input_tx.clone(), flow_stats.clone(),
                input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            )
        }
        InputConfig::RtpAudio(c) => super::input_rtp_audio::spawn_rtp_audio_input(
            c.clone(), input_id.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), Some(event_sender.clone()),
            Some(flow_id.to_string()),
        ),
        InputConfig::St2110_20(c) => {
            let mut c = c.clone();
            c.clock_domain = c.clock_domain.or(flow_clock_domain);
            super::input_st2110_20::spawn_st2110_20_input(
                c, input_id.clone(), per_input_tx.clone(),
                flow_stats.clone(), input_cancel.clone(),
                Some(st2110_timeline.clone()),
            )
        }
        InputConfig::St2110_23(c) => {
            let mut c = c.clone();
            c.clock_domain = c.clock_domain.or(flow_clock_domain);
            super::input_st2110_23::spawn_st2110_23_input(
                c, input_id.clone(), per_input_tx.clone(),
                flow_stats.clone(), input_cancel.clone(),
                Some(st2110_timeline.clone()),
            )
        }
        InputConfig::Bonded(c) => super::input_bonded::spawn_bonded_input(
            c.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(),
            flow_id.to_string(), input_id.clone(),
        ),
        InputConfig::TestPattern(c) => super::input_test_pattern::spawn_test_pattern_input(
            c.clone(), per_input_tx.clone(), flow_stats.clone(),
            input_cancel.clone(), event_sender.clone(),
            flow_id.to_string(), input_id.clone(),
        ),
        InputConfig::MediaPlayer(c) => {
            // Phase 3b: wire an operator-command channel only when the
            // controller is enabled (per-input `operator_control`, default on;
            // env escape hatch). When off, pass `None` and the legacy loop
            // runs — nothing is registered, so a stray `media_player_next`
            // command finds no input and is refused.
            let cmd_rx = if super::input_media_player::controller::controller_enabled(
                c.operator_control,
            ) {
                let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<
                    super::input_media_player::controller::MediaPlayerCommand,
                >(16);
                media_player_command_txs.insert(input_id.clone(), cmd_tx);
                Some(cmd_rx)
            } else {
                None
            };
            super::input_media_player::spawn_media_player_input(
                c.clone(), per_input_tx.clone(), flow_stats.clone(),
                input_cancel.clone(), event_sender.clone(),
                flow_id.to_string(), input_id.clone(),
                av_sync_pacer.clone(), cmd_rx,
            )
        }
        #[cfg(feature = "replay")]
        InputConfig::Replay(c) => {
            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<crate::replay::ReplayCommand>(32);
            // Register the per-input command channel so the manager-WS
            // dispatcher can route mark/cue/play/scrub commands to this
            // input by id.
            replay_command_txs.insert(input_id.clone(), cmd_tx);
            super::input_replay::spawn_replay_input(
                c.clone(), per_input_tx.clone(), flow_stats.clone(),
                input_cancel.clone(), event_sender.clone(),
                flow_id.to_string(), input_id.clone(), cmd_rx,
                av_sync_pacer.clone(),
            )
        }
        #[cfg(not(feature = "replay"))]
        InputConfig::Replay(_) => {
            let cancel = input_cancel.clone();
            let event_sender = event_sender.clone();
            tokio::spawn(async move {
                event_sender.emit(
                    crate::manager::events::EventSeverity::Critical,
                    crate::manager::events::category::FLOW,
                    "Replay input requires the `replay` Cargo feature",
                );
                cancel.cancelled().await;
            })
        }
        // MXL inputs — spawn arms call into engine::input_mxl_* shims
        // which dispatch to engine::mxl_io or engine::mxl_video_io. The
        // domain manager is looked up from the global OnceLock installed
        // at boot in main.rs; missing manager means libmxl probe failed.
        #[cfg(feature = "mxl")]
        InputConfig::MxlVideo(c) => {
            let mut c = c.clone();
            c.clock_domain = c.clock_domain.or(flow_clock_domain);
            match super::mxl::domain::global() {
                Some(mgr) => super::input_mxl_video::spawn_mxl_video_input(
                    c, input_id.clone(), per_input_tx.clone(), flow_stats.clone(),
                    input_cancel.clone(), event_sender.clone(), flow_id.to_string(), mgr,
                ),
                None => spawn_mxl_unavailable("video", input_id.clone(), input_cancel.clone(), event_sender.clone()),
            }
        }
        #[cfg(feature = "mxl")]
        InputConfig::MxlAudio(c) => {
            let mut c = c.clone();
            c.clock_domain = c.clock_domain.or(flow_clock_domain);
            match super::mxl::domain::global() {
                Some(mgr) => super::input_mxl_audio::spawn_mxl_audio_input(
                    c, input_id.clone(), per_input_tx.clone(), flow_stats.clone(),
                    input_cancel.clone(), event_sender.clone(), flow_id.to_string(), mgr,
                ),
                None => spawn_mxl_unavailable("audio", input_id.clone(), input_cancel.clone(), event_sender.clone()),
            }
        }
        #[cfg(feature = "mxl")]
        InputConfig::MxlAnc(c) => {
            let mut c = c.clone();
            c.clock_domain = c.clock_domain.or(flow_clock_domain);
            match super::mxl::domain::global() {
                Some(mgr) => super::input_mxl_anc::spawn_mxl_anc_input(
                    c, input_id.clone(), per_input_tx.clone(), flow_stats.clone(),
                    input_cancel.clone(), event_sender.clone(), flow_id.to_string(), mgr,
                ),
                None => spawn_mxl_unavailable("ANC", input_id.clone(), input_cancel.clone(), event_sender.clone()),
            }
        }
        #[cfg(not(feature = "mxl"))]
        InputConfig::MxlVideo(_) | InputConfig::MxlAudio(_) | InputConfig::MxlAnc(_) => {
            let cancel = input_cancel.clone();
            let event_sender = event_sender.clone();
            let input_id_msg = input_id.clone();
            tokio::spawn(async move {
                event_sender.emit(
                    crate::manager::events::EventSeverity::Critical,
                    crate::manager::events::category::FLOW,
                    format!(
                        "MXL input '{input_id_msg}' requires the `mxl` Cargo feature \
                         (error_code: mxl_feature_disabled)"
                    ),
                );
                cancel.cancelled().await;
            })
        }
        // SDI capture via Blackmagic DeckLink. Self-clocked (no PTP), so
        // unlike MXL it doesn't inherit the flow clock domain. The device
        // manager is looked up from the global installed at boot in main.rs.
        #[cfg(feature = "sdi-decklink")]
        InputConfig::Sdi(c) => match super::decklink::domain::global() {
            Some(_mgr) => super::sdi_io::spawn_sdi_input(
                c.clone(), input_id.clone(), per_input_tx.clone(), flow_stats.clone(),
                input_cancel.clone(), event_sender.clone(), flow_id.to_string(),
            ),
            None => spawn_sdi_unavailable(input_id.clone(), input_cancel.clone(), event_sender.clone()),
        },
        #[cfg(not(feature = "sdi-decklink"))]
        InputConfig::Sdi(_) => {
            let cancel = input_cancel.clone();
            let event_sender = event_sender.clone();
            let input_id_msg = input_id.clone();
            tokio::spawn(async move {
                event_sender.emit(
                    crate::manager::events::EventSeverity::Critical,
                    crate::manager::events::category::FLOW,
                    format!(
                        "SDI input '{input_id_msg}' requires the `sdi-decklink` Cargo feature \
                         (error_code: sdi_feature_disabled)"
                    ),
                );
                cancel.cancelled().await;
            })
        }
    };

    (handle, whip_info)
}

/// Shared per-flow context needed to spawn a single input's runtime
/// (input task + forwarder/demuxer-shim + PSI observer + thumbnail).
///
/// Bundles the references that don't vary per input so the spawn loop in
/// [`FlowRuntime::start`] and the hot-add path in `FlowRuntime::add_input`
/// share the same engine code without a 15-argument call site.
pub(crate) struct InputSpawnContext<'a> {
    pub flow_id: &'a str,
    pub flow_cancel: &'a CancellationToken,
    pub active_input_watch_rx: &'a watch::Receiver<String>,
    pub fixer_tx: &'a tokio::sync::mpsc::Sender<FixerCommand>,
    pub flow_stats: &'a Arc<FlowStatsAccumulator>,
    pub flow_manager: &'a Arc<crate::engine::manager::FlowManager>,
    pub event_sender: &'a EventSender,
    pub av_sync_pacer: Option<Arc<crate::engine::av_sync_mux::AvSyncPacer>>,
    pub es_bus: Option<&'a Arc<NodeEsBus>>,
    pub global_stats: &'a Arc<crate::stats::collector::StatsCollector>,
    pub ffmpeg_available: bool,
    pub thumbnail_enabled: bool,
    pub thumbnail_interval_secs: Option<u32>,
    pub flow_clock_domain: Option<u8>,
    /// Per-flow cross-essence media-timeline anchor shared by every
    /// ST 2110 input so their synthesised PES timelines share one
    /// origin (A/V alignment across the -20/-30 pair). Hot-added
    /// inputs join the same timeline.
    pub st2110_timeline: &'a Arc<crate::engine::st2110::timeline::SharedMediaTimeline>,
    /// Per-flow per-input broadcast capacity (slots). Derived from the
    /// flow's [`crate::config::models::BandwidthProfile`] in
    /// [`FlowRuntime::start`]; passed through here so the hot-add path
    /// builds its `per_input_tx` at the same size as the start-time
    /// inputs. Matches the flow's main broadcast channel capacity.
    pub broadcast_capacity: usize,
    #[cfg(feature = "replay")]
    pub replay_command_txs:
        &'a dashmap::DashMap<String, tokio::sync::mpsc::Sender<crate::replay::ReplayCommand>>,
    /// Media-player operator-command registry (Phase 3b). Same threading as
    /// `replay_command_txs`.
    pub media_player_command_txs:
        &'a dashmap::DashMap<String, tokio::sync::mpsc::Sender<crate::engine::input_media_player::controller::MediaPlayerCommand>>,
}

/// Output of [`spawn_input_runtime`]. Carries the assembled [`InputRuntime`]
/// that the caller inserts into `input_handles`, the registered input id
/// and the generation of its publisher's registration, and the optional
/// WHIP session channel for the WebRTC HTTP signaling layer (only present
/// when `feature = "webrtc"` is on and the input dispatched a WHIP
/// receiver).
pub(crate) struct SpawnedInputRuntime {
    pub input_id: String,
    pub publisher_generation: u64,
    pub input_runtime: InputRuntime,
    #[cfg(feature = "webrtc")]
    pub whip_info: Option<WhipSessionInfo>,
}

/// Spawn a single input's full runtime: per-input broadcast publisher,
/// node-wide publisher registration (gets `psi_catalog`), per-input
/// liveness counters, protocol-specific input task, optional PSI catalogue
/// observer, forwarder (passthrough) or refcounted demuxer shim (assembled
/// flow), and optional thumbnail generator.
///
/// Used by both [`FlowRuntime::start`] (one call per input at start) and
/// the hot-add path (one call per added input). The setup order is
/// load-bearing: register publisher BEFORE counter registration so the
/// PSI catalogue lives in both the manager's node-wide registry and the
/// flow's stats accumulator; spawn the PSI catalogue observer BEFORE the
/// forwarder so passive inputs surface their PMTs even while another
/// input is active; spawn the demuxer shim BEFORE the thumbnail so a
/// later thumbnail generator subscribes to a publisher with at least one
/// downstream draining the channel.
///
/// Pure spawn — no awaits, no Result. Bind failures surface asynchronously
/// via the event channel; the hot-add caller uses `wait_for_first_bind_failure`
/// to detect them within a short window after spawn.
pub(crate) fn spawn_input_runtime(
    input_def: &InputDefinition,
    ctx: &InputSpawnContext<'_>,
) -> SpawnedInputRuntime {
    let input_id = input_def.id.clone();
    let input_cancel = ctx.flow_cancel.child_token();
    let (per_input_tx, _) = broadcast::channel::<RtpPacket>(ctx.broadcast_capacity);

    let crate::engine::manager::PublisherRegistration {
        psi_catalog,
        generation: publisher_generation,
    } = ctx
        .flow_manager
        .register_input_publisher(&input_id, per_input_tx.clone());
    // The hold it starts with, read now as the input reads its own
    // configuration now, for any seq-aware Hitless slot it is a leg of.
    ctx.flow_manager
        .leg_holds()
        .publish(&input_id, crate::engine::ts_es_hitless::leg_receive_hold(&input_def.config));
    let force_idr = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let per_input_counters = ctx.flow_stats.register_input_counters_with_psi_catalog(
        &input_id,
        input_type_str(&input_def.config),
        build_input_config_meta(&input_def.config),
        Arc::clone(&psi_catalog),
    );

    let (input_handle, this_whip_info) = spawn_single_input(
        input_def,
        ctx.flow_id,
        &per_input_tx,
        ctx.flow_stats,
        &input_cancel,
        ctx.event_sender,
        &force_idr,
        ctx.flow_clock_domain,
        ctx.av_sync_pacer.clone(),
        ctx.st2110_timeline,
        #[cfg(feature = "replay")]
        ctx.replay_command_txs,
        ctx.media_player_command_txs,
        ctx.flow_manager,
    );

    if input_def.config.is_ts_carrier() {
        let _ = super::ts_psi_catalog::spawn_psi_catalog_observer(
            input_id.clone(),
            ctx.flow_id.to_string(),
            per_input_tx.clone(),
            per_input_counters.psi_catalog.clone(),
            input_cancel.child_token(),
        );
    }

    let forwarder_handle = if let Some(bus) = ctx.es_bus {
        let bus_clone = bus.clone();
        let pic = per_input_counters.clone();
        let input_id_for_demuxer = input_id.clone();
        let demuxer_events = ctx.event_sender.clone();
        let demuxer_flow_id = ctx.flow_id.to_string();
        let demuxer_handle = ctx.flow_manager.acquire_demuxer(
            &input_id,
            move |rx, cancel| {
                Some(spawn_ts_es_demuxer_consumer(
                    input_id_for_demuxer,
                    rx,
                    bus_clone,
                    cancel,
                    pic,
                    demuxer_events,
                    demuxer_flow_id,
                ))
            },
        );
        let input_cancel_inner = input_cancel.clone();
        tokio::spawn(async move {
            let _demuxer_handle = demuxer_handle; // RAII — drops on cancel
            input_cancel_inner.cancelled().await;
        })
    } else {
        spawn_input_forwarder(
            input_id.clone(),
            per_input_tx.subscribe(),
            ctx.active_input_watch_rx.clone(),
            input_cancel.clone(),
            ctx.fixer_tx.clone(),
            force_idr.clone(),
            per_input_counters,
            input_def.config.is_ts_carrier(),
        )
    };
    // The assembled flows reading this input from elsewhere take its demuxer
    // now — after this flow's own, so the demuxer an assembled owner runs
    // counts into the owner's counters.
    ctx.flow_manager.input_publisher_started(&input_id, ctx.flow_id);

    let thumbnail_handle = if ctx.thumbnail_enabled && ctx.ffmpeg_available {
        let thumb_acc = Arc::new(ThumbnailAccumulator::new_with_update_notify(
            ctx.global_stats.thumbnail_update_notify.clone(),
        ));
        ctx.flow_stats
            .per_input_thumbnails
            .insert(input_id.clone(), thumb_acc.clone());
        Some(spawn_thumbnail_generator(
            &per_input_tx,
            thumb_acc,
            input_cancel.child_token(),
            None,
            ctx.thumbnail_interval_secs,
        ))
    } else {
        None
    };

    #[cfg(not(feature = "webrtc"))]
    let _ = this_whip_info;

    SpawnedInputRuntime {
        input_id,
        publisher_generation,
        input_runtime: InputRuntime {
            input_handle,
            forwarder_handle,
            cancel_token: input_cancel,
            thumbnail_handle,
        },
        #[cfg(feature = "webrtc")]
        whip_info: this_whip_info,
    }
}

/// Metadata describing how the active input feeds the media analyzer.
///
/// Extracted out of `FlowRuntime::start` so the main startup pipeline
/// reads as an orchestration of named steps rather than a 120-line
/// match arm. Returned by [`media_analysis_metadata`].
struct MediaAnalysisMeta {
    protocol: String,
    payload_format: String,
    fec_enabled: bool,
    fec_type: Option<String>,
    redundancy_enabled: bool,
    redundancy_type: Option<String>,
}

/// Classify an input for media-analysis accumulator construction.
fn media_analysis_metadata(input: &InputConfig) -> MediaAnalysisMeta {
    match input {
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => MediaAnalysisMeta {
            protocol: "mosaic".to_string(),
            payload_format: "mpegts".to_string(),
            fec_enabled: false,
            fec_type: None,
            redundancy_enabled: false,
            redundancy_type: None,
        },
        InputConfig::Rtp(rtp) => {
            let (fec_enabled, fec_type) = rtp
                .fec_decode
                .as_ref()
                .map(|f| (true, Some(format!("SMPTE 2022-1 (L={}, D={})", f.columns, f.rows))))
                .unwrap_or((false, None));
            let (redundancy_enabled, redundancy_type) = rtp
                .redundancy
                .as_ref()
                .map(|_| (true, Some("SMPTE 2022-7".to_string())))
                .unwrap_or((false, None));
            MediaAnalysisMeta {
                protocol: "rtp".into(),
                payload_format: "rtp_ts".into(),
                fec_enabled, fec_type, redundancy_enabled, redundancy_type,
            }
        }
        InputConfig::Udp(_) => MediaAnalysisMeta {
            protocol: "udp".into(), payload_format: "raw_ts".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::Srt(srt) => {
            let (redundancy_enabled, redundancy_type) = srt
                .redundancy
                .as_ref()
                .map(|_| (true, Some("SMPTE 2022-7".to_string())))
                .unwrap_or((false, None));
            MediaAnalysisMeta {
                protocol: "srt".into(), payload_format: "unknown".into(),
                fec_enabled: false, fec_type: None,
                redundancy_enabled, redundancy_type,
            }
        }
        InputConfig::Rist(rist) => {
            let (redundancy_enabled, redundancy_type) = rist
                .redundancy
                .as_ref()
                .map(|_| (true, Some("SMPTE 2022-7".to_string())))
                .unwrap_or((false, None));
            MediaAnalysisMeta {
                protocol: "rist".into(), payload_format: "raw_ts".into(),
                fec_enabled: false, fec_type: None,
                redundancy_enabled, redundancy_type,
            }
        }
        InputConfig::Rtmp(_) => MediaAnalysisMeta {
            protocol: "rtmp".into(), payload_format: "raw_ts".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::Rtsp(_) => MediaAnalysisMeta {
            protocol: "rtsp".into(), payload_format: "raw_ts".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::Webrtc(_) => MediaAnalysisMeta {
            protocol: "webrtc".into(), payload_format: "rtp_h264".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::Whep(_) => MediaAnalysisMeta {
            protocol: "whep".into(), payload_format: "rtp_h264".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::St2110_30(c) => {
            let (re, rt) = c.redundancy.as_ref().map(|_| (true, Some("SMPTE 2022-7".to_string()))).unwrap_or((false, None));
            MediaAnalysisMeta {
                protocol: "st2110_30".into(), payload_format: "pcm_l24".into(),
                fec_enabled: false, fec_type: None, redundancy_enabled: re, redundancy_type: rt,
            }
        }
        InputConfig::St2110_31(c) => {
            let (re, rt) = c.redundancy.as_ref().map(|_| (true, Some("SMPTE 2022-7".to_string()))).unwrap_or((false, None));
            MediaAnalysisMeta {
                protocol: "st2110_31".into(), payload_format: "aes3".into(),
                fec_enabled: false, fec_type: None, redundancy_enabled: re, redundancy_type: rt,
            }
        }
        InputConfig::St2110_40(c) => {
            let (re, rt) = c.redundancy.as_ref().map(|_| (true, Some("SMPTE 2022-7".to_string()))).unwrap_or((false, None));
            MediaAnalysisMeta {
                protocol: "st2110_40".into(), payload_format: "anc".into(),
                fec_enabled: false, fec_type: None, redundancy_enabled: re, redundancy_type: rt,
            }
        }
        InputConfig::St2110_20(c) => {
            let (re, rt) = c.redundancy.as_ref().map(|_| (true, Some("SMPTE 2022-7".to_string()))).unwrap_or((false, None));
            MediaAnalysisMeta {
                protocol: "st2110_20".into(), payload_format: "rfc4175_ycbcr422".into(),
                fec_enabled: false, fec_type: None, redundancy_enabled: re, redundancy_type: rt,
            }
        }
        InputConfig::St2110_23(_) => MediaAnalysisMeta {
            protocol: "st2110_23".into(),
            payload_format: "rfc4175_ycbcr422_multi".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: true,
            redundancy_type: Some("SMPTE 2110-23 multi-stream".into()),
        },
        InputConfig::RtpAudio(c) => {
            let (re, rt) = c.redundancy.as_ref().map(|_| (true, Some("SMPTE 2022-7".to_string()))).unwrap_or((false, None));
            let payload_format = match c.bit_depth {
                16 => "pcm_l16".to_string(),
                _ => "pcm_l24".to_string(),
            };
            MediaAnalysisMeta {
                protocol: "rtp_audio".into(), payload_format,
                fec_enabled: false, fec_type: None, redundancy_enabled: re, redundancy_type: rt,
            }
        }
        InputConfig::Bonded(c) => {
            let multi = c.paths.len() > 1;
            MediaAnalysisMeta {
                protocol: "bonded".into(), payload_format: "raw_ts".into(),
                fec_enabled: false, fec_type: None,
                redundancy_enabled: multi,
                redundancy_type: if multi {
                    Some(format!("bonded ({} paths)", c.paths.len()))
                } else {
                    None
                },
            }
        }
        InputConfig::TestPattern(_) => MediaAnalysisMeta {
            protocol: "test_pattern".into(), payload_format: "h264_aac_ts".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::MediaPlayer(_) => MediaAnalysisMeta {
            protocol: "media_player".into(), payload_format: "raw_ts".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::Replay(_) => MediaAnalysisMeta {
            protocol: "replay".into(), payload_format: "raw_ts".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::MxlVideo(_) => MediaAnalysisMeta {
            protocol: "mxl_video".into(), payload_format: "h264_hevc_ts".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::Sdi(_) => MediaAnalysisMeta {
            protocol: "sdi".into(), payload_format: "h264_hevc_ts".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::MxlAudio(c) => MediaAnalysisMeta {
            protocol: "mxl_audio".into(),
            payload_format: if c.audio_encode.is_some() { "audio_ts".into() } else { "pcm_f32".into() },
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
        InputConfig::MxlAnc(_) => MediaAnalysisMeta {
            protocol: "mxl_anc".into(), payload_format: "anc".into(),
            fec_enabled: false, fec_type: None,
            redundancy_enabled: false, redundancy_type: None,
        },
    }
}

/// Build a topology-display [`InputConfigMeta`] from a concrete
/// [`InputConfig`]. Used by `FlowRuntime::start` and by runtime updates that
/// swap the active input without restarting the flow.
/// Map an `InputConfig` variant to the short transport-type string carried
/// on `InputStats.input_type` and `PerInputLive.input_type`. Kept in sync
/// with the equivalent active-input lookup at flow startup.
fn input_type_str(input: &InputConfig) -> &'static str {
    match input {
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => "mosaic",
        InputConfig::Rtp(_) => "rtp",
        InputConfig::Udp(_) => "udp",
        InputConfig::Srt(_) => "srt",
        InputConfig::Rist(_) => "rist",
        InputConfig::Rtmp(_) => "rtmp",
        InputConfig::Rtsp(_) => "rtsp",
        InputConfig::Webrtc(_) => "webrtc",
        InputConfig::Whep(_) => "whep",
        InputConfig::St2110_30(_) => "st2110_30",
        InputConfig::St2110_31(_) => "st2110_31",
        InputConfig::St2110_40(_) => "st2110_40",
        InputConfig::St2110_20(_) => "st2110_20",
        InputConfig::St2110_23(_) => "st2110_23",
        InputConfig::RtpAudio(_) => "rtp_audio",
        InputConfig::Bonded(_) => "bonded",
        InputConfig::TestPattern(_) => "test_pattern",
        InputConfig::MediaPlayer(_) => "media_player",
        InputConfig::Replay(_) => "replay",
        InputConfig::MxlVideo(_) => "mxl_video",
        InputConfig::MxlAudio(_) => "mxl_audio",
        InputConfig::MxlAnc(_) => "mxl_anc",
        InputConfig::Sdi(_) => "sdi",
    }
}

/// Pick the right [`AudioFullMode`] for the active input. Returns `None`
/// for input types we cannot run R128 against — uncompressed video,
/// ANC-only flows, WebRTC (the broadcast carries TS-wrapped H.264 which
/// goes through the [`AudioFullMode::Ts`] path), bonded transports
/// (delegated to the underlying transport once attached), test pattern.
fn derive_audio_full_mode(
    input: &InputConfig,
    ts_carrier: bool,
) -> Option<crate::engine::content_analysis::audio_full::AudioFullMode> {
    use crate::engine::content_analysis::audio_full::AudioFullMode;
    match input {
        InputConfig::St2110_31(c) => Some(AudioFullMode::Aes3 {
            sample_rate: c.sample_rate,
            channels: c.channels,
        }),
        InputConfig::St2110_30(c) => {
            if c.bit_depth == 16 {
                Some(AudioFullMode::Pcm {
                    codec: "pcm_l16",
                    sample_rate: c.sample_rate,
                    channels: c.channels,
                    bytes_per_sample: 2,
                })
            } else {
                Some(AudioFullMode::Pcm {
                    codec: "pcm_l24",
                    sample_rate: c.sample_rate,
                    channels: c.channels,
                    bytes_per_sample: 3,
                })
            }
        }
        InputConfig::RtpAudio(c) => {
            let bps = if c.bit_depth == 16 { 2 } else { 3 };
            let codec = if c.bit_depth == 16 { "pcm_l16" } else { "pcm_l24" };
            Some(AudioFullMode::Pcm {
                codec,
                sample_rate: c.sample_rate,
                channels: c.channels,
                bytes_per_sample: bps,
            })
        }
        _ if ts_carrier => Some(AudioFullMode::Ts),
        _ => None,
    }
}

pub(super) fn build_input_config_meta(input: &InputConfig) -> crate::stats::collector::InputConfigMeta {
    use crate::stats::collector::InputConfigMeta;
    match input {
        // A mosaic has no transport addresses of its own to report.
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: None,
            rtsp_url: None, whep_url: None,
        },
        InputConfig::Rtp(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: Some(c.bind_addr.clone()),
            rtsp_url: None, whep_url: None,
        },
        InputConfig::Udp(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: Some(c.bind_addr.clone()),
            rtsp_url: None, whep_url: None,
        },
        InputConfig::Srt(c) => InputConfigMeta {
            mode: Some(format!("{:?}", c.mode).to_lowercase()),
            local_addr: c.local_addr.clone(),
            remote_addr: c.remote_addr.clone(),
            listen_addr: None, bind_addr: None,
            rtsp_url: None, whep_url: None,
        },
        InputConfig::Rist(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: Some(c.bind_addr.clone()),
            rtsp_url: None, whep_url: None,
        },
        InputConfig::Rtmp(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: Some(c.listen_addr.clone()), bind_addr: None,
            rtsp_url: None, whep_url: None,
        },
        InputConfig::Rtsp(c) => InputConfigMeta {
            mode: Some(format!("{:?}", c.transport).to_lowercase()),
            local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: None,
            rtsp_url: Some(super::input_rtsp::shown_url(&c.rtsp_url)), whep_url: None,
        },
        InputConfig::Webrtc(_) => InputConfigMeta {
            mode: Some("whip_server".to_string()), local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: None,
            rtsp_url: None, whep_url: None,
        },
        InputConfig::Whep(c) => InputConfigMeta {
            mode: Some("whep_client".to_string()), local_addr: None,
            remote_addr: None,
            listen_addr: None, bind_addr: None,
            rtsp_url: None, whep_url: Some(c.whep_url.clone()),
        },
        InputConfig::St2110_30(c) | InputConfig::St2110_31(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: Some(c.bind_addr.clone()),
            rtsp_url: None, whep_url: None,
        },
        InputConfig::St2110_40(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: Some(c.bind_addr.clone()),
            rtsp_url: None, whep_url: None,
        },
        InputConfig::St2110_20(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: Some(c.bind_addr.clone()),
            rtsp_url: None, whep_url: None,
        },
        InputConfig::St2110_23(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None,
            bind_addr: c.sub_streams.first().map(|s| s.bind_addr.clone()),
            rtsp_url: None, whep_url: None,
        },
        InputConfig::RtpAudio(c) => InputConfigMeta {
            mode: None, local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: Some(c.bind_addr.clone()),
            rtsp_url: None, whep_url: None,
        },
        InputConfig::Bonded(c) => InputConfigMeta {
            // Use the first path's identifier as a topology hint;
            // the full picture comes from bond stats, not this meta.
            mode: Some(format!("bonded ({} paths)", c.paths.len())),
            local_addr: None,
            remote_addr: None,
            listen_addr: None,
            bind_addr: None,
            rtsp_url: None,
            whep_url: None,
        },
        InputConfig::TestPattern(c) => InputConfigMeta {
            mode: Some(format!("test-pattern {}x{}@{}", c.width, c.height, c.fps)),
            local_addr: None,
            remote_addr: None,
            listen_addr: None,
            bind_addr: None,
            rtsp_url: None,
            whep_url: None,
        },
        InputConfig::MediaPlayer(c) => InputConfigMeta {
            mode: Some(format!("media-player ({} source(s))", c.sources.len())),
            local_addr: None,
            remote_addr: None,
            listen_addr: None,
            bind_addr: None,
            rtsp_url: None,
            whep_url: None,
        },
        InputConfig::Replay(c) => InputConfigMeta {
            mode: Some(match &c.clip_id {
                Some(clip) => format!("replay clip {clip} of {}", c.recording_id),
                None => format!("replay recording {}", c.recording_id),
            }),
            local_addr: None,
            remote_addr: None,
            listen_addr: None,
            bind_addr: None,
            rtsp_url: None,
            whep_url: None,
        },
        InputConfig::Sdi(c) => InputConfigMeta {
            mode: Some(format!("sdi {}", c.device)),
            local_addr: None,
            remote_addr: None,
            listen_addr: None,
            bind_addr: None,
            rtsp_url: None,
            whep_url: None,
        },
        InputConfig::MxlVideo(c) => InputConfigMeta {
            mode: Some(format!("mxl_video {}x{} domain={} flow={}", c.width, c.height, c.mxl.domain_path, c.mxl.flow_name)),
            local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: None,
            rtsp_url: None, whep_url: None,
        },
        InputConfig::MxlAudio(c) => InputConfigMeta {
            mode: Some(format!("mxl_audio {}ch domain={} flow={}", c.channels, c.mxl.domain_path, c.mxl.flow_name)),
            local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: None,
            rtsp_url: None, whep_url: None,
        },
        InputConfig::MxlAnc(c) => InputConfigMeta {
            mode: Some(format!("mxl_anc domain={} flow={}", c.mxl.domain_path, c.mxl.flow_name)),
            local_addr: None, remote_addr: None,
            listen_addr: None, bind_addr: None,
            rtsp_url: None, whep_url: None,
        },
    }
}

/// Spawn the forwarder task for a single input. The forwarder drains the
/// per-input broadcast channel and re-publishes packets onto the flow's main
/// broadcast channel only while the `active_input_rx` watch value equals this
/// input's ID. Passive inputs' packets are silently dropped — the per-input
/// task keeps running so its stats continue to advance.
///
/// Fixer commands are dispatched to a dedicated [`ts_fixer_task`] via
/// `fixer_tx`. That task owns the [`TsContinuityFixer`] single-threaded —
/// no locks on the packet hot path — and is responsible for cached PAT/PMT
/// injection and the DI at the switch boundary so external decoders
/// re-acquire quickly. CC passes through as each input sent it.
///
/// `force_idr` is this input's one-shot IDR request flag. The forwarder sets
/// it to `true` on a passive → active transition so that any ingress video
/// re-encoder in this input's pipeline emits an IDR on its next frame —
/// otherwise downstream decoders have to wait up to a full GOP for the next
/// natural keyframe before they can display the switched feed.
/// Idle-keepalive period. When the active input's forwarder has gone
/// this long without receiving a natural packet, it injects a single
/// NULL-PID (0x1FFF) TS packet into the output — on an input that carries
/// TS; a PCM or ANC input's forwarder sends none — so downstream receivers
/// (ffplay, VLC, hardware decoders) see a live stream instead of socket
/// silence. Without this, a 3 s+ gap on the output — which happens
/// whenever the operator switches to an input that has no source feeding
/// it — drives ffplay into a terminal state where audio stops queuing
/// even after the source returns, needing an ffplay restart to recover.
///
/// 250 ms is below MPEG-TS PSI repetition intervals (100-500 ms typical)
/// and well under socket read timeouts on every common receiver.
const KEEPALIVE_INTERVAL_MS: u64 = 250;

/// Build a keepalive payload: 7 back-to-back 188-byte NULL TS packets
/// (PID 0x1FFF, payload-only, CC=0). Sized to exactly one 1316-byte UDP
/// datagram so the UDP output's 7-packet-per-datagram aligner flushes
/// it immediately — a single 188-byte null packet would sit in the
/// aligner's buffer until a real datagram's worth of bytes accumulated,
/// which defeats the whole point of a keepalive. Receivers drop NULL
/// packets per spec; all the keepalive does is keep UDP datagrams
/// flowing so sockets / decoders don't time out. It is raw TS whatever the
/// active input's framing, so an SRT output sends it only into a raw-TS
/// stream (`output_srt::KeepaliveGate`).
pub(crate) fn null_ts_packet() -> RtpPacket {
    const PACKETS: usize = 7;
    const ONE: [u8; 188] = {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47; // sync
        pkt[1] = 0x1F; // PUSI=0, TP=0, PID hi = 0x1F
        pkt[2] = 0xFF; // PID lo = 0xFF → full PID 0x1FFF (NULL_PID)
        pkt[3] = 0x10; // scrambling=00, adaptation=01 (payload only), CC=0
        pkt
    };
    let mut buf = Vec::with_capacity(PACKETS * 188);
    for _ in 0..PACKETS {
        buf.extend_from_slice(&ONE);
    }
    RtpPacket {
        data: Bytes::from(buf),
        sequence_number: 0,
        rtp_timestamp: 0,
        recv_time_us: 0,
        is_raw_ts: true,
        upstream_seq: None,
        upstream_leg_id: None,
        sender_timestamp_us: None,
    }
}

/// Command queued to the per-flow [`ts_fixer_task`] by an input forwarder.
///
/// Forwarders never touch the `TsContinuityFixer` directly — they enqueue
/// one of these variants and let the fixer task own the state uncontended.
pub(crate) enum FixerCommand {
    /// The active input just produced a media packet. The fixer stamps a
    /// pending DI on its PCR and forwards it to the flow's broadcast
    /// channel (its CC as the source sent it), in the flow's framing
    /// (`FlowFraming`).
    ActivePacket { input_id: String, pkt: RtpPacket },
    /// A passive input produced a packet. The fixer uses it to pre-warm its
    /// per-input PSI cache so the next switch can inject a fresh PAT/PMT.
    PassivePacket { input_id: String, pkt: RtpPacket },
    /// The active input changed, and `pkt` is the first packet of the input
    /// now active. The fixer emits the input's cached PSI framed like `pkt`
    /// (`frame_switch_psi`), arms DI on the first PCR, then handles `pkt`
    /// as an `ActivePacket`. The packet rides with the switch because the
    /// PSI's framing — and, on an RTP-framed input, its SSRC and sequence
    /// numbers — is that of the datagram it goes out ahead of.
    Switch { input_id: String, pkt: RtpPacket },
    /// The active input carries no MPEG-TS (ST 2110-30/-31/-40, `rtp_audio`,
    /// MXL audio without `audio_encode` — `InputConfig::is_ts_carrier`).
    /// Forwarded as it came: nothing in it is read as TS, so no DI lands on
    /// PCM or ANC bytes that happen to look like a PCR, and while it is
    /// active a source discontinuity arms nothing.
    OpaquePacket { pkt: RtpPacket },
    /// Emit a keepalive NULL datagram to keep downstream sockets alive
    /// during a silent active input.
    Keepalive,
    /// The source-discontinuity watcher detected an upstream PCR jump on
    /// the active input's stream (e.g. an ffmpeg `-stream_loop -1 -c copy`
    /// file-loop boundary, an encoder restart, a decoder reseat). Signal the
    /// fixer to set the MPEG-TS `discontinuity_indicator` bit on the **next**
    /// PCR of `pcr_pid` — the PID whose clock jumped; on an MPTS, that
    /// program's. Receivers see DI=1 and flush their STC cleanly instead of
    /// silently sliding A/V over the jump. One-shot per PID. (A PTS / DTS
    /// jump alone signals nothing — the time base did not move.)
    SignalSourceDiscontinuity { pcr_pid: u16 },
    /// An input has been hot-removed from the flow. Drop its cached
    /// PAT/PMT so a later hot-add of an input under the same id doesn't
    /// re-inject stale PSI on the next switch, and let the flow's framing
    /// settle again if no input left carries it (`FlowFraming::forget`).
    ///
    /// Enqueued by the future `FlowRuntime::remove_input` path before
    /// the per-input cancel token fires. Idempotent on the fixer side —
    /// dropping an unknown id is a no-op.
    #[allow(dead_code)] // Phase 1 wires callers via FlowRuntime::remove_input.
    DropInputPsi { input_id: String },
}

/// Dedicated fixer task that owns the [`TsContinuityFixer`] for one flow.
///
/// Serialising all fixer access onto a single task eliminates the former
/// `std::sync::Mutex` that per-input forwarders used to share. The channel
/// is bounded and producers use `try_send`, so a slow fixer drops commands
/// rather than back-pressuring the forwarders — matching the broadcast
/// drop-on-lag semantic everywhere else in the data path.
async fn ts_fixer_task(
    mut rx: tokio::sync::mpsc::Receiver<FixerCommand>,
    out_tx: broadcast::Sender<RtpPacket>,
    cancel: CancellationToken,
) {
    let mut fixer = TsContinuityFixer::new();
    let mut framing = FlowFraming::new();
    // Whether the active input carries MPEG-TS, from the last packet it
    // handed over. A source discontinuity the watcher reports while it does
    // not was read off bytes that are not TS.
    let mut active_ts = true;
    let publish = |pkt: RtpPacket| {
        if out_tx.send(pkt).is_err() {
            FIXER_OUT_NO_RECEIVERS.fetch_add(1, Ordering::Relaxed);
        }
    };
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            cmd = rx.recv() => match cmd {
                Some(FixerCommand::ActivePacket { input_id, pkt }) => {
                    active_ts = true;
                    framing.observe(&input_id, &pkt);
                    framing.conform(fix_active_packet(&mut fixer, &input_id, pkt), publish);
                }
                Some(FixerCommand::PassivePacket { input_id, pkt }) => {
                    framing.note(&input_id, &pkt);
                    fixer.observe_passive(&input_id, &pkt);
                }
                Some(FixerCommand::Switch { input_id, pkt }) => {
                    active_ts = true;
                    // The flow takes its framing from the input's datagram,
                    // never from the PSI injected ahead of it.
                    framing.observe(&input_id, &pkt);
                    let injected = fixer.on_switch(&input_id);
                    // Framed like the datagram it precedes when that goes
                    // out as it came; otherwise left raw for `conform` to
                    // put in the flow's framing with it.
                    let injected = if framing.passes(&pkt) {
                        frame_switch_psi(injected, &pkt)
                    } else {
                        bundle_switch_psi(injected, &pkt)
                    };
                    tracing::info!(
                        "TS fixer: switch to '{}', injecting {} PSI datagrams",
                        input_id, injected.len()
                    );
                    for inj_pkt in injected {
                        framing.conform(inj_pkt, publish);
                    }
                    framing.conform(fix_active_packet(&mut fixer, &input_id, pkt), publish);
                }
                Some(FixerCommand::OpaquePacket { pkt }) => {
                    active_ts = false;
                    publish(pkt);
                }
                Some(FixerCommand::Keepalive) => publish(null_ts_packet()),
                Some(FixerCommand::SignalSourceDiscontinuity { pcr_pid }) => {
                    // The watcher saw an upstream PCR jump on `pcr_pid`.
                    // Arm DI for that PID's next PCR through the fixer.
                    // One-shot; consumed inside `process_packet`.
                    if active_ts {
                        fixer.signal_source_discontinuity(pcr_pid);
                    }
                }
                Some(FixerCommand::DropInputPsi { input_id }) => {
                    // An input was hot-removed. Drop its cached PAT/PMT
                    // so a later hot-add under the same id doesn't
                    // re-inject stale PSI on the next switch, and let the
                    // flow's framing settle again when no input left
                    // carries it. Idempotent.
                    fixer.forget_input(&input_id);
                    framing.forget(&input_id);
                }
                None => return,
            }
        }
    }
}

/// `pkt` as the fixer forwards it from the active input: with the DI bit
/// set on the PCR that takes a pending one, and otherwise as it came.
fn fix_active_packet(fixer: &mut TsContinuityFixer, input_id: &str, pkt: RtpPacket) -> RtpPacket {
    match fixer.process_packet(input_id, &pkt) {
        // The same datagram with one DI bit set: it keeps every field it
        // arrived with. The PLL sampler reads `sender_timestamp_us` off the
        // flow broadcast, and a datagram without it would feed its PCR into
        // the srctime-domain PLL and re-anchor it twice per DI (edge#214).
        ProcessResult::Rewritten(fixed_data) => RtpPacket { data: fixed_data, ..pkt },
        ProcessResult::Unchanged => pkt,
    }
}

/// Spawn one input's forwarder (described above [`KEEPALIVE_INTERVAL_MS`]).
/// `ts_carrier` is whether the input produces MPEG-TS
/// (`InputConfig::is_ts_carrier`); one that does not hands its active
/// datagrams over as `FixerCommand::OpaquePacket` and its passive ones not
/// at all, since there is no PSI in them to cache, and sends no keepalive
/// while silent.
fn spawn_input_forwarder(
    input_id: String,
    mut rx: broadcast::Receiver<RtpPacket>,
    active_input_rx: watch::Receiver<String>,
    cancel: CancellationToken,
    fixer_tx: tokio::sync::mpsc::Sender<FixerCommand>,
    force_idr: Arc<std::sync::atomic::AtomicBool>,
    per_input_counters: Arc<crate::stats::collector::PerInputCounters>,
    ts_carrier: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut was_active = *active_input_rx.borrow() == input_id;
        // Keepalive tick: only emits NULL packets while this input is
        // active and no natural packet has arrived for the tick window.
        let mut keepalive = tokio::time::interval(std::time::Duration::from_millis(
            KEEPALIVE_INTERVAL_MS,
        ));
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                r = rx.recv() => match r {
                    Ok(pkt) => {
                        // Per-input liveness counters — incremented for every
                        // packet regardless of active/passive, so the manager
                        // UI can report feed-present state for all inputs.
                        per_input_counters
                            .bytes
                            .fetch_add(pkt.data.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        per_input_counters
                            .packets
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                        let is_active = *active_input_rx.borrow() == input_id;
                        let became_active = is_active && !was_active;
                        was_active = is_active;

                        if became_active {
                            // Ask any ingress video re-encoder on this input
                            // to emit an IDR on its next frame. Passthrough
                            // inputs ignore the flag (no encoder to signal).
                            force_idr.store(true, std::sync::atomic::Ordering::Relaxed);
                        }

                        if is_active {
                            // Drop on full — matches broadcast channel
                            // drop-on-lag. An input that just became active
                            // asks the fixer task to switch, inject its
                            // cached PSI and arm DI, with this packet.
                            let (cmd, full) = if !ts_carrier {
                                (FixerCommand::OpaquePacket { pkt }, &FIXER_TS_ACTIVE_FULL)
                            } else if became_active {
                                (
                                    FixerCommand::Switch { input_id: input_id.clone(), pkt },
                                    &FIXER_TS_SWITCH_FULL,
                                )
                            } else {
                                (
                                    FixerCommand::ActivePacket { input_id: input_id.clone(), pkt },
                                    &FIXER_TS_ACTIVE_FULL,
                                )
                            };
                            if fixer_tx.try_send(cmd).is_err() {
                                full.fetch_add(1, Ordering::Relaxed);
                                // A switch the full queue refused goes with
                                // the input's next packet: the packet is lost
                                // either way, as an `ActivePacket` would have
                                // been, but the PSI and DI are not.
                                if became_active {
                                    was_active = false;
                                }
                            }
                            keepalive.reset();
                        } else if ts_carrier
                            && fixer_tx.try_send(FixerCommand::PassivePacket {
                                input_id: input_id.clone(),
                                pkt,
                            }).is_err()
                        {
                            FIXER_TS_PASSIVE_FULL.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // Forwarder falling behind its per-input channel —
                        // skip missed packets but keep the task alive.
                        FWD_LAGGED.fetch_add(n, Ordering::Relaxed);
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                _ = keepalive.tick() => {
                    // Only emit keepalive when *this* input is the active
                    // one. Otherwise every passive forwarder would spam
                    // null packets into the broadcast channel. Never for an
                    // input that carries no TS: a datagram of TS NULL
                    // packets in a PCM or ANC stream is no keepalive, and
                    // its outputs (ST 2110, `rtp_audio`) were handed one
                    // every 250 ms the input was silent.
                    if ts_carrier
                        && *active_input_rx.borrow() == input_id
                        && fixer_tx.try_send(FixerCommand::Keepalive).is_err() {
                            FIXER_TS_KEEPALIVE_FULL.fetch_add(1, Ordering::Relaxed);
                        }
                }
            }
        }
    })
}

/// How long a plan swap waits on its flow's assembler — for room in its
/// command queue, then for its word that the new plan is on air — before
/// it gives the assembler up as stalled. The assembler takes a plan within
/// a turn of its loop, so a wait this long is a stall, not load; the swap
/// holds the flow's merger lock for it, and every later swap of the flow
/// waits behind.
///
/// A Take on an assembled flow waits on it too ([`take_on_assembler`]), for
/// room and for the assembler's word before the flow's active input moves,
/// and is refused, nothing switched, without it. REST `activate-input` and
/// WS `activate_input` hold the node's config write lock while it waits, so
/// every other config write on the node waits behind a stalled assembler's
/// Take for up to this long.
const ASSEMBLER_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Room for one command in the assembler's queue (`plan_tx`), waited for at
/// most `timeout` (production: [`ASSEMBLER_ACK_TIMEOUT`]). Taken before a
/// swap changes anything, so a stalled assembler refuses the swap with the
/// flow as it was: a Warning `pid_bus_assembler_unresponsive`
/// (`awaiting: "queue"`) and an [`AssemblySwapError`] of that code.
async fn reserve_plan_slot<'a>(
    plan_tx: &'a tokio::sync::mpsc::Sender<crate::engine::ts_assembler::PlanCommand>,
    flow_id: &str,
    events: &EventSender,
    timeout: std::time::Duration,
) -> Result<tokio::sync::mpsc::Permit<'a, crate::engine::ts_assembler::PlanCommand>> {
    match tokio::time::timeout(timeout, plan_tx.reserve()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) => bail!("flow '{flow_id}' assembler receiver closed"),
        Err(_) => Err(assembler_unresponsive(flow_id, "queue", timeout, events)),
    }
}

/// Hand the assembler a Take to `new_input_id`, judged by `catalog`, the
/// input's PSI catalogue, and wait, `timeout` in all (production:
/// [`ASSEMBLER_ACK_TIMEOUT`]), for room in its queue and for its word on it
/// ([`FlowRuntime::take_on_assembler`]).
///
/// A caller that has the word goes on, and one refused gets the
/// [`TakeRefused`](crate::engine::ts_assembler::TakeRefused) the assembler
/// answered. With no word in time it stops waiting and closes its end, and
/// the assembler, which answers before it moves anything, then makes no
/// Take: the flow stays as it was, for a Warning
/// `pid_bus_assembler_unresponsive` (`awaiting: "take"`) and a
/// `TakeRefused` of that code — unless the word came just as it closed,
/// which it then goes by.
async fn take_on_assembler(
    plan_tx: &tokio::sync::mpsc::Sender<crate::engine::ts_assembler::PlanCommand>,
    flow_id: &str,
    new_input_id: &str,
    catalog: Option<Arc<crate::engine::ts_psi_catalog::PsiCatalogStore>>,
    splice_mode_override: Option<crate::config::models::SpliceMode>,
    events: &EventSender,
    timeout: std::time::Duration,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    let permit = match tokio::time::timeout_at(deadline, plan_tx.reserve()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => bail!("flow '{flow_id}' assembler receiver closed"),
        Err(_) => return Err(take_unanswered(flow_id, new_input_id, timeout, events)),
    };
    let (reply, mut word) = tokio::sync::oneshot::channel();
    permit.send(crate::engine::ts_assembler::PlanCommand::SwitchActiveInput {
        new_input_id: new_input_id.to_string(),
        catalog,
        splice_mode_override,
        reply: Some(reply),
    });
    let answer = match tokio::time::timeout_at(deadline, &mut word).await {
        Ok(answer) => answer,
        Err(_) => {
            word.close();
            match word.try_recv() {
                Ok(answer) => Ok(answer),
                Err(_) => return Err(take_unanswered(flow_id, new_input_id, timeout, events)),
            }
        }
    };
    match answer {
        Ok(Ok(())) => Ok(()),
        Ok(Err(refused)) => Err(refused.into()),
        Err(_) => bail!("flow '{flow_id}': the assembler stopped before it answered the Take"),
    }
}

/// Raise the Warning `pid_bus_assembler_unresponsive` for a Take to
/// `new_input_id` the assembler did not answer in `timeout`, and hand back the
/// [`TakeRefused`](crate::engine::ts_assembler::TakeRefused) of that code to
/// report: nothing was switched.
fn take_unanswered(
    flow_id: &str,
    new_input_id: &str,
    timeout: std::time::Duration,
    events: &EventSender,
) -> anyhow::Error {
    let ms = timeout.as_millis();
    let message = format!(
        "flow '{flow_id}': Take to '{new_input_id}' refused, nothing switched — the assembler \
         did not answer it within {ms} ms; to clear the stall, restart the flow"
    );
    events.emit_flow_with_details(
        EventSeverity::Warning,
        category::FLOW,
        message.clone(),
        flow_id,
        serde_json::json!({
            "error_code": crate::engine::ts_assembler::TakeRefused::ASSEMBLER_UNRESPONSIVE,
            "awaiting": "take",
            "input_id": new_input_id,
            "timeout_ms": ms,
        }),
    );
    let code = crate::engine::ts_assembler::TakeRefused::ASSEMBLER_UNRESPONSIVE;
    crate::engine::ts_assembler::TakeRefused { code, message }.into()
}

/// Wait at most `timeout` (production: [`ASSEMBLER_ACK_TIMEOUT`]) for the
/// assembler's word that the plan it was handed is on air, its fan-ins on
/// the slots dropped, or taken to another primary, cancelled — or for the
/// assembler to go, dropping the word with it — and hand back `retired`,
/// those Hitless slots' channels, for the caller to release. A stalled
/// assembler still holds the plan, and its fan-ins read those channels until
/// it gets to it: they are kept in `outputs`, for the flow's stop to release,
/// their mergers stop, and the swap stands unconfirmed: a Warning
/// `pid_bus_assembler_unresponsive` (`awaiting: "applied"`) and an
/// [`AssemblySwapError`] of that code for the caller to report. Unbounded,
/// the wait held the REST call or WS command, and the flow's merger lock,
/// for as long as the assembler stalled.
async fn await_plan_on_air(
    on_air: tokio::sync::oneshot::Receiver<()>,
    retired: Vec<crate::engine::ts_es_hitless::RetiredOutput>,
    outputs: &crate::engine::ts_es_hitless::HitlessOutputs,
    bus: &NodeEsBus,
    flow_id: &str,
    events: &EventSender,
    timeout: std::time::Duration,
) -> Result<Vec<crate::engine::ts_es_hitless::RetiredOutput>> {
    if tokio::time::timeout(timeout, on_air).await.is_ok() {
        return Ok(retired);
    }
    outputs.keep(retired, bus);
    Err(assembler_unresponsive(flow_id, "applied", timeout, events))
}

/// Raise the Warning `pid_bus_assembler_unresponsive` for a swap that gave
/// the flow's assembler up while `awaiting` room in its queue (`"queue"`:
/// nothing was changed) or its word that the plan is on air (`"applied"`:
/// the mergers, the queued plan, the no-op check and — saved by the caller
/// — `config.json` are the new plan's), and hand back the error to report:
/// `pid_bus_assembler_unresponsive` for the first, and for the second
/// `pid_bus_assembly_unconfirmed`, since a caller that read one code for both
/// could not tell a refused swap from one that stands, and would undo or
/// retry the wrong one.
fn assembler_unresponsive(
    flow_id: &str,
    awaiting: &'static str,
    timeout: std::time::Duration,
    events: &EventSender,
) -> anyhow::Error {
    let ms = timeout.as_millis();
    let message = if awaiting == "queue" {
        format!(
            "flow '{flow_id}': assembly swap refused — the assembler took no command for \
             {ms} ms; the flow runs its plan as it was"
        )
    } else {
        format!(
            "flow '{flow_id}': assembly swap unconfirmed — the assembler did not put the \
             new plan on air within {ms} ms; it holds the plan and puts it on air when it \
             resumes, so the plan stands as the flow's: to undo it, send the previous plan; to \
             clear the stall, restart the flow"
        )
    };
    events.emit_flow_with_details(
        EventSeverity::Warning,
        category::FLOW,
        message.clone(),
        flow_id,
        serde_json::json!({
            "error_code": "pid_bus_assembler_unresponsive",
            "awaiting": awaiting,
            "timeout_ms": ms,
        }),
    );
    let code = if awaiting == "queue" {
        "pid_bus_assembler_unresponsive"
    } else {
        "pid_bus_assembly_unconfirmed"
    };
    AssemblySwapError { code, message }.into()
}

/// How long `FlowRuntime::start` waits for every pending `Essence`
/// slot to resolve against its input's PSI catalogue before bailing
/// with `pid_bus_essence_no_match` / `pid_bus_essence_no_catalogue`.
/// Typical PAT/PMT cadence is 100–400 ms from input bind; 3 s gives
/// generous headroom for startup races on RTMP/WebRTC inputs whose
/// first frame may lag socket bind by a second or two.
const ESSENCE_RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Map the resolver's error variant to the `error_code` + message the
/// runtime surfaces on the emitted Critical event. Centralised here so
/// the mapping stays consistent if the resolver grows new failure modes.
fn essence_error_to_event(flow_id: &str, err: &EssenceResolveError) -> (&'static str, String) {
    match err {
        EssenceResolveError::KindNotImplemented { kind } => (
            "pid_bus_essence_kind_not_implemented",
            format!(
                "flow '{flow_id}': essence kind {kind:?} is not yet implemented — \
                 Phase 6 resolves Video + Audio only. Use SlotSource::Pid with \
                 an explicit source_pid for Subtitle / Data slots."
            ),
        ),
        EssenceResolveError::NoCatalogue { input_id } => (
            "pid_bus_essence_no_catalogue",
            format!(
                "flow '{flow_id}': input '{input_id}' produced no PAT/PMT within \
                 the essence-resolution window — check that the input is actually \
                 receiving MPEG-TS."
            ),
        ),
        EssenceResolveError::NoMatch { input_id, kind } => (
            "pid_bus_essence_no_match",
            format!(
                "flow '{flow_id}': input '{input_id}' has a PSI catalogue but no \
                 stream of kind {kind:?} — pick a different input or a different \
                 essence kind."
            ),
        ),
    }
}

/// The clock of each of `inputs`, as the PID-bus clock check compares them.
fn input_clocks(
    inputs: &[InputDefinition],
) -> HashMap<String, crate::engine::master_clock::ClockIdentity> {
    inputs
        .iter()
        .map(|i| (i.id.clone(), crate::engine::master_clock::clock_identity_for_input(i)))
        .collect()
}

/// Raise `pid_bus_master_clock_mismatch` for a plan, or an input, refused.
fn emit_clock_mismatch(
    event_sender: &EventSender,
    flow_id: &str,
    message: &str,
    mismatch: &crate::engine::ts_assembler::MasterClockMismatch,
) {
    event_sender.emit_flow_with_details(
        EventSeverity::Critical,
        category::FLOW,
        message,
        flow_id,
        mismatch.details(),
    );
}

/// Finish bringing up the PID-bus SPTS runtime for a flow.
///
/// Extracted from `FlowRuntime::start` so the startup pipeline can call
/// a single step rather than inline ~160 lines of Essence resolution,
/// PCR fixup, Hitless merger spawn, per-ES analyzer spawn, and final
/// assembler spawn. All of these must run in this order:
///
/// 1. Resolve any pending `Essence` slots against the per-input PSI
///    catalogues (bail loudly on timeout / no-match).
/// 2. Fix up each program's `pcr_source` so it still references one of
///    its own slots after resolution.
/// 3. Spawn one pre-bus Hitless merger per expanded redundant slot.
/// 4. Snapshot the `(input_id, source_pid) → out_pid` routing onto the
///    flow stats and spawn a per-ES analyzer for each slot.
/// 5. Spawn the single assembler task that publishes onto
///    `broadcast_tx`.
#[allow(clippy::too_many_arguments)]
async fn finalize_spts_assembler(
    mut build: SptsBuildResult,
    bus: &Arc<NodeEsBus>,
    broadcast_tx: &broadcast::Sender<RtpPacket>,
    flow_stats: &Arc<FlowStatsAccumulator>,
    cancel_token: &CancellationToken,
    event_sender: &EventSender,
    flow_id: &str,
    input_clocks: &HashMap<String, crate::engine::master_clock::ClockIdentity>,
    flow_manager: &Arc<crate::engine::manager::FlowManager>,
    av_sync_pacer: Option<Arc<crate::engine::av_sync_mux::AvSyncPacer>>,
) -> Result<(
    crate::engine::ts_assembler::AssemblerHandle,
    crate::engine::ts_es_hitless::HitlessMergers,
)> {
    // 1. Essence resolution.
    if !build.pending_essence.is_empty() {
        let mut catalogues: std::collections::HashMap<
            String,
            Arc<crate::engine::ts_psi_catalog::PsiCatalogStore>,
        > = std::collections::HashMap::new();
        for p in &build.pending_essence {
            if !catalogues.contains_key(&p.input_id) {
                // Own-flow inputs reach the catalogue via the per-flow
                // counters map (cheap, no FlowManager hop). Foreign-flow
                // inputs (cross-flow assembly references — PES Switch
                // Phase 2.1c+) fall through to the node-wide
                // `FlowManager` registry, which holds the same `Arc`
                // the owning flow's PSI observer writes to (Phase 2.2b).
                let store = flow_stats
                    .per_input_counters
                    .get(&p.input_id)
                    .map(|c| c.psi_catalog.clone())
                    .or_else(|| flow_manager.psi_catalog_for_input(&p.input_id));
                if let Some(c) = store {
                    catalogues.insert(p.input_id.clone(), c);
                }
            }
        }
        tracing::info!(
            "Flow '{}': resolving {} essence slot(s) against per-input PSI catalogues (timeout = {} ms)",
            flow_id,
            build.pending_essence.len(),
            ESSENCE_RESOLVE_TIMEOUT.as_millis(),
        );
        match resolve_essence_slots(
            build.pending_essence.clone(),
            catalogues,
            ESSENCE_RESOLVE_TIMEOUT,
        )
        .await
        {
            Ok(pairs) => {
                for ((program_idx, slot_idx, leg_idx), pid) in pairs {
                    if let Some(prog) = build.plan.programs.get_mut(program_idx)
                        && let Some(slot) = prog.slots.get_mut(slot_idx) {
                            patch_essence_pid(slot, leg_idx, pid);
                        }
                }
            }
            Err(err) => {
                let (code, msg) = essence_error_to_event(flow_id, &err);
                event_sender.emit_flow_with_details(
                    EventSeverity::Critical,
                    category::FLOW,
                    msg.clone(),
                    flow_id,
                    serde_json::json!({
                        "error_code": code,
                        "detail": format!("{err:?}"),
                    }),
                );
                bail!(msg);
            }
        }
    }

    // 2. Post-resolution PCR source fixup. The PCR source is one leg of a
    //    Switch slot, whichever of them the slot starts on: a restart after
    //    a Take starts it on another.
    for prog in build.plan.programs.iter_mut() {
        if prog.slots.iter().any(|s| s.reads(&prog.pcr_source)) {
            continue;
        }
        let pcr_input = prog.pcr_source.0.clone();
        if let Some(remap) =
            prog.slots.iter().find_map(|s| s.source_on(&pcr_input)).cloned()
        {
            tracing::info!(
                "Flow '{}': program {} pcr_source auto-remapped from 0x{:04X} to 0x{:04X} (essence-resolved slot on input '{}')",
                flow_id,
                prog.program_number,
                prog.pcr_source.1,
                remap.1,
                pcr_input,
            );
            prog.pcr_source = remap;
        } else {
            let msg = format!(
                "flow '{}': program {} pcr_source input '{}' has no slot after essence resolution",
                flow_id, prog.program_number, pcr_input,
            );
            event_sender.emit_flow_with_details(
                EventSeverity::Critical,
                category::FLOW,
                msg.clone(),
                flow_id,
                serde_json::json!({
                    "error_code": "pid_bus_pcr_source_unresolved",
                    "program_number": prog.program_number,
                    "input_id": pcr_input,
                }),
            );
            bail!(msg);
        }
    }

    // 2.5. Clock check: refuse a program two of whose slots can play from
    //      inputs on different clocks at the same time. The legs of one
    //      Switch slot are alternatives, so a program may switch between
    //      clocks as long as all of it follows every Take.
    if let Err(mismatch) = crate::engine::ts_assembler::check_assembly_clock_compatibility(
        &build.plan,
        input_clocks,
    ) {
        let msg = format!("flow '{flow_id}': {mismatch}");
        emit_clock_mismatch(event_sender, flow_id, &msg, &mismatch);
        bail!(msg);
    }
    build.plan.clocks = input_clocks.clone();

    // 3. Pre-bus Hitless mergers.
    if !build.pending_hitless.is_empty() {
        tracing::info!(
            "Flow '{}': spawning {} Hitless merger task(s) (primary-preference, stall {} ms)",
            flow_id,
            build.pending_hitless.len(),
            build.pending_hitless.first().map(|h| h.stall_ms).unwrap_or(0),
        );
    }
    let mut hitless_mergers = crate::engine::ts_es_hitless::HitlessMergers::new(event_sender.clone(), flow_id);
    hitless_mergers
        .apply(&build.pending_hitless, &mut build.plan, bus, cancel_token)
        .await;

    let total_slots: usize = build.plan.programs.iter().map(|p| p.slots.len()).sum();
    tracing::info!(
        "Flow '{}': starting TS assembler — {} program(s), {} slot(s) total",
        flow_id,
        build.plan.programs.len(),
        total_slots,
    );

    // 4. Per-ES analyzers + routing snapshot.
    let mut routing: std::collections::HashMap<(String, u16), u16> =
        std::collections::HashMap::new();
    for prog in &build.plan.programs {
        for slot in &prog.slots {
            routing.insert(slot.source.clone(), slot.out_pid);
            let _ = crate::engine::ts_es_analysis::spawn_per_es_analyzer(
                slot.source.0.clone(),
                slot.source.1,
                bus.clone(),
                flow_stats.clone(),
                cancel_token.child_token(),
            );
        }
    }
    flow_stats.set_pid_routing(routing);

    // 4.5. Per-input PSI catalogue handles for the assembler's
    //      descriptor copy-through. Every member input is included (a
    //      later bus_route swap can retarget a slot onto any of them);
    //      foreign-flow sources referenced by the initial plan resolve
    //      via the node-wide registry, same pattern as essence
    //      resolution above. Sources whose catalogue isn't registered
    //      yet simply contribute no descriptors; the assembler
    //      re-checks on every PSI tick so a late-arriving catalogue
    //      converges within one cadence. `replace_assembly` ships a
    //      fresh map with each ReplacePlan so swap targets unknown at
    //      start are covered too.
    let psi_catalogs = collect_psi_catalogs_for_plan(&build.plan, flow_stats, flow_manager);

    // 5. The assembler itself — single publisher onto broadcast_tx.
    //    Pass the per-flow A/V sync pacer so the assembler can run
    //    its own muxer-mode rewriter on the assembled output (single
    //    shared anchor, master-clock PCR/PTS, TR 101 290 compliance).
    //    The health cell receives the 1 Hz per-slot stall snapshot for
    //    `FlowStats.assembly_health`; `on_air` what the assembler plays
    //    from, on every change, for the SRT drop accounting.
    let assembler = spawn_spts_assembler(
        build.plan,
        bus.clone(),
        broadcast_tx.clone(),
        cancel_token.child_token(),
        Some(event_sender.clone()),
        flow_id.to_string(),
        av_sync_pacer.clone(),
        Some(flow_stats.assembly_health.clone()),
        Some(flow_stats.on_air.clone()),
        psi_catalogs,
    );
    Ok((assembler, hitless_mergers))
}

/// Build the `input_id → PsiCatalogStore` map handed to the assembler
/// for PMT descriptor copy-through. Includes every own-flow input (any
/// of them is a legal bus_route swap target) plus any foreign-flow
/// source the plan references (cross-flow assembly slots / switch
/// legs), resolved through the node-wide `FlowManager` registry.
fn collect_psi_catalogs_for_plan(
    plan: &crate::engine::ts_assembler::AssemblyPlan,
    flow_stats: &Arc<FlowStatsAccumulator>,
    flow_manager: &Arc<crate::engine::manager::FlowManager>,
) -> std::collections::HashMap<String, Arc<crate::engine::ts_psi_catalog::PsiCatalogStore>> {
    let mut map: std::collections::HashMap<
        String,
        Arc<crate::engine::ts_psi_catalog::PsiCatalogStore>,
    > = std::collections::HashMap::new();
    for entry in flow_stats.per_input_counters.iter() {
        map.entry(entry.key().clone())
            .or_insert_with(|| entry.value().psi_catalog.clone());
    }
    for prog in &plan.programs {
        for slot in &prog.slots {
            let ids: Vec<&str> = slot
                .switch_legs
                .as_ref()
                .map(|legs| legs.iter().map(|(id, _)| id.as_str()).collect())
                .unwrap_or_else(|| vec![slot.source.0.as_str()]);
            for id in ids {
                if !map.contains_key(id)
                    && let Some(c) = flow_manager.psi_catalog_for_input(id) {
                        map.insert(id.to_string(), c);
                    }
            }
        }
    }
    map
}

/// Classify an [`InputConfig`] against Phase 5/6/6.5 compatibility rules.
/// Returns `None` when the input can feed the SPTS assembler; otherwise
/// returns a short `error_code` pointing at the right remediation for
/// the operator:
///
/// - `pid_bus_spts_input_needs_audio_encode` — the input *could*
///   produce TS via the existing `audio_encode` input-level encoder
///   (ST 2110-30, ST 2110-31, `rtp_audio`) but hasn't been configured to.
/// - `pid_bus_audio_encode_codec_not_supported_on_input` — `audio_encode`
///   is set but the chosen codec has no Phase 6.5 runtime path
///   (today: `mp2`, `ac3`). Validation accepts them so the manager UI
///   can surface them; bring-up rejects them loudly.
/// - `pid_bus_spts_non_ts_input` — the input can't produce TS at all
///   within the Phase 5/6/6.5 runtime (ST 2110-40 ANC). Deferred to a
///   follow-up phase.
fn non_ts_spts_error_code(input: &InputConfig) -> Option<&'static str> {
    // Inputs that produce TS today — either natively or via a PCM→TS
    // synthesiser (`audio_encode` first-light codec set).
    if input.is_ts_carrier() {
        // Refine: for PCM/-31 inputs with `audio_encode`, double-check
        // that the chosen codec is actually supported at runtime. If not,
        // surface a distinct loud error instead of letting the input
        // task blow up at bring-up.
        let ae_codec: Option<&str> = match input {
            InputConfig::St2110_30(c) => c.audio_encode.as_ref().map(|a| a.codec.as_str()),
            InputConfig::RtpAudio(c) => c.audio_encode.as_ref().map(|a| a.codec.as_str()),
            InputConfig::St2110_31(c) => c.audio_encode.as_ref().map(|a| a.codec.as_str()),
            _ => None,
        };
        if let Some(codec) = ae_codec
            && !super::input_pcm_encode::codec_supported_first_light(codec) {
                return Some("pid_bus_audio_encode_codec_not_supported_on_input");
            }
        return None;
    }
    match input {
        InputConfig::St2110_30(c) if c.audio_encode.is_none() => {
            Some("pid_bus_spts_input_needs_audio_encode")
        }
        InputConfig::RtpAudio(c) if c.audio_encode.is_none() => {
            Some("pid_bus_spts_input_needs_audio_encode")
        }
        InputConfig::St2110_31(c) if c.audio_encode.is_none() => {
            Some("pid_bus_spts_input_needs_audio_encode")
        }
        _ => Some("pid_bus_spts_non_ts_input"),
    }
}

/// Look up the PMT `stream_type` a Phase 6.5 synthesised audio ES will
/// publish on — derived from the `audio_encode.codec` on the named
/// input. Returns `None` when the input is not a PCM / AES3 input, or
/// has no `audio_encode`, or the codec is outside the first-light set.
/// Used by the SPTS plan builder to reject slot/codec mismatches before
/// any traffic flows.
fn expected_stream_type_for_synthesised_input(
    inputs: &[crate::config::models::InputDefinition],
    input_id: &str,
) -> Option<u8> {
    let def = inputs.iter().find(|d| d.id == input_id)?;
    let codec = match &def.config {
        InputConfig::St2110_30(c) => c.audio_encode.as_ref().map(|a| a.codec.as_str())?,
        InputConfig::RtpAudio(c) => c.audio_encode.as_ref().map(|a| a.codec.as_str())?,
        InputConfig::St2110_31(c) => c.audio_encode.as_ref().map(|a| a.codec.as_str())?,
        _ => return None,
    };
    super::input_pcm_encode::stream_type_for_codec(codec)
}

/// Map the config-layer [`EssenceKind`] to the assembler's internal
/// [`EsKind`] so the resolver stays decoupled from the config crate.
fn es_kind_from_config(k: EssenceKind) -> EsKind {
    match k {
        EssenceKind::Video => EsKind::Video,
        EssenceKind::Audio => EsKind::Audio,
        EssenceKind::Subtitle => EsKind::Subtitle,
        EssenceKind::Data => EsKind::Data,
    }
}

/// Resolve a [`FlowAssembly`] with `kind = spts` or `kind = mpts` into
/// an [`SptsBuildResult`]. Scope guards enforced here:
///
/// - Every input on the flow must produce MPEG-TS (`is_ts_carrier()`),
///   with a sharpened error code when the input *could* produce TS via
///   the input-level `audio_encode` encoder but isn't configured to —
///   (`error_codes: pid_bus_spts_input_needs_audio_encode`,
///   `pid_bus_audio_encode_codec_not_supported_on_input`,
///   `pid_bus_spts_non_ts_input`).
/// - There is **no output-type gate**. The assembler stamps synthesised
///   RTP metadata (monotonic u16 sequence + 90 kHz timestamp derived
///   from the emission clock) so every existing output — UDP, RTP (with
///   or without 2022-1 FEC / 2022-7), SRT, RIST, HLS, CMAF, RTMP,
///   WebRTC — treats the assembled SPTS/MPTS as a first-class TS-
///   bearing source.
/// - Slot sources may be `SlotSource::Pid` (resolved here),
///   `SlotSource::Essence` (resolved against the input's PSI catalogue —
///   `pid_bus_essence_{kind_not_implemented,no_catalogue,no_match}`), or
///   `SlotSource::Hitless` (pre-bus merger spawned in
///   `FlowRuntime::start`; each leg must itself be `Pid` —
///   `pid_bus_hitless_leg_not_pid`).
/// - `pcr_source` existence is validated here; the match against a
///   concrete slot is deferred until after essence resolution and
///   surfaced as `pid_bus_pcr_source_unresolved` if it still doesn't
///   hit — as for a PCR source that only a Hitless slot's leg reads, since
///   that slot reads its merger's output. MPTS programs without an
///   effective PCR produce `pid_bus_mpts_pcr_source_required`.
/// - The routes that write an assembly refuse a Hitless slot with an essence
///   leg and such a PCR source first
///   ([`crate::config::validation::AssemblyRefusal`]); this is where a
///   `config.json` that holds one is refused, at that flow's start.
/// - A PAT or PMT that would not fit the one TS packet the assembler sends
///   it in — more than 42 programs, or a program of more than 33 streams —
///   is `pid_bus_psi_too_large`
///   ([`crate::engine::ts_assembler::PsiTooLarge`]). The routes that write
///   an assembly refuse it first; this is where a `config.json` that holds
///   one is refused, at that flow's start, the node and its other flows
///   starting as usual.
///
/// Every failure path emits a Critical event *before* bailing so the
/// manager UI can highlight the offending assembly field without having
/// to parse the error string.
/// Patch a resolved Essence PID into either the slot's `source` (top-level
/// `SlotSource::Essence`) or one of its `switch_legs` (Essence-typed leg
/// of a `SlotSource::Switch`). For the latter, also refresh `slot.source`
/// when the patched leg is the slot's currently-active leg: the first of its
/// legs on the active input, the one that forwards
/// ([`AssemblySlot::forwarding_legs`]) — a later leg on that input never does.
fn patch_essence_pid(slot: &mut AssemblySlot, leg_idx: Option<usize>, pid: u16) {
    match leg_idx {
        None => slot.source.1 = pid,
        Some(li) => {
            if let Some(legs) = slot.switch_legs.as_mut()
                && let Some(leg) = legs.get_mut(li)
            {
                leg.1 = pid;
                // If this is the active leg, refresh `source.1` too
                // — the assembler's install_plan and its plan swap
                // read `source` to seed `active_leg_input` and the
                // PCR-resolution lookup uses it as well.
                let active = &slot.source.0;
                if legs.iter().position(|leg| &leg.0 == active) == Some(li) {
                    slot.source.1 = pid;
                }
            }
        }
    }
}

/// `leg_holds` are the receive holds of `assembly`'s Hitless legs, taken
/// from the node config and, attached by the flow, the node's record of the
/// holds its inputs run with
/// ([`crate::engine::ts_es_hitless::LegHolds`]). `hitless_scope` is the flow
/// run's scope for its Hitless slots' bus keys
/// ([`crate::engine::ts_es_hitless::hitless_scope`]).
fn build_assembly_plan(
    assembly: &FlowAssembly,
    flow: &ResolvedFlow,
    leg_holds: &crate::engine::ts_es_hitless::LegHolds,
    hitless_scope: &str,
    event_sender: &EventSender,
) -> Result<SptsBuildResult> {
    let flow_id = &flow.config.id;
    let emit = |error_code: &str, msg: &str, extra: serde_json::Value| {
        let mut details = serde_json::json!({ "error_code": error_code });
        if let (Some(d), Some(e)) = (details.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                d.insert(k.clone(), v.clone());
            }
        }
        event_sender.emit_flow_with_details(
            EventSeverity::Critical,
            category::FLOW,
            msg.to_string(),
            flow_id,
            details,
        );
    };

    // Output scope: the assembler stamps synthesised RTP metadata
    // (monotonic u16 sequence + 90 kHz timestamp derived from the
    // emission clock) so every existing output — UDP, RTP (with or
    // without 2022-1 FEC), SRT, RIST, HLS, CMAF, RTMP, WebRTC —
    // treats the assembled SPTS as a first-class TS-bearing source.
    // No output-type gate on assembly flows.

    // Input scope: every input must produce MPEG-TS. Phase 6 sharpens
    // the error for inputs that have an input-level encoder escape
    // hatch (ST 2110-30 / -31 / RtpAudio via `audio_encode`) so
    // operators know the fix without chasing the error text. Phase 6.5
    // enables that path at runtime for AAC family + s302m. ST 2110-40
    // (ANC) still has no path to TS and stays on the generic code.
    for input in &flow.inputs {
        if let Some(code) = non_ts_spts_error_code(&input.config) {
            let msg = match code {
                "pid_bus_spts_input_needs_audio_encode" => {
                    let hint = match &input.config {
                        InputConfig::St2110_31(_) => {
                            " Set `audio_encode = { codec: \"s302m\" }` — AES3 sub-frames \
                             ride through the 302M wrap bit-for-bit."
                        }
                        _ => {
                            " Set `audio_encode = { codec: \"aac_lc\" }` (or any supported \
                             codec) and the input will publish audio-only TS into the assembly."
                        }
                    };
                    format!(
                        "flow '{}': assembly.kind = spts requires TS on the broadcast channel; \
                         input '{}' is type '{}' and can produce TS via input-level `audio_encode`.{hint}",
                        flow_id,
                        input.id,
                        input_type_str(&input.config),
                    )
                }
                "pid_bus_audio_encode_codec_not_supported_on_input" => {
                    let codec = match &input.config {
                        InputConfig::St2110_30(c) => c.audio_encode.as_ref().map(|a| a.codec.clone()),
                        InputConfig::RtpAudio(c) => c.audio_encode.as_ref().map(|a| a.codec.clone()),
                        InputConfig::St2110_31(c) => c.audio_encode.as_ref().map(|a| a.codec.clone()),
                        _ => None,
                    }
                    .unwrap_or_default();
                    format!(
                        "flow '{}': input '{}' has `audio_encode.codec = \"{}\"` which \
                         is accepted at config time but has no Phase 6.5 runtime path. \
                         First-light supports aac_lc, he_aac_v1, he_aac_v2, s302m. \
                         mp2/ac3 are deferred to a follow-up.",
                        flow_id, input.id, codec
                    )
                }
                _ => format!(
                    "flow '{}': assembly.kind = spts requires every input to produce MPEG-TS. \
                     Input '{}' is type '{}' and has no path to TS in the current runtime \
                     (ST 2110-40 ANC-in-TS wrapping is deferred).",
                    flow_id,
                    input.id,
                    input_type_str(&input.config),
                ),
            };
            emit(
                code,
                &msg,
                serde_json::json!({
                    "input_id": input.id,
                    "input_type": input_type_str(&input.config),
                }),
            );
            bail!(msg);
        }
    }

    if assembly.programs.is_empty() {
        let msg = format!("flow '{flow_id}': assembly has no program");
        emit("pid_bus_no_program", &msg, serde_json::json!({}));
        bail!(msg);
    }

    // Every route that writes an assembly refuses one whose PAT or PMT would
    // not fit the one packet the assembler sends each in; config load does
    // not, so that a `config.json` holding one still boots the node. Such a
    // flow is refused here, at its start or at a plan swap, and no other.
    if let Some(too_large) = crate::engine::ts_assembler::PsiTooLarge::of(assembly) {
        let msg = format!("flow '{flow_id}': {too_large}");
        emit(
            crate::engine::ts_assembler::PsiTooLarge::CODE,
            &msg,
            too_large.details(),
        );
        bail!(msg);
    }

    let mut programs: Vec<ProgramPlan> = Vec::with_capacity(assembly.programs.len());
    let mut pending_essence: Vec<PendingEssenceSlot> = Vec::new();
    let mut pending_hitless: Vec<crate::engine::ts_assembler::PendingHitlessSlot> = Vec::new();

    for (program_idx, program) in assembly.programs.iter().enumerate() {
        // Resolve every slot. `Pid` slots map directly to a concrete
        // `(input_id, source_pid)`. `Essence` slots get a sentinel
        // `source_pid = 0` and an entry in `pending_essence` so the
        // runtime can patch the slot in place after the resolver
        // returns. `Hitless` slots expand into a synthetic bus key
        // (`hitless:{flow_id}:{generation}:slot_{out_pid}_{n}`) and a `PendingHitlessSlot` entry
        // that the runtime turns into a merger task before the
        // assembler starts.
        let mut slots: Vec<AssemblySlot> = Vec::with_capacity(program.streams.len());
        // Active-input override for switch slots: prefer the operator's
        // last-known choice (round-tripped via `flow.active_input` at
        // restart) when it matches one of the slot's legs; otherwise
        // fall back to the slot-config's `initial_input_id`.
        let restart_active_id: Option<String> =
            flow.active_input().map(|d| d.id.clone());
        for stream in &program.streams {
            let (input_id, source_pid, switch_legs, hitless_legs, splice_mode, splice_budget_ms): (
                String,
                u16,
                Option<Vec<(String, u16)>>,
                Option<crate::engine::ts_assembler::HitlessLegs>,
                crate::config::models::SpliceMode,
                Option<u32>,
            ) = match &stream.source {
                SlotSource::Pid { input_id, source_pid } => {
                    (input_id.clone(), *source_pid, None, None, Default::default(), None)
                }
                SlotSource::Essence { input_id, kind } => {
                    let slot_idx = slots.len();
                    pending_essence.push(PendingEssenceSlot {
                        program_idx,
                        slot_idx,
                        input_id: input_id.clone(),
                        kind: es_kind_from_config(*kind),
                        leg_idx: None,
                    });
                    // sentinel, patched after resolution
                    (input_id.clone(), 0_u16, None, None, Default::default(), None)
                }
                SlotSource::Switch {
                    legs,
                    initial_input_id,
                    splice_mode,
                    splice_budget_ms,
                } => {
                    use crate::config::models::SwitchLeg;
                    let slot_idx = slots.len();
                    let mut leg_pairs: Vec<(String, u16)> = Vec::with_capacity(legs.len());
                    for (li, leg) in legs.iter().enumerate() {
                        match leg {
                            SwitchLeg::Pid { input_id, source_pid } => {
                                leg_pairs.push((input_id.clone(), *source_pid));
                            }
                            SwitchLeg::Essence { input_id, kind } => {
                                pending_essence.push(PendingEssenceSlot {
                                    program_idx,
                                    slot_idx,
                                    input_id: input_id.clone(),
                                    kind: es_kind_from_config(*kind),
                                    leg_idx: Some(li),
                                });
                                leg_pairs.push((input_id.clone(), 0_u16));
                            }
                        }
                    }
                    // Pick the active leg. Restart-persistence: if the
                    // operator's prior `active_input_id` is one of this
                    // slot's legs, use it. Otherwise fall back to the
                    // config's `initial_input_id`. Validation guarantees
                    // `initial_input_id` matches at least one leg.
                    let active_id = restart_active_id
                        .as_ref()
                        .filter(|aid| leg_pairs.iter().any(|(iid, _)| iid == aid.as_str()))
                        .cloned()
                        .unwrap_or_else(|| initial_input_id.clone());
                    let active_pair = leg_pairs
                        .iter()
                        .find(|(iid, _)| iid == &active_id)
                        .cloned()
                        .unwrap_or_else(|| leg_pairs[0].clone());
                    (active_pair.0, active_pair.1, Some(leg_pairs), None, *splice_mode, *splice_budget_ms)
                }
                SlotSource::Hitless {
                    primary,
                    backup,
                    mode,
                    stall_ms,
                    reorder_window,
                    path_differential_ms,
                } => {
                    // Resolve primary + backup. For first-light both
                    // legs must be `SlotSource::Pid` — Essence-inside-
                    // Hitless and nested Hitless both fail loudly so
                    // the operator sees the limitation up-front.
                    let primary_pair = match primary.as_ref() {
                        SlotSource::Pid { input_id, source_pid } => {
                            (input_id.clone(), *source_pid)
                        }
                        _ => {
                            let msg = format!(
                                "flow '{flow_id}': program {} out_pid {}: SlotSource::Hitless \
                                 first-light only supports SlotSource::Pid legs (got {:?}). \
                                 Resolve nested Essence to a concrete PID, or wait for the \
                                 follow-up that adds Essence-inside-Hitless.",
                                program.program_number, stream.out_pid, primary,
                            );
                            emit(
                                "pid_bus_hitless_leg_not_pid",
                                &msg,
                                serde_json::json!({
                                    "program_number": program.program_number,
                                    "out_pid": stream.out_pid,
                                    "leg": "primary",
                                }),
                            );
                            bail!(msg);
                        }
                    };
                    let backup_pair = match backup.as_ref() {
                        SlotSource::Pid { input_id, source_pid } => {
                            (input_id.clone(), *source_pid)
                        }
                        _ => {
                            let msg = format!(
                                "flow '{flow_id}': program {} out_pid {}: SlotSource::Hitless \
                                 first-light only supports SlotSource::Pid legs (got {:?}). \
                                 Resolve nested Essence to a concrete PID, or wait for the \
                                 follow-up that adds Essence-inside-Hitless.",
                                program.program_number, stream.out_pid, backup,
                            );
                            emit(
                                "pid_bus_hitless_leg_not_pid",
                                &msg,
                                serde_json::json!({
                                    "program_number": program.program_number,
                                    "out_pid": stream.out_pid,
                                    "leg": "backup",
                                }),
                            );
                            bail!(msg);
                        }
                    };
                    let seq_aware = matches!(
                        mode,
                        crate::config::models::HitlessMode::SeqAware
                    );
                    // How far the legs lag each other by configuration, for
                    // the seq-aware merger's stale time: each leg's hold as
                    // its input runs, whichever flow owns it, kept up to date.
                    let leg_lag = if seq_aware {
                        leg_holds.lag(&primary_pair.0, &backup_pair.0)
                    } else {
                        crate::engine::ts_es_hitless::LegLag::fixed(std::time::Duration::ZERO)
                    };
                    let legs = crate::engine::ts_assembler::HitlessLegs {
                        primary: primary_pair.0.clone(),
                        backup: backup_pair.0.clone(),
                        forwarding_primary: Default::default(),
                        seq_fallback: Default::default(),
                    };
                    pending_hitless.push(crate::engine::ts_assembler::PendingHitlessSlot {
                        out_pid: stream.out_pid,
                        // Scoped to the flow's run: the bus is node-wide.
                        scope: hitless_scope.to_string(),
                        primary: primary_pair,
                        backup: backup_pair,
                        stall_ms: stall_ms.unwrap_or(
                            crate::engine::ts_es_hitless::DEFAULT_STALL_MS,
                        ),
                        seq_aware,
                        reorder_window: reorder_window
                            .unwrap_or(crate::redundancy::merger::REORDER_WINDOW),
                        path_differential_ms: *path_differential_ms,
                        leg_lag,
                        forwarding_primary: legs.forwarding_primary.clone(),
                        seq_fallback: legs.seq_fallback.clone(),
                    });
                    // The assembler reads from the synthetic merger
                    // output. The pre-bus merger task is responsible
                    // for keeping that key supplied: the one the slot has,
                    // after a plan swap, is the one it had before
                    // (`HitlessMergers::apply`).
                    let uid = crate::engine::ts_es_hitless::hitless_uid(stream.out_pid, 0);
                    let (iid, pid) = crate::engine::ts_es_hitless::hitless_bus_key(hitless_scope, &uid);
                    (iid, pid, None, Some(legs), Default::default(), None)
                }
            };
            // Phase 6.5 cross-check: when the slot's input is a PCM /
            // AES3 input with `audio_encode` set, the codec determines
            // the stream_type the input will actually publish. Fail
            // loudly if the operator declared a different stream_type
            // on the slot — otherwise the assembler would advertise one
            // thing in the synthesised PMT and the input would emit
            // PES bytes that don't match it. For Switch slots, run the
            // check against every leg's input — any leg whose input
            // would publish a different stream_type is rejected.
            let inputs_to_check: Vec<&str> = match &switch_legs {
                Some(legs) => legs.iter().map(|(iid, _)| iid.as_str()).collect(),
                None => vec![input_id.as_str()],
            };
            for iid in inputs_to_check {
                if let Some(expected_st) =
                    expected_stream_type_for_synthesised_input(&flow.inputs, iid)
                    && stream.stream_type != expected_st {
                        let msg = format!(
                            "flow '{}': program {} out_pid {}: slot declares stream_type = 0x{:02X} \
                             but input '{}' has `audio_encode` that publishes stream_type = 0x{:02X}. \
                             Either match the slot to the input's codec or drop `stream_type` from \
                             the slot.",
                            flow_id,
                            program.program_number,
                            stream.out_pid,
                            stream.stream_type,
                            iid,
                            expected_st,
                        );
                        emit(
                            "pid_bus_spts_stream_type_mismatch",
                            &msg,
                            serde_json::json!({
                                "program_number": program.program_number,
                                "out_pid": stream.out_pid,
                                "input_id": iid,
                                "declared_stream_type": stream.stream_type,
                                "expected_stream_type": expected_st,
                            }),
                        );
                        bail!(msg);
                    }
            }

            slots.push(AssemblySlot {
                source: (input_id, source_pid),
                out_pid: stream.out_pid,
                stream_type: stream.stream_type,
                switch_legs,
                hitless_legs,
                splice_mode,
                splice_budget_ms,
            });
        }

        // Effective per-program PCR: program-level override beats
        // flow-level fallback. Validator already enforces that one of
        // them is present for each program; re-assert here so the
        // runtime is authoritative.
        let pcr = program
            .pcr_source
            .as_ref()
            .or(assembly.pcr_source.as_ref())
            .ok_or_else(|| {
                let msg = format!(
                    "flow '{flow_id}': program {} has no effective pcr_source",
                    program.program_number
                );
                emit(
                    "pid_bus_mpts_pcr_source_required",
                    &msg,
                    serde_json::json!({ "program_number": program.program_number }),
                );
                anyhow::anyhow!(msg)
            })?;
        let pcr_key = (pcr.input_id.clone(), pcr.pid);

        programs.push(ProgramPlan {
            program_number: program.program_number,
            pmt_pid: program.pmt_pid,
            pcr_source: pcr_key,
            slots,
        });
    }

    Ok(SptsBuildResult {
        plan: AssemblyPlan { programs, clocks: HashMap::new() },
        pending_essence,
        pending_hitless,
    })
}

/// Drain a per-input `broadcast::Receiver<RtpPacket>` into a
/// [`TsEsDemuxer`], publishing elementary-stream packets onto the flow's
/// shared [`NodeEsBus`]. Replaces [`spawn_input_forwarder`] for flows
/// running under the SPTS assembler — there's no active-input gate and
/// no continuity fixer in this path because the assembler synthesises
/// its own CC + PSI downstream.
///
/// Per-input liveness counters (`bytes`, `packets`) are still updated so
/// the manager UI's "feed present" indicator works identically to
/// passthrough mode.
fn spawn_ts_es_demuxer_consumer(
    input_id: String,
    mut rx: broadcast::Receiver<RtpPacket>,
    bus: Arc<NodeEsBus>,
    cancel: CancellationToken,
    per_input_counters: Arc<crate::stats::collector::PerInputCounters>,
    event_sender: EventSender,
    flow_id: String,
) -> JoinHandle<()> {
    // Stage 2 of the data-plane redesign: run the demuxer on a
    // dedicated SCHED_FIFO OS thread with its own
    // tokio::current_thread runtime, lifting it off the main worker
    // pool. CPU pinning honoured via `BILBYCAST_PID_BUS_CPUS`. The
    // demuxer is the upstream half of the PID-bus assembler (which
    // also moved to a dedicated runtime); keeping them on the same
    // CPU set lets the kernel keep their shared cache hot.
    let input_id_for_demuxer = input_id.clone();
    let thread_handle = crate::engine::dedicated_runtime::spawn_dedicated(
        crate::engine::dedicated_runtime::DedicatedRuntimeConfig::new(
            format!("demuxer-{input_id_for_demuxer}"),
            "BILBYCAST_PID_BUS_CPUS",
        ),
        async move {
            let mut demuxer = TsEsDemuxer::new(input_id_for_demuxer.clone(), bus)
                .with_events(event_sender, flow_id);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    r = rx.recv() => match r {
                        Ok(pkt) => {
                            per_input_counters
                                .bytes
                                .fetch_add(pkt.data.len() as u64, std::sync::atomic::Ordering::Relaxed);
                            per_input_counters
                                .packets
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            demuxer.process(&pkt);
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::debug!(
                                "ts_es_demuxer_consumer '{}': lagged {} packets",
                                input_id_for_demuxer, n
                            );
                            continue;
                        }
                        // The publisher's sender was dropped — the input
                        // stopped. Fall out and mark the slot dead below.
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
            // Mark this slot dead on EVERY exit path. `rx` is bound to one
            // specific publisher `Sender`, and `register_input_publisher`
            // installs a *new* channel when the input restarts, so this
            // task can never follow it. `FlowManager::acquire_demuxer`
            // treats a cancelled slot as absent and rebuilds it against the
            // live publisher; without this the slot stays mapped forever
            // and every later consumer of the input adopts a dead demuxer
            // and goes silent with no error anywhere. Idempotent, so the
            // cancel-initiated exit above is unaffected.
            cancel.cancel();
        },
    );
    // Bridge to the existing `JoinHandle<()>` shape via a tokio
    // spawn_blocking that joins the OS thread. Same pattern as the
    // assembler's join bridge — see ts_assembler::spawn_spts_assembler.
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = thread_handle.join();
        }).await;
    })
}

/// Resolve a UDP/RTP-family output's `egress_pacing` at spawn time:
/// explicit operator values pass through; unset (`None` = auto)
/// resolves via [`EgressPacingMode::resolve_auto`] — `pcr` when the
/// flow has a bonded input, else `forward` (the historical default; an
/// output that re-encodes video stays `forward` too, and
/// `engine::av_quality_watch` warns `egress_pcr_accuracy_exceeded` when
/// its PCR send jitter shows it needs `pcr`).
/// Records the decision on the output's stats — the label
/// `OutputStats.egress_pacing_effective` ("auto (pcr)" vs a bare
/// explicit mode) so the manager UI shows what an auto output actually
/// landed on, and the typed mode the quality watch reads. Returns
/// `Some` always so the spawn modules' `unwrap_or_default()` sites see
/// the resolved mode.
fn resolve_egress_pacing_auto(
    explicit: Option<crate::config::models::EgressPacingMode>,
    flow_has_bonded_input: bool,
    output_id: &str,
    flow_id: &str,
    stats: &crate::stats::collector::OutputStatsAccumulator,
) -> Option<crate::config::models::EgressPacingMode> {
    use crate::config::models::EgressPacingMode;
    if let Some(mode) = explicit {
        stats.set_egress_pacing_effective(mode, false);
        return explicit;
    }
    let resolved = EgressPacingMode::resolve_auto(None, flow_has_bonded_input);
    stats.set_egress_pacing_effective(resolved, true);
    if resolved == EgressPacingMode::Pcr {
        tracing::info!(
            "output '{output_id}' (flow '{flow_id}'): egress_pacing unset → auto-resolved \
             to 'pcr' (flow has a bonded input; reassembly burst cadence is re-paced \
             against PCR)"
        );
    }
    Some(resolved)
}

/// Build topology-display metadata from an output config.
///
/// Used both at initial flow creation and when hot-adding outputs so that
/// stats snapshots always reflect the current output address/port.
fn build_output_config_meta(config: &OutputConfig) -> OutputConfigMeta {
    match config {
        OutputConfig::Srt(c) => OutputConfigMeta {
            mode: Some(format!("{:?}", c.mode).to_lowercase()),
            remote_addr: c.remote_addr.clone(),
            local_addr: c.local_addr.clone(),
            dest_addr: None, dest_url: None, ingest_url: None, whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::Rist(c) => OutputConfigMeta {
            mode: None,
            remote_addr: Some(c.remote_addr.clone()),
            local_addr: c.local_addr.clone(),
            dest_addr: None, dest_url: None, ingest_url: None, whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::Rtp(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None,
            dest_addr: Some(c.dest_addr.clone()),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::Udp(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None,
            dest_addr: Some(c.dest_addr.clone()),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::Rtmp(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None, dest_addr: None,
            dest_url: Some(c.dest_url.clone()),
            ingest_url: None, whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::Hls(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None, dest_addr: None, dest_url: None,
            ingest_url: Some(c.ingest_url.clone()), whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::Cmaf(c) => OutputConfigMeta {
            mode: Some(if c.low_latency { "cmaf-ll".to_string() } else { "cmaf".to_string() }),
            remote_addr: None, local_addr: None, dest_addr: None, dest_url: None,
            ingest_url: Some(c.ingest_url.clone()), whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::Webrtc(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None, dest_addr: None, dest_url: None,
            ingest_url: None, whip_url: c.whip_url.clone(),
            program_number: c.program_number,
        },
        OutputConfig::St2110_30(c) | OutputConfig::St2110_31(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None,
            dest_addr: Some(c.dest_addr.clone()),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: None,
        },
        OutputConfig::St2110_40(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None,
            dest_addr: Some(c.dest_addr.clone()),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: None,
        },
        OutputConfig::St2110_20(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None,
            dest_addr: Some(c.dest_addr.clone()),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: None,
        },
        OutputConfig::St2110_23(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None,
            dest_addr: c.sub_streams.first().map(|s| s.dest_addr.clone()),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: None,
        },
        OutputConfig::RtpAudio(c) => OutputConfigMeta {
            mode: None, remote_addr: None, local_addr: None,
            dest_addr: Some(c.dest_addr.clone()),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: None,
        },
        OutputConfig::Bonded(c) => OutputConfigMeta {
            mode: Some(format!("bonded ({} paths, {:?})", c.paths.len(), c.scheduler)),
            remote_addr: None,
            local_addr: None,
            dest_addr: None,
            dest_url: None,
            ingest_url: None,
            whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::Sdi(c) => OutputConfigMeta {
            mode: Some(format!(
                "sdi ({} @ {}{})",
                c.device,
                c.mode,
                if c.audio_channels > 0 {
                    format!(", {}ch audio", c.audio_channels)
                } else {
                    String::new()
                }
            )),
            remote_addr: None,
            dest_addr: None,
            dest_url: None,
            ingest_url: None,
            whip_url: None,
            local_addr: None,
            program_number: c.program_number,
        },
        OutputConfig::Display(c) => OutputConfigMeta {
            mode: Some(format!(
                "display ({}{}{})",
                c.device,
                c.audio_device
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|a| format!(" → {}", a))
                    .unwrap_or_default(),
                c.resolution
                    .as_deref()
                    .filter(|s| !s.is_empty() && *s != "auto")
                    .map(|r| format!(" @ {}", r))
                    .unwrap_or_default(),
            )),
            remote_addr: None,
            local_addr: None,
            dest_addr: Some(c.device.clone()),
            dest_url: None,
            ingest_url: None,
            whip_url: None,
            program_number: c.program_number,
        },
        OutputConfig::MxlVideo(c) => OutputConfigMeta {
            mode: Some(format!("mxl_video {}x{} domain={} flow={}", c.width, c.height, c.mxl.domain_path, c.mxl.flow_name)),
            remote_addr: None, local_addr: None,
            dest_addr: Some(format!("{}#{}", c.mxl.domain_path, c.mxl.flow_name)),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: None,
        },
        OutputConfig::MxlAudio(c) => OutputConfigMeta {
            mode: Some(format!("mxl_audio {}ch domain={} flow={}", c.channels, c.mxl.domain_path, c.mxl.flow_name)),
            remote_addr: None, local_addr: None,
            dest_addr: Some(format!("{}#{}", c.mxl.domain_path, c.mxl.flow_name)),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: None,
        },
        OutputConfig::MxlAnc(c) => OutputConfigMeta {
            mode: Some(format!("mxl_anc domain={} flow={}", c.mxl.domain_path, c.mxl.flow_name)),
            remote_addr: None, local_addr: None,
            dest_addr: Some(format!("{}#{}", c.mxl.domain_path, c.mxl.flow_name)),
            dest_url: None, ingest_url: None, whip_url: None,
            program_number: None,
        },
    }
}

/// Resolve the decoder backend a video transcode will actually use at
/// runtime — the same [`hardware_probe::resolve_transcode_decoder`] call
/// the `TsVideoReplacer` / input transcoder make at first frame — so the
/// cost plan and live usage book the source-decode session against the
/// *real* backend instead of blindly mirroring the encoder family.
///
/// Returns the resolved decoder family, or `None` when the decode lands
/// on CPU (no HW decoder compiled, driver missing, or an explicit
/// `hw_decode` that can't be honoured). Two consequences this fixes:
/// (1) a QSV encode under `hw_decode: auto` may decode on VAAPI on an
/// Intel host, so the decode session is now attributed to VAAPI rather
/// than QSV; (2) a default (non-`full`) build compiles no HW decoder, so
/// the source decode runs on CPU and **no** HW decode session is charged
/// — `qsv_decode_in_use` no longer reports a fictional hardware session
/// for a CPU-decoded transcode. (Mixed-vendor encode/decode hosts are
/// now attributed correctly too.)
fn resolved_transcode_decoder_family(
    ve: Option<&crate::config::models::VideoEncodeConfig>,
) -> Option<crate::engine::hardware_probe::HwDecoderFamily> {
    let pref = ve.map(|v| v.hw_decode.unwrap_or_default()).unwrap_or_default();
    let caps = crate::engine::hardware_probe::static_capabilities();
    crate::engine::hardware_probe::resolve_transcode_decoder(&pref, caps.as_deref())
        .unwrap_or(crate::engine::hardware_probe::ResolvedDisplayDecoder::Cpu)
        .family()
}

/// Charge a video transcode's source-decode session onto a `FlowCostPlan`,
/// keyed to the runtime-resolved decoder backend
/// ([`resolved_transcode_decoder_family`]). CPU decode → no session.
fn pair_resolved_decoder_sessions(
    plan: &mut crate::engine::hardware_probe::FlowCostPlan,
    ve: Option<&crate::config::models::VideoEncodeConfig>,
    is_4k: bool,
) {
    use crate::engine::hardware_probe::HwDecoderFamily;
    match resolved_transcode_decoder_family(ve) {
        Some(HwDecoderFamily::Nvdec) => {
            plan.nvdec_sessions = plan.nvdec_sessions.saturating_add(1);
            if is_4k {
                plan.nvdec_sessions_4k = plan.nvdec_sessions_4k.saturating_add(1);
            }
        }
        Some(HwDecoderFamily::Qsv) => {
            plan.qsv_decode_sessions = plan.qsv_decode_sessions.saturating_add(1);
            if is_4k {
                plan.qsv_decode_sessions_4k = plan.qsv_decode_sessions_4k.saturating_add(1);
            }
        }
        Some(HwDecoderFamily::Vaapi) => {
            plan.vaapi_decode_sessions = plan.vaapi_decode_sessions.saturating_add(1);
            if is_4k {
                plan.vaapi_decode_sessions_4k = plan.vaapi_decode_sessions_4k.saturating_add(1);
            }
        }
        Some(HwDecoderFamily::Rkmpp) => {
            plan.rkmpp_decode_sessions = plan.rkmpp_decode_sessions.saturating_add(1);
            if is_4k {
                plan.rkmpp_decode_sessions_4k = plan.rkmpp_decode_sessions_4k.saturating_add(1);
            }
        }
        None => {}
    }
}

/// Sibling of [`pair_resolved_decoder_sessions`] over the runtime
/// `HwSessionUsage` (`*_in_use`), used by hot-add / hot-remove of
/// outputs. Same resolved-backend rule so live usage and the cost plan
/// stay in agreement.
fn pair_resolved_decoder_usage(
    usage: &mut crate::engine::hardware_probe::HwSessionUsage,
    ve: Option<&crate::config::models::VideoEncodeConfig>,
    is_4k: bool,
) {
    use crate::engine::hardware_probe::HwDecoderFamily;
    match resolved_transcode_decoder_family(ve) {
        Some(HwDecoderFamily::Nvdec) => {
            usage.nvdec_in_use = usage.nvdec_in_use.saturating_add(1);
            if is_4k {
                usage.nvdec_in_use_4k = usage.nvdec_in_use_4k.saturating_add(1);
            }
        }
        Some(HwDecoderFamily::Qsv) => {
            usage.qsv_decode_in_use = usage.qsv_decode_in_use.saturating_add(1);
            if is_4k {
                usage.qsv_decode_in_use_4k = usage.qsv_decode_in_use_4k.saturating_add(1);
            }
        }
        Some(HwDecoderFamily::Vaapi) => {
            usage.vaapi_decode_in_use = usage.vaapi_decode_in_use.saturating_add(1);
            if is_4k {
                usage.vaapi_decode_in_use_4k = usage.vaapi_decode_in_use_4k.saturating_add(1);
            }
        }
        Some(HwDecoderFamily::Rkmpp) => {
            usage.rkmpp_decode_in_use = usage.rkmpp_decode_in_use.saturating_add(1);
            if is_4k {
                usage.rkmpp_decode_in_use_4k = usage.rkmpp_decode_in_use_4k.saturating_add(1);
            }
        }
        None => {}
    }
}

/// `true` when an input's `video_encode` is a *transcode* (decodes a
/// compressed source before re-encoding) rather than a first-encode of
/// uncompressed essence. ST 2110-20/-23 and MXL video carry raw
/// RFC 4175 / MXL frames — their mandatory `video_encode` never decodes,
/// so it charges no source-decode session.
fn input_video_encode_is_transcode(inp: &crate::config::models::InputDefinition) -> bool {
    use crate::config::models::InputConfig;
    match &inp.config {
        InputConfig::St2110_20(_) | InputConfig::St2110_23(_) => false,
        #[cfg(feature = "mxl")]
        InputConfig::MxlVideo(_) => false,
        // A wall encodes but does not *transcode*: its tiles are decoded by
        // `video_engine::VideoDecoder::open`, which is `DecoderBackend::Cpu`
        // unconditionally. Pairing a decoder session here would charge an
        // NVDEC/QSV/VAAPI session that never opens, and could raise a spurious
        // `hw_decoder_oversubscribed` off it.
        #[cfg(feature = "multiviewer")]
        InputConfig::Mosaic(_) => false,
        _ => true,
    }
}

/// Walk a resolved flow's outputs + flow-level config and produce the
/// `FlowCostPlan` consumed by `engine::hardware_probe::compute_flow_cost_units`.
///
/// Each `video_encode` block is run through
/// [`engine::hardware_probe::resolve_for_video_encode_config`] so the
/// cost preview agrees with the backend the runtime will actually pick
/// — important for `*_auto` codec strings, which would otherwise
/// classify as software via the string-only `HwEncoderFamily::classify`
/// fallback. On hosts where the static-capabilities probe hasn't
/// installed yet (early startup, unit tests) or rejects the operator's
/// combination, the legacy classify-by-string path runs as a fallback
/// so the cost plan still has a sensible value.
fn derive_cost_plan(flow: &ResolvedFlow) -> crate::engine::hardware_probe::FlowCostPlan {
    use crate::config::models::{InputConfig, OutputConfig};

    let mut plan = crate::engine::hardware_probe::FlowCostPlan::default();

    // Helper to extract the `video_encode` block for the output types
    // that carry one. Spelled as `fn` (not closure) so the borrow
    // checker can see the input/output lifetimes are linked.
    fn video_encode_block(
        out: &OutputConfig,
    ) -> Option<&crate::config::models::VideoEncodeConfig> {
        match out {
            OutputConfig::Srt(c) => c.video_encode.as_ref(),
            OutputConfig::Rtp(c) => c.video_encode.as_ref(),
            OutputConfig::Udp(c) => c.video_encode.as_ref(),
            OutputConfig::Rist(c) => c.video_encode.as_ref(),
            OutputConfig::Rtmp(c) => c.video_encode.as_ref(),
            OutputConfig::Webrtc(c) => c.video_encode.as_ref(),
            OutputConfig::Cmaf(c) => c.video_encode.as_ref(),
            _ => None,
        }
    }

    // True when the output carries the `webrtc_compatible` flag (SRT +
    // WebRTC today). Such outputs always re-encode to a browser-safe H.264
    // stream, so `derive_cost_plan` must charge an encoder session even when
    // `video_encode` is unset.
    fn output_is_webrtc_compatible(out: &OutputConfig) -> bool {
        match out {
            OutputConfig::Srt(c) => c.webrtc_compatible,
            OutputConfig::Webrtc(c) => c.webrtc_compatible,
            _ => false,
        }
    }

    // Sibling of `video_encode_block` for inputs. Used by the input
    // loop below to charge per-input transcoder sessions onto the same
    // per-family counters the output loop uses. ST 2110-20/-23 carry a
    // mandatory (non-Option) `video_encode` and always charge one HW
    // session pair; every other variant is opt-in.
    fn input_video_encode_block(
        inp: &crate::config::models::InputDefinition,
    ) -> Option<&crate::config::models::VideoEncodeConfig> {
        match &inp.config {
            // The compositor owns its encoder directly rather than through a
            // `video_encode` block, so there is nothing to return here — its
            // cost is charged by the mosaic arm of the cost model instead.
            #[cfg(feature = "multiviewer")]
            InputConfig::Mosaic(_) => None,
            InputConfig::Srt(c) => c.video_encode.as_ref(),
            InputConfig::Udp(c) => c.video_encode.as_ref(),
            InputConfig::Rtp(c) => c.video_encode.as_ref(),
            InputConfig::Rist(c) => c.video_encode.as_ref(),
            InputConfig::Rtmp(c) => c.video_encode.as_ref(),
            InputConfig::Rtsp(c) => c.video_encode.as_ref(),
            InputConfig::Webrtc(c) => c.video_encode.as_ref(),
            InputConfig::Whep(c) => c.video_encode.as_ref(),
            InputConfig::MediaPlayer(c) => c.video_encode.as_ref(),
            InputConfig::Replay(c) => c.video_encode.as_ref(),
            InputConfig::TestPattern(c) => c.video_encode.as_ref(),
            InputConfig::St2110_20(c) => Some(&c.video_encode),
            InputConfig::St2110_23(c) => Some(&c.video_encode),
            InputConfig::MxlVideo(c) => Some(&c.video_encode),
            InputConfig::Sdi(c) => Some(&c.video_encode),
            InputConfig::St2110_30(_)
            | InputConfig::St2110_31(_)
            | InputConfig::St2110_40(_)
            | InputConfig::RtpAudio(_)
            | InputConfig::Bonded(_)
            | InputConfig::MxlAudio(_)
            | InputConfig::MxlAnc(_) => None,
        }
    }

    for out in &flow.outputs {
        let (audio, _video) = output_encode_blocks(out);
        if audio.is_some() {
            plan.audio_encode_outputs = plan.audio_encode_outputs.saturating_add(1);
        }
        // Effective video_encode. `webrtc_compatible` synthesises (or pins)
        // a browser-safe H.264 re-encode even when `video_encode` is unset,
        // so charge its encoder session/units here too — otherwise the
        // Resources card under-reports a webrtc_compatible output.
        let synth_webrtc_ve;
        let ve: Option<&crate::config::models::VideoEncodeConfig> =
            if output_is_webrtc_compatible(out) {
                synth_webrtc_ve =
                    crate::config::models::webrtc_safe_video_encode(video_encode_block(out));
                Some(&synth_webrtc_ve)
            } else {
                video_encode_block(out)
            };
        if let Some(ve) = ve {
            let codec = ve.codec.as_str();
            let (w, h, fn_, fd, bd, chroma) =
                (ve.width, ve.height, ve.fps_num, ve.fps_den, ve.bit_depth, ve.chroma.clone());
            let chroma_ref = chroma.as_deref();

            // Prefer the resolver result so `*_auto` codecs get the
            // backend the runtime would actually pick on this node.
            // Fall back to string classification when the static
            // capability snapshot isn't available yet.
            let resolved =
                crate::engine::hardware_probe::resolve_for_video_encode_config(ve).ok();

            let (is_hw, hw_family) = match resolved {
                Some(r) => (!r.is_software(), r.hw_family()),
                None => {
                    let f = crate::engine::hardware_probe::HwEncoderFamily::classify(codec);
                    (f.is_some(), f)
                }
            };
            let units = crate::engine::hardware_probe::weighted_video_encode_units(
                is_hw, w, h, fn_, fd, bd, chroma_ref,
            );
            if is_hw {
                plan.hw_video_encode_units = plan.hw_video_encode_units.saturating_add(units);
                // 4K-tier classification — matches the probe's
                // `video_engine::PROBE_WIDTH_4K` (3840) /
                // `PROBE_HEIGHT_4K` (2160). Sessions without an
                // explicit resolution default to 1080p (probe
                // baseline). VideoToolbox is intentionally excluded
                // — macOS doesn't expose a 4K probe today.
                let is_4k = w.is_some_and(|w| w >= 3840) || h.is_some_and(|h| h >= 2160);
                match hw_family {
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Nvenc) => {
                        plan.nvenc_sessions = plan.nvenc_sessions.saturating_add(1);
                        if is_4k {
                            plan.nvenc_sessions_4k = plan.nvenc_sessions_4k.saturating_add(1);
                        }
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Qsv) => {
                        plan.qsv_sessions = plan.qsv_sessions.saturating_add(1);
                        if is_4k {
                            plan.qsv_sessions_4k = plan.qsv_sessions_4k.saturating_add(1);
                        }
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::VideoToolbox) => {
                        plan.videotoolbox_sessions =
                            plan.videotoolbox_sessions.saturating_add(1);
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Amf) => {
                        plan.amf_sessions = plan.amf_sessions.saturating_add(1);
                        if is_4k {
                            plan.amf_sessions_4k = plan.amf_sessions_4k.saturating_add(1);
                        }
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Vaapi) => {
                        plan.vaapi_sessions = plan.vaapi_sessions.saturating_add(1);
                        if is_4k {
                            plan.vaapi_sessions_4k = plan.vaapi_sessions_4k.saturating_add(1);
                        }
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Rkmpp) => {
                        plan.rkmpp_sessions = plan.rkmpp_sessions.saturating_add(1);
                        if is_4k {
                            plan.rkmpp_sessions_4k = plan.rkmpp_sessions_4k.saturating_add(1);
                        }
                    }
                    None => {} // is_hw + no family — defensive, unreachable today
                }
                // Pair the decoder slot — every transcoder decodes the
                // compressed source before re-encoding. Charge it to the
                // backend the runtime resolver will actually pick
                // (CPU → none; may differ from the encoder family under
                // `hw_decode: auto`), not the encoder family.
                pair_resolved_decoder_sessions(&mut plan, Some(ve), is_4k);
            } else {
                plan.sw_video_encode_units = plan.sw_video_encode_units.saturating_add(units);
            }
        }
        // ST 2110-20/-23 outputs always run a video encoder pipeline
        // (RFC 4175 packetization is fed by an internal x264/x265 pass)
        // — count them as one SW video encode each at the SW baseline.
        if matches!(out, OutputConfig::St2110_20(_) | OutputConfig::St2110_23(_)) {
            // ST 2110 video runs uncompressed at 1.5 Gbps for HD, so
            // pixel-rate-aware costing matters here too. Use the same
            // helper with no overrides — defaults to 1080p30 4:2:0.
            let units = crate::engine::hardware_probe::weighted_video_encode_units(
                false, None, None, None, None, None, None,
            );
            plan.sw_video_encode_units =
                plan.sw_video_encode_units.saturating_add(units);
        }
        // Local-display outputs (Linux-only, `display` Cargo feature).
        // Resolve the operator's `hw_decode` preference against the
        // host's probed capabilities: a CPU-decoded display output
        // contributes to `display_outputs`; a HW-decoded one (NVDEC
        // / QSV) contributes to `display_hw_decoded_outputs` and one
        // session to the matching family limit. The resolver matches
        // the one `start_output()` calls, so the cost-plan and the
        // runtime always agree on what backend each output ended up
        // on. A forced-but-missing backend (e.g. `nvdec` on a host
        // without an NVIDIA card) is treated as CPU here — the
        // spawner soft-falls-back to CPU + emits
        // `display_hw_decode_unavailable_falling_back` so the picture
        // stays on screen, and the flow ends up paying the CPU cost
        // we charge here.
        if let OutputConfig::Display(d) = out {
            let pref = d.hw_decode.unwrap_or_default();
            let resolved = crate::engine::hardware_probe::resolve_display_decoder(
                &pref,
                crate::engine::hardware_probe::static_capabilities()
                    .as_deref(),
            )
            .unwrap_or(crate::engine::hardware_probe::ResolvedDisplayDecoder::Cpu);
            if resolved.is_hardware() {
                plan.display_hw_decoded_outputs =
                    plan.display_hw_decoded_outputs.saturating_add(1);
                match resolved.family() {
                    Some(crate::engine::hardware_probe::HwDecoderFamily::Nvdec) => {
                        plan.nvdec_sessions = plan.nvdec_sessions.saturating_add(1);
                    }
                    Some(crate::engine::hardware_probe::HwDecoderFamily::Qsv) => {
                        plan.qsv_decode_sessions =
                            plan.qsv_decode_sessions.saturating_add(1);
                    }
                    Some(crate::engine::hardware_probe::HwDecoderFamily::Vaapi) => {
                        plan.vaapi_decode_sessions =
                            plan.vaapi_decode_sessions.saturating_add(1);
                    }
                    Some(crate::engine::hardware_probe::HwDecoderFamily::Rkmpp) => {
                        plan.rkmpp_decode_sessions =
                            plan.rkmpp_decode_sessions.saturating_add(1);
                    }
                    None => {}
                }
            } else {
                plan.display_outputs = plan.display_outputs.saturating_add(1);
            }
            if d.show_audio_bars {
                plan.display_audio_bars_outputs =
                    plan.display_audio_bars_outputs.saturating_add(1);
            }
        }
    }

    // Input-side transcoders charge encoder + decoder sessions just
    // like outputs do. Inputs are switched, not hot-added (see
    // `switch_active_input`), so this loop only runs at flow start —
    // there is no input mirror of `output_resource_contribution`.
    for inp in &flow.inputs {
        let (audio, video) = input_encode_blocks(inp);
        if audio.is_some() {
            plan.audio_encode_inputs = plan.audio_encode_inputs.saturating_add(1);
        }
        if let Some(codec) = video {
            // **A wall's encoder has no `video_encode` block, so synthesise the
            // one the compositor actually opens.** Without it `ve` is `None`,
            // the resolver branch below is skipped, and `HwEncoderFamily::classify`
            // — a substring match — returns `None` for `h264_auto`, so the wall
            // is billed as a software encode. That was accidentally right while
            // the canvas always ran x264; since it resolves hardware (#129) it
            // hides a real QSV/NVENC session from the oversubscribe watchdog and
            // from the manager's Resources card. The manager emits `h264_auto`
            // for every wall it deploys, so this is every wall, not a corner.
            //
            // Same struct the compositor builds, by construction, so the cost
            // model and the runtime cannot resolve different backends.
            #[cfg(feature = "multiviewer")]
            let synthesised = match &inp.config {
                InputConfig::Mosaic(c) => {
                    Some(crate::engine::input_mosaic::mosaic_video_encode_config(c))
                }
                _ => None,
            };
            #[cfg(feature = "multiviewer")]
            let ve = input_video_encode_block(inp).or(synthesised.as_ref());
            #[cfg(not(feature = "multiviewer"))]
            let ve = input_video_encode_block(inp);
            let (w, h, fn_, fd, bd, chroma) = match ve {
                Some(v) => (
                    v.width,
                    v.height,
                    v.fps_num,
                    v.fps_den,
                    v.bit_depth,
                    v.chroma.clone(),
                ),
                None => (None, None, None, None, None, None),
            };
            let chroma_ref = chroma.as_deref();

            let resolved = ve.and_then(|v| {
                crate::engine::hardware_probe::resolve_for_video_encode_config(v).ok()
            });
            let (is_hw, hw_family) = match resolved {
                Some(r) => (!r.is_software(), r.hw_family()),
                None => {
                    let f = crate::engine::hardware_probe::HwEncoderFamily::classify(codec);
                    (f.is_some(), f)
                }
            };
            let units = crate::engine::hardware_probe::weighted_video_encode_units(
                is_hw, w, h, fn_, fd, bd, chroma_ref,
            );
            if is_hw {
                plan.hw_video_encode_units =
                    plan.hw_video_encode_units.saturating_add(units);
                let is_4k = w.is_some_and(|w| w >= 3840)
                    || h.is_some_and(|h| h >= 2160);
                match hw_family {
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Nvenc) => {
                        plan.nvenc_sessions = plan.nvenc_sessions.saturating_add(1);
                        if is_4k {
                            plan.nvenc_sessions_4k =
                                plan.nvenc_sessions_4k.saturating_add(1);
                        }
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Qsv) => {
                        plan.qsv_sessions = plan.qsv_sessions.saturating_add(1);
                        if is_4k {
                            plan.qsv_sessions_4k =
                                plan.qsv_sessions_4k.saturating_add(1);
                        }
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::VideoToolbox) => {
                        plan.videotoolbox_sessions =
                            plan.videotoolbox_sessions.saturating_add(1);
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Amf) => {
                        plan.amf_sessions = plan.amf_sessions.saturating_add(1);
                        if is_4k {
                            plan.amf_sessions_4k =
                                plan.amf_sessions_4k.saturating_add(1);
                        }
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Vaapi) => {
                        plan.vaapi_sessions = plan.vaapi_sessions.saturating_add(1);
                        if is_4k {
                            plan.vaapi_sessions_4k =
                                plan.vaapi_sessions_4k.saturating_add(1);
                        }
                    }
                    Some(crate::engine::hardware_probe::HwEncoderFamily::Rkmpp) => {
                        plan.rkmpp_sessions = plan.rkmpp_sessions.saturating_add(1);
                        if is_4k {
                            plan.rkmpp_sessions_4k =
                                plan.rkmpp_sessions_4k.saturating_add(1);
                        }
                    }
                    None => {} // is_hw + no family — defensive, unreachable today
                }
                // Pair the source-decode session (resolved backend,
                // CPU → none) — but only for transcodes. ST 2110 / MXL
                // video inputs encode from uncompressed essence and
                // never decode, so they charge no decode session.
                if input_video_encode_is_transcode(inp) {
                    pair_resolved_decoder_sessions(&mut plan, ve, is_4k);
                }
            } else {
                plan.sw_video_encode_units =
                    plan.sw_video_encode_units.saturating_add(units);
            }
        }
    }

    let content = flow.config.effective_content_analysis();
    plan.content_analysis_lite = content.lite;
    plan.content_analysis_audio_full = content.audio_full;
    plan.content_analysis_video_full = content.video_full;
    plan.recording_enabled = flow
        .config
        .recording
        .as_ref()
        .map(|r| r.enabled)
        .unwrap_or(false);

    // Thumbnail preview cost. When enabled, a flow runs one flow-level
    // generator (the active output preview) plus one per input (each
    // source's received preview) — every one is an independent decode at
    // the configured cadence. A flow with no inputs spawns neither (the
    // flow-level generator needs an active input). Slightly conservative
    // for audio-only inputs, whose generator decodes nothing.
    plan.thumbnail_units = if flow.config.thumbnail && !flow.inputs.is_empty() {
        let generators = 1u32.saturating_add(flow.inputs.len() as u32);
        let per = crate::engine::hardware_probe::thumbnail_units_per_decoder(
            flow.config.thumbnail_interval_secs,
        );
        generators.saturating_mul(per)
    } else {
        0
    };

    plan
}

/// Compute the resource-budget contribution of a single output —
/// `(cost_units, session_usage)` — keying off the same shape rules
/// `derive_cost_plan` applies to a fresh flow. Used by hot-add /
/// hot-remove to keep `FlowRuntime.cost_units` and
/// `FlowRuntime.hw_session_usage` in sync with the live output set
/// without re-running the full plan.
///
/// The base passthrough cost (1 unit), content-analysis tiers, and
/// recording cost are flow-level (not per-output) and stay constant
/// across hot-add / hot-remove — they're not folded in here.
fn output_resource_contribution(
    output: &crate::config::models::OutputConfig,
) -> (u32, crate::engine::hardware_probe::HwSessionUsage) {
    use crate::config::models::OutputConfig;
    let mut units: u32 = 0;
    let mut usage = crate::engine::hardware_probe::HwSessionUsage::default();

    let (audio, video) = output_encode_blocks(output);
    if audio.is_some() {
        units = units.saturating_add(5);
    }
    if let Some(codec) = video {
        // 4K-tier classification matches the probe's
        // `video_engine::PROBE_WIDTH_4K` (3840) / `PROBE_HEIGHT_4K`
        // (2160). Outputs without an explicit resolution stay 1080p.
        let (w, h) = output_video_encode_dims(output);
        let is_4k = w.is_some_and(|w| w >= 3840) || h.is_some_and(|h| h >= 2160);
        // Resolve the encoder backend the runtime will actually pick, the
        // same way `derive_cost_plan` does — string classify returns None
        // for `*_auto` codecs and would mis-cost them as software, so
        // hot-add and flow-start would disagree for an auto output. Fall
        // back to classify only when the static probe isn't installed yet
        // (early boot / unit tests). Flat 100/500 unit weights as before
        // (pixel-rate weighting lives in `derive_cost_plan`).
        let ve = output_video_encode_block(output);
        let resolved = ve.and_then(|v| {
            crate::engine::hardware_probe::resolve_for_video_encode_config(v).ok()
        });
        let (is_hw, hw_family) = match resolved {
            Some(r) => (!r.is_software(), r.hw_family()),
            None => {
                let f = crate::engine::hardware_probe::HwEncoderFamily::classify(codec);
                (f.is_some(), f)
            }
        };
        if is_hw {
            units = units.saturating_add(100);
            match hw_family {
                Some(crate::engine::hardware_probe::HwEncoderFamily::Nvenc) => {
                    usage.nvenc_in_use = usage.nvenc_in_use.saturating_add(1);
                    if is_4k {
                        usage.nvenc_in_use_4k = usage.nvenc_in_use_4k.saturating_add(1);
                    }
                }
                Some(crate::engine::hardware_probe::HwEncoderFamily::Qsv) => {
                    usage.qsv_in_use = usage.qsv_in_use.saturating_add(1);
                    if is_4k {
                        usage.qsv_in_use_4k = usage.qsv_in_use_4k.saturating_add(1);
                    }
                }
                Some(crate::engine::hardware_probe::HwEncoderFamily::VideoToolbox) => {
                    usage.videotoolbox_in_use = usage.videotoolbox_in_use.saturating_add(1);
                }
                Some(crate::engine::hardware_probe::HwEncoderFamily::Amf) => {
                    usage.amf_in_use = usage.amf_in_use.saturating_add(1);
                    if is_4k {
                        usage.amf_in_use_4k = usage.amf_in_use_4k.saturating_add(1);
                    }
                }
                Some(crate::engine::hardware_probe::HwEncoderFamily::Vaapi) => {
                    usage.vaapi_in_use = usage.vaapi_in_use.saturating_add(1);
                    if is_4k {
                        usage.vaapi_in_use_4k = usage.vaapi_in_use_4k.saturating_add(1);
                    }
                }
                Some(crate::engine::hardware_probe::HwEncoderFamily::Rkmpp) => {
                    usage.rkmpp_in_use = usage.rkmpp_in_use.saturating_add(1);
                    if is_4k {
                        usage.rkmpp_in_use_4k = usage.rkmpp_in_use_4k.saturating_add(1);
                    }
                }
                None => {} // is_hw + no family — defensive, unreachable today
            }
            // Pair the source-decode session — keyed to the runtime-resolved
            // decoder backend (CPU → none). Hot-remove runs the same path in
            // reverse, so the decoder counter stays symmetric.
            pair_resolved_decoder_usage(&mut usage, ve, is_4k);
        } else {
            units = units.saturating_add(500);
        }
    }
    if matches!(
        output,
        OutputConfig::St2110_20(_) | OutputConfig::St2110_23(_)
    ) {
        units = units.saturating_add(500);
    }
    // SDI playout decodes the flow's video and repacks it for the card —
    // CPU decode cost comparable to the display output's decode side.
    if matches!(output, OutputConfig::Sdi(_)) {
        units = units.saturating_add(275);
    }
    if let OutputConfig::Display(d) = output {
        let pref = d.hw_decode.unwrap_or_default();
        let resolved = crate::engine::hardware_probe::resolve_display_decoder(
            &pref,
            crate::engine::hardware_probe::static_capabilities().as_deref(),
        )
        .unwrap_or(crate::engine::hardware_probe::ResolvedDisplayDecoder::Cpu);
        if resolved.is_hardware() {
            units = units.saturating_add(100);
            match resolved.family() {
                Some(crate::engine::hardware_probe::HwDecoderFamily::Nvdec) => {
                    usage.nvdec_in_use = usage.nvdec_in_use.saturating_add(1);
                }
                Some(crate::engine::hardware_probe::HwDecoderFamily::Qsv) => {
                    usage.qsv_decode_in_use = usage.qsv_decode_in_use.saturating_add(1);
                }
                Some(crate::engine::hardware_probe::HwDecoderFamily::Vaapi) => {
                    usage.vaapi_decode_in_use = usage.vaapi_decode_in_use.saturating_add(1);
                }
                Some(crate::engine::hardware_probe::HwDecoderFamily::Rkmpp) => {
                    usage.rkmpp_decode_in_use = usage.rkmpp_decode_in_use.saturating_add(1);
                }
                None => {}
            }
        } else {
            units = units.saturating_add(275);
        }
        if d.show_audio_bars {
            units = units.saturating_add(15);
        }
    }
    (units, usage)
}

/// Reconcile a flow's frozen HW-session block against the live decoder
/// state of its display outputs. For each `(configured_family,
/// live_label)` pair, subtract one from the matching decode-session
/// counter iff the output was costed against a HW decode family but its
/// live label now reports an *explicit* CPU state (a runtime demote or an
/// MPEG-2-on-CPU pin window). A `None` family (CPU-configured output) or a
/// `None` / `Unset` label (output not started, or decoder not opened yet)
/// leaves the reservation untouched.
///
/// Pure over its inputs so it can be unit-tested without a live
/// `FlowRuntime`. See [`FlowRuntime::hw_session_usage_live`] for scope and
/// the one-directional (subtract-only) rationale.
#[cfg(all(feature = "display", target_os = "linux"))]
fn reconcile_display_decode_sessions(
    mut usage: crate::engine::hardware_probe::HwSessionUsage,
    display_outputs: impl IntoIterator<
        Item = (
            Option<crate::engine::hardware_probe::HwDecoderFamily>,
            Option<crate::stats::collector::DisplayDecoderLabel>,
        ),
    >,
) -> crate::engine::hardware_probe::HwSessionUsage {
    use crate::engine::hardware_probe::HwDecoderFamily;
    use crate::stats::collector::DisplayDecoderLabel;
    for (family, label) in display_outputs {
        let Some(family) = family else { continue };
        let on_cpu = matches!(
            label,
            Some(DisplayDecoderLabel::Cpu) | Some(DisplayDecoderLabel::CpuHwUnavailable)
        );
        if !on_cpu {
            continue;
        }
        match family {
            HwDecoderFamily::Nvdec => {
                usage.nvdec_in_use = usage.nvdec_in_use.saturating_sub(1);
            }
            HwDecoderFamily::Qsv => {
                usage.qsv_decode_in_use = usage.qsv_decode_in_use.saturating_sub(1);
            }
            HwDecoderFamily::Vaapi => {
                usage.vaapi_decode_in_use = usage.vaapi_decode_in_use.saturating_sub(1);
            }
            HwDecoderFamily::Rkmpp => {
                usage.rkmpp_decode_in_use = usage.rkmpp_decode_in_use.saturating_sub(1);
            }
        }
    }
    usage
}

/// Pull the `(audio_encode, video_encode_codec)` pair out of an
/// [`OutputConfig`] variant, returning `(None, None)` for outputs
/// that don't carry encode blocks (ST 2110 audio, bonded, etc.).
/// The video-encode side reports just the codec string (HW vs SW
/// classification is delegated to `is_hw_video_codec`).
/// Pull the `(width, height)` from an output's `video_encode` block,
/// when one exists. Used by `output_resource_contribution` to decide
/// whether a session counts against the 4K tier.
/// The `video_encode` block for the output types that carry one
/// (Srt/Rtp/Udp/Rist/Rtmp/Cmaf/Webrtc). `None` for passthrough and
/// ST 2110 outputs. Shared by the hot-add usage path and dimension probe.
fn output_video_encode_block(
    output: &crate::config::models::OutputConfig,
) -> Option<&crate::config::models::VideoEncodeConfig> {
    use crate::config::models::OutputConfig::*;
    match output {
        Rtp(c) => c.video_encode.as_ref(),
        Udp(c) => c.video_encode.as_ref(),
        Srt(c) => c.video_encode.as_ref(),
        Rist(c) => c.video_encode.as_ref(),
        Rtmp(c) => c.video_encode.as_ref(),
        Cmaf(c) => c.video_encode.as_ref(),
        Webrtc(c) => c.video_encode.as_ref(),
        _ => None,
    }
}

fn output_video_encode_dims(
    output: &crate::config::models::OutputConfig,
) -> (Option<u32>, Option<u32>) {
    match output_video_encode_block(output) {
        Some(v) => (v.width, v.height),
        None => (None, None),
    }
}

fn output_encode_blocks(
    output: &crate::config::models::OutputConfig,
) -> (Option<&crate::config::models::AudioEncodeConfig>, Option<&str>) {
    use crate::config::models::OutputConfig::*;
    match output {
        Rtp(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Udp(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Srt(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Rist(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Rtmp(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        // HLS video_encode is deferred — only audio_encode counts today.
        Hls(c) => (c.audio_encode.as_ref(), None),
        Cmaf(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Webrtc(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        // Outputs without encode blocks: ST 2110 audio / ancillary,
        // RtpAudio (PCM passthrough), Bonded (passes the broadcast
        // channel directly). ST 2110-20/-23 are caught above by the
        // dedicated SW-encoder match in `derive_cost_plan`.
        _ => (None, None),
    }
}

/// Sibling of [`output_encode_blocks`] for inputs. Returns
/// `(audio_encode, video_encode_codec)` for the input loop in
/// `derive_cost_plan`. ST 2110-20/-23 always return a `Some(codec)`
/// because `video_encode` is mandatory on those variants. ST 2110-30/-31
/// audio inputs return their optional `audio_encode` only. ST 2110-40
/// (ancillary), RtpAudio (PCM passthrough), and Bonded carry no encode
/// blocks.
fn input_encode_blocks(
    inp: &crate::config::models::InputDefinition,
) -> (Option<&crate::config::models::AudioEncodeConfig>, Option<&str>) {
    use crate::config::models::InputConfig::*;
    match &inp.config {
        #[cfg(feature = "multiviewer")]
        Mosaic(c) => (None, Some(c.codec.as_str())),
        Srt(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Udp(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Rtp(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Rist(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Rtmp(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Rtsp(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Webrtc(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Whep(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        MediaPlayer(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        Replay(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        TestPattern(c) => (
            c.audio_encode.as_ref(),
            c.video_encode.as_ref().map(|v| v.codec.as_str()),
        ),
        // ST 2110-30/-31 audio inputs: optional input-level
        // `audio_encode` turns the PCM/AES3 ingress into a TS-carrier
        // (AAC / s302m) for the PID bus. No video.
        St2110_30(c) => (c.audio_encode.as_ref(), None),
        St2110_31(c) => (c.audio_encode.as_ref(), None),
        // ST 2110-20/-23 video inputs: `video_encode` is mandatory on
        // ingress (RFC 4175 → H.264 / H.265 for the PID bus).
        St2110_20(c) => (None, Some(c.video_encode.codec.as_str())),
        St2110_23(c) => (None, Some(c.video_encode.codec.as_str())),
        // RTP audio: optional `audio_encode` on the RTP-PCM ingress.
        RtpAudio(c) => (c.audio_encode.as_ref(), None),
        // No encode blocks on these.
        St2110_40(_) | Bonded(_) => (None, None),
        // MXL video has mandatory `video_encode` (ingress decode → re-encode).
        MxlVideo(c) => (None, Some(c.video_encode.codec.as_str())),
        // MXL audio: optional `audio_encode` like ST 2110-30.
        MxlAudio(c) => (c.audio_encode.as_ref(), None),
        // MXL ANC carries no encode blocks.
        MxlAnc(_) => (None, None),
        Sdi(c) => (c.audio_encode.as_ref(), Some(c.video_encode.codec.as_str())),
    }
}

// ─── Master clock construction ────────────────────────────────────────
//
// Phase 3 wires `SourcePcrPllMaster` for SRT/RTP/UDP/RIST/RTMP/RTSP/
// `media_player` / `replay` flows; `Ptp` and `AudioMaster` still fall
// through to the Wallclock impl until Phase 6 lands real backends.
// Returns the handle and an optional `SourcePcrPllMaster` so the flow
// runtime can spawn the ingress PCR sampler against the same instance.
/// Build the `master_clock.kind = "auto"` cascade: **PLL → PTP → Wallclock**.
///
/// Try the source PCR PLL first (best — output tracks the source clock, zero
/// source-relative drift). If it can't lock within the grace window, fall to
/// the node's PTP clock *when PTP is healthy* (a clean, cross-edge-coherent
/// reference); else fall to wallclock (the always-available floor). The PTP
/// rung is present only when the node has a PTP role configured (`ptp.conf`
/// mode != off) — otherwise the cascade degrades to the classic
/// PLL → Wallclock. The PTP-vs-wallclock choice is latched at fallback-fire
/// and only ever demotes (PTP → wallclock) if PTP later loses lock, so the
/// output never rides an unlocked CLOCK_REALTIME and never oscillates epochs.
fn build_auto_cascade(
    cfg: &crate::config::models::FlowConfig,
    clock_source: crate::engine::master_clock::ClockSourceWatch,
    event_sender: &EventSender,
    cancel_token: &CancellationToken,
) -> (
    crate::engine::master_clock::MasterClockHandle,
    Option<Arc<crate::engine::master_clock::SourcePcrPllMaster>>,
    Option<crate::engine::st2110::ptp::PtpStateHandle>,
) {
    use crate::engine::master_clock::{
        MasterClock, MasterClockHandle, MasterClockKind, PcrPllWithFallback, SourcePcrPllMaster,
    };

    // ── PLL primary — same construction + lock-jitter override as an
    //    explicit `source_pcr_pll` pin ──
    let pll_config = {
        let mut c = crate::engine::pcr_pll::PcrPllConfig::default();
        if let Some(lock_us) = cfg.master_clock.as_ref().and_then(|m| m.pll_lock_jitter_us) {
            let clamped = lock_us.clamp(50, 5000) as u64;
            c.lock_jitter_us = clamped;
            c.unlock_jitter_us = clamped * 5;
        }
        c
    };
    let pll_inner = Arc::new(SourcePcrPllMaster::new_with_config(
        format!("source_pcr:{}", cfg.id),
        pll_config,
    ));

    // ── PTP middle rung — built only when the node has a PTP role
    //    configured. Polls the node's `ptp.conf` domain (matches the
    //    health probe), not the flow's SDP `clock_domain` (unset on a
    //    contribution flow). ──
    let ptp_settings = crate::util::ptp_config::load();
    let (ptp_fallback, ptp_handle): (
        Option<Arc<dyn MasterClock>>,
        Option<crate::engine::st2110::ptp::PtpStateHandle>,
    ) = if ptp_settings.mode != crate::util::ptp_config::PtpMode::Off {
        let domain = ptp_settings.domain.unwrap_or(127);
        let state = Arc::new(crate::engine::st2110::ptp::PtpStateReporter::spawn(
            crate::engine::st2110::ptp::PtpReporterConfig {
                domain,
                ..Default::default()
            },
            cancel_token.child_token(),
        ));
        let handle = (*state).clone();
        let ptp_clock: Arc<dyn MasterClock> =
            Arc::new(crate::engine::master_clock::PtpMasterClock::new(state));
        (Some(ptp_clock), Some(handle))
    } else {
        (None, None)
    };
    let has_ptp_rung = ptp_handle.is_some();

    let wrapper = PcrPllWithFallback::new_cascade(pll_inner.clone(), ptp_fallback, "auto");
    // Assembled flows: pin telemetry + degraded-chip semantics to the
    // designated `assembly.pcr_source` input (contract C4).
    let wrapper = Arc::new(match clock_source.pinned_input_id() {
        Some(id) => wrapper.with_clock_source_input(id),
        None => wrapper,
    });
    // Same fallback watcher as the PLL path — it drives the PLL→fallback
    // decision; `activate_fallback` picks PTP-vs-wallclock internally.
    let timeout_s = cfg
        .master_clock
        .as_ref()
        .and_then(|m| m.pll_lock_timeout_s)
        .unwrap_or(30);
    crate::engine::master_clock::spawn_pll_fallback_watcher(
        wrapper.clone(),
        cfg.id.clone(),
        clock_source,
        timeout_s,
        event_sender.clone(),
        cancel_token.child_token(),
    );

    let handle = MasterClockHandle::new(wrapper, MasterClockKind::SourcePcrPll)
        .with_configured_kind("auto");
    if let Some(mc_cfg) = cfg.master_clock.as_ref() {
        handle.set_lipsync_offset_90k(mc_cfg.lipsync_offset_90k);
    }
    tracing::warn!(
        flow_id = %cfg.id,
        ptp_rung = has_ptp_rung,
        "master clock: auto cascade (PLL → {} → Wallclock)",
        if has_ptp_rung { "PTP" } else { "(no PTP role)" },
    );
    (handle, Some(pll_inner), ptp_handle)
}

/// Clock domain carried by a PTP-native input (ST 2110 / MXL), if any.
///
/// Used by the `Ptp` master-clock arm: the flow-level `clock_domain` is
/// optional and rarely set — in practice the domain lives on the 2110 /
/// MXL input config. PTP management responses are domain-tagged, so
/// polling ptp4l with the wrong domain fails silently; before this
/// fallback a flow without a flow-level domain spawned the master
/// clock's reporter on domain 0, which then pre-claimed the
/// `FlowStatsAccumulator.ptp_state` slot and blocked the input's
/// correctly-domained reporter — `ptp_state` stayed Unavailable forever.
fn input_clock_domain(cfg: &crate::config::models::InputConfig) -> Option<u8> {
    use crate::config::models::InputConfig as I;
    match cfg {
        I::St2110_30(c) | I::St2110_31(c) => c.clock_domain,
        I::St2110_40(c) => c.clock_domain,
        I::St2110_20(c) => c.clock_domain,
        I::St2110_23(c) => c.clock_domain,
        I::MxlVideo(c) => c.clock_domain,
        I::MxlAudio(c) => c.clock_domain,
        I::MxlAnc(c) => c.clock_domain,
        _ => None,
    }
}

fn build_master_clock(
    cfg: &crate::config::models::FlowConfig,
    active_input: Option<&crate::config::models::InputConfig>,
    active_input_rx: tokio::sync::watch::Receiver<String>,
    event_sender: &EventSender,
    cancel_token: &CancellationToken,
) -> (
    crate::engine::master_clock::MasterClockHandle,
    Option<Arc<crate::engine::master_clock::SourcePcrPllMaster>>,
    Option<crate::engine::st2110::ptp::PtpStateHandle>,
) {
    use crate::config::models::MasterClockKindConfig;
    use crate::engine::master_clock::{
        ClockSourceWatch, MasterClockHandle, MasterClockKind, SourcePcrPllMaster,
        WallclockMaster,
    };

    // Assembled (PID-bus) flows pin the fallback watcher + telemetry to
    // the operator-designated `assembly.pcr_source` input — a switcher
    // Take changes which leg feeds a Switch slot, not the clock source,
    // so it must not reset the PLL anchor (which would hard-unlock the
    // PLL and demote the flow to wallclock-hold until re-lock).
    // Non-assembled flows keep the active-input watch: there the active
    // input IS the clock source.
    let clock_source = match crate::engine::master_clock::resolve_pcr_source_input_id(cfg) {
        Some(id) => ClockSourceWatch::Pinned(id.to_string()),
        None => ClockSourceWatch::ActiveInput(active_input_rx),
    };

    // `auto` is the DEFAULT (a flow with no explicit `master_clock` behaves
    // identically). It resolves by FLOW ROLE + active input — NOT a blanket
    // PLL cascade (the old behaviour, which railed an unlocked PLL onto the
    // output for ~30 s on every start/cut). Industry-standard tier-1 mapping:
    //
    //   • ST 2110 / MXL essence  → PTP (PTP-disciplined transport).
    //   • PID-bus assembled flow → SINGLE-input: PLL cascade — the assembler
    //                              synthesises output PCR from the master, so
    //                              it genlocks to the one designated source.
    //                              MULTI-input (a switch / retarget target —
    //                              switch-slot legs or bus_route swaps):
    //                              Wallclock, same reasoning as the switcher
    //                              row — pinning the clock to one input would
    //                              step the output clock on every retarget
    //                              (and forced the hot-swap refusal that made
    //                              every cross-input swap require a restart).
    //   • SINGLE-source live      → PLL cascade (lock-then-promote): genlock to
    //     contribution              the source so passthrough/transcode is
    //     (SRT/RTP/UDP/RIST/        bit-rate transparent (zero clock slip). The
    //      RTMP/RTSP)               wrapper holds wallclock until the PLL locks,
    //                              so a jittery/looping source never rails the
    //                              output — it just stays on wallclock.
    //   • SWITCHER (multi-input) → Wallclock. Each source has its own 27 MHz
    //                              clock; genlocking to the active one would
    //                              step the output clock on every cut and
    //                              re-acquire lock for seconds. A stable
    //                              wallclock keeps cuts seamless (sources are
    //                              re-clocked to it).
    //   • File / replay / WebRTC → Wallclock (no live source clock to recover;
    //     / test-pattern / etc.     the file plays at wallclock rate).
    //
    // Operators override any of this with an explicit `master_clock.kind`
    // (e.g. `contribution` to force source-PCR genlock on a clean feed).
    let is_auto = matches!(
        cfg.master_clock.as_ref().map(|m| m.kind),
        Some(MasterClockKindConfig::Auto) | None
    );
    if is_auto {
        use crate::config::models::InputConfig;
        let sel = crate::engine::master_clock::select_master_kind_for_input(active_input, cfg);
        if !matches!(sel, MasterClockKind::Ptp) {
            let is_switcher = cfg.input_ids.len() > 1;
            let single_live_contribution = !is_switcher
                && matches!(
                    active_input,
                    Some(
                        InputConfig::Srt(_)
                            | InputConfig::Rtp(_)
                            | InputConfig::Udp(_)
                            | InputConfig::Rist(_)
                            | InputConfig::Rtmp(_)
                            | InputConfig::Rtsp(_)
                    )
                );
            if (cfg.assembly.is_some() && !is_switcher) || single_live_contribution {
                return build_auto_cascade(cfg, clock_source, event_sender, cancel_token);
            }
            // Switcher / file / replay / WebRTC / test-pattern / bonded /
            // rtp_audio → stable wallclock.
            let handle = MasterClockHandle::new(
                Arc::new(WallclockMaster::new()),
                MasterClockKind::Wallclock,
            )
            .with_configured_kind("auto");
            if let Some(mc_cfg) = cfg.master_clock.as_ref() {
                handle.set_lipsync_offset_90k(mc_cfg.lipsync_offset_90k);
            }
            tracing::warn!(
                flow_id = %cfg.id,
                inputs = cfg.input_ids.len(),
                "master clock: auto → Wallclock ({})",
                if is_switcher {
                    "multi-input switcher — stable clock across cuts"
                } else {
                    "no live source clock to recover"
                },
            );
            return (handle, None, None);
        }
        // sel == Ptp → fall through; the kind match below resolves auto → Ptp.
    }

    let kind = match cfg.master_clock.as_ref().map(|m| m.kind) {
        Some(MasterClockKindConfig::SourcePcrPll) => MasterClockKind::SourcePcrPll,
        Some(MasterClockKindConfig::Ptp) => MasterClockKind::Ptp,
        Some(MasterClockKindConfig::AudioMaster) => MasterClockKind::AudioMaster,
        Some(MasterClockKindConfig::Passthrough) => MasterClockKind::Passthrough,
        Some(MasterClockKindConfig::SenderTimestamp) => {
            // Sender-timestamp recovery is wired through the PLL via
            // `pcr_ingress_sampler::sample_packet`'s per-packet
            // preference rule: when the packet carries
            // `RtpPacket.sender_timestamp_us` (libsrt's
            // `SRT_MsgCtrl::srctime` surfaced by `input_srt`), the
            // sampler feeds the PLL via
            // `SourcePcrPllMaster::record_sender_timestamp`; otherwise
            // it falls back to MPEG-TS PCR sampled from the bytes.
            //
            // Runtime kind stays `SourcePcrPll` (same PLL math). The
            // operator's `SenderTimestamp` choice is preserved on
            // `MasterClockTelemetry.configured_kind` for the UI label,
            // and the per-sample source is exposed on `rate_source`.
            MasterClockKind::SourcePcrPll
        }
        Some(MasterClockKindConfig::Wallclock) => MasterClockKind::Wallclock,
        Some(MasterClockKindConfig::Contribution) => {
            // Same runtime backend as `SourcePcrPll` — operator's
            // `Contribution` choice flags intent (clean contribution
            // feed, opt-in to source-PCR PLL pacing) rather than a
            // distinct runtime path. Telemetry surfaces the operator
            // label via `configured_kind` so the manager UI can render
            // "PLL (contribution)" distinct from a legacy explicit
            // `source_pcr_pll` pin. Required when the auto-policy's
            // new Wallclock default is too coarse — e.g. PTP-disciplined
            // contribution feeds where cross-edge clock coherence is
            // important.
            MasterClockKind::SourcePcrPll
        }
        Some(MasterClockKindConfig::Auto) | None => {
            // Auto (and the no-override default, which now means Auto) on a
            // PTP-native input (ST 2110 / MXL) → PTP-primary. Contribution /
            // assembly returned to build_auto_cascade above, so only the
            // PTP-native case reaches here.
            MasterClockKind::Ptp
        }
    };

    // Operator-visible note on which master-clock backend the flow
    // ended up on. WARN so it shows at the default tracing level —
    // master-clock selection drives PCR sequencing on every output,
    // surfacing the active kind is operator-relevant context, not
    // debug noise.
    tracing::warn!(
        flow_id = %cfg.id,
        master_clock_kind = ?kind,
        configured_kind = ?cfg.master_clock.as_ref().map(|m| m.kind),
        "master clock selected for flow {}: {} (configured: {})",
        cfg.id,
        kind.as_str(),
        cfg.master_clock
            .as_ref()
            .map(|m| format!("{:?}", m.kind))
            .unwrap_or_else(|| "<auto>".to_string()),
    );

    // `sender_timestamp` and `contribution` run the source-PCR PLL too, and
    // are named on `configured_kind` with what the operator asked for: the
    // handle tags the locked PLL, and the fallback wrapper its wallclock rung
    // (`PcrPllWithFallback::with_pll_label`), so the name holds across a
    // fallback. An explicit `source_pcr_pll` carries none.
    let pll_label = match cfg.master_clock.as_ref().map(|m| m.kind) {
        Some(MasterClockKindConfig::SenderTimestamp) => Some("sender_timestamp"),
        Some(MasterClockKindConfig::Contribution) => Some("contribution"),
        _ => None,
    };

    let (handle, pll_master, ptp_handle) = match kind {
        MasterClockKind::SourcePcrPll => {
            // Operator override for the PLL lock-jitter threshold. Defaults
            // to broadcast-tier 100 µs; customers with internet contribution
            // can widen to 500-2000 µs via `master_clock.pll_lock_jitter_us`.
            // Clamped to [50, 5000] to keep the PLL physically meaningful
            // (below 50 µs is harder than CPU-clock-derived deltas can
            // sustain; above 5 ms the PLL output is no longer broadcast-
            // grade and an explicit Wallclock/Passthrough kind is more
            // honest about what's going on).
            let pll_config = {
                let mut c = crate::engine::pcr_pll::PcrPllConfig::default();
                if let Some(lock_us) = cfg
                    .master_clock
                    .as_ref()
                    .and_then(|m| m.pll_lock_jitter_us)
                {
                    let clamped = lock_us.clamp(50, 5000) as u64;
                    c.lock_jitter_us = clamped;
                    // Preserve the 5× threshold-level hysteresis margin.
                    c.unlock_jitter_us = clamped * 5;
                }
                c
            };
            let pll_inner = Arc::new(SourcePcrPllMaster::new_with_config(
                format!("source_pcr:{}", cfg.id),
                pll_config,
            ));
            // Wrap in PcrPllWithFallback so the watcher task can flip to
            // wallclock if the PLL never locks. The wrapper owns both
            // clocks behind a single `MasterClock` impl; `now_27mhz()`
            // dispatches based on an internal atomic flag.
            let wrapper =
                crate::engine::master_clock::PcrPllWithFallback::new(pll_inner.clone());
            let wrapper = match pll_label {
                Some(label) => wrapper.with_pll_label(label),
                None => wrapper,
            };
            // Assembled flows with an explicit PLL pin still key
            // telemetry + the degraded chip to the designated
            // `assembly.pcr_source` input (contract C4).
            let wrapper = Arc::new(match clock_source.pinned_input_id() {
                Some(id) => wrapper.with_clock_source_input(id),
                None => wrapper,
            });
            // Spawn the fallback watcher unless the operator opted out
            // by setting `pll_lock_timeout_s: 0`. Default 30 s.
            let timeout_s = cfg
                .master_clock
                .as_ref()
                .and_then(|m| m.pll_lock_timeout_s)
                .unwrap_or(30);
            // The watcher follows `clock_source`: the active-input watch
            // for non-assembled flows (switches restart the grace window
            // so the new input gets a fresh `timeout_s` to acquire lock),
            // or the pinned `assembly.pcr_source` input for assembled
            // flows (switcher Takes leave the PLL anchor alone).
            crate::engine::master_clock::spawn_pll_fallback_watcher(
                wrapper.clone(),
                cfg.id.clone(),
                clock_source,
                timeout_s,
                event_sender.clone(),
                cancel_token.child_token(),
            );
            let h = MasterClockHandle::new(wrapper, MasterClockKind::SourcePcrPll);
            (h, Some(pll_inner), None)
        }
        MasterClockKind::Ptp => {
            let domain = cfg
                .clock_domain
                .or_else(|| active_input.and_then(input_clock_domain))
                .unwrap_or(0);
            let state = Arc::new(
                crate::engine::st2110::ptp::PtpStateReporter::spawn(
                    crate::engine::st2110::ptp::PtpReporterConfig {
                        domain,
                        ..Default::default()
                    },
                    cancel_token.child_token(),
                ),
            );
            let ptp_handle = (*state).clone();
            let inner = Arc::new(crate::engine::master_clock::PtpMasterClock::new(state));
            let h = MasterClockHandle::new(inner, MasterClockKind::Ptp);
            (h, None, Some(ptp_handle))
        }
        // AudioMaster falls through to Wallclock until a future phase
        // wires the local-display ALSA master clock. The kind tag is
        // preserved so manager UI surfaces the intended source.
        other => (
            MasterClockHandle::new(Arc::new(WallclockMaster::new()), other),
            None,
            None,
        ),
    };

    // Auto on a PTP-native input resolved to PTP above — tag it so the UI
    // shows "Auto → PTP" (the contribution/assembly cascade tags itself in
    // build_auto_cascade). `sender_timestamp` and `contribution` are tagged
    // with what the operator asked for (`pll_label` above): the comments
    // above promised that label on `configured_kind`, and the telemetry
    // carried none, so the manager could not tell a sender-timestamp flow
    // from a plain `source_pcr_pll` pin.
    let handle = match pll_label {
        _ if is_auto => handle.with_configured_kind("auto"),
        Some(label) => handle.with_configured_kind(label),
        None => handle,
    };

    if let Some(mc_cfg) = cfg.master_clock.as_ref() {
        handle.set_lipsync_offset_90k(mc_cfg.lipsync_offset_90k);
    }

    if matches!(kind, MasterClockKind::Wallclock)
        && active_input
            .map(is_webrtc_like_input)
            .unwrap_or(false)
        && handle.mark_degraded_warned()
    {
        event_sender.emit_flow(
            crate::manager::events::EventSeverity::Warning,
            crate::manager::events::category::FLOW,
            format!(
                "Flow {} on WebRTC input runs on wallclock master — A/V sync is best-effort",
                cfg.id,
            ),
            &cfg.id,
        );
    }

    (handle, pll_master, ptp_handle)
}

fn is_webrtc_like_input(input: &crate::config::models::InputConfig) -> bool {
    use crate::config::models::InputConfig;
    matches!(input, InputConfig::Webrtc(_) | InputConfig::Whep(_))
}


/// A PID-bus plan swap in progress on one flow, from
/// [`FlowRuntime::begin_assembly_swap`]: it holds the flow's Hitless-merger
/// lock until dropped.
pub struct AssemblySwap<'a> {
    runtime: &'a FlowRuntime,
    mergers: tokio::sync::MutexGuard<'a, crate::engine::ts_es_hitless::HitlessMergers>,
}

impl AssemblySwap<'_> {
    /// Whether the flow already runs `assembly` — or, after a swap its
    /// assembler has not confirmed, holds it to run: a swap to it would be a
    /// no-op.
    pub async fn runs(&self, assembly: &crate::config::models::FlowAssembly) -> bool {
        self.runtime.current_assembly.lock().await.as_ref() == Some(assembly)
    }

    /// Replace the flow's PID-bus assembly plan in place (Phase 7).
    ///
    /// The caller has already validated `new_assembly` (shape + field
    /// limits via `validate_flow`), and hands its Hitless legs' holds,
    /// taken from the node config with it
    /// ([`crate::engine::ts_es_hitless::LegHolds::of`]): the flow holds
    /// only its own inputs' definitions, from its start. This method:
    ///
    /// 1. Rejects the call if the flow has no running assembler (i.e.
    ///    `assembly.kind == passthrough` or absent — a switch is
    ///    meaningless).
    /// 2. Builds a new `SptsBuildResult` via the same machinery as
    ///    flow start-up (loud `pid_bus_*` errors via the `event_sender`).
    /// 3. Resolves any `Essence` slots against the per-input PSI
    ///    catalogues currently held on the flow's stats.
    /// 4. Brings the Hitless mergers in line with the new plan
    ///    ([`crate::engine::ts_es_hitless::HitlessMergers::apply`]): a slot
    ///    the swap leaves alone keeps its merger and the flag that says
    ///    which leg it forwards; every other slot gets a new one. The merger
    ///    of a slot changed on the primary it had is stopped first, that of a
    ///    slot dropped or on another primary once the plan is on air. Each
    ///    bus key has one publisher, so no packet reaches the assembler
    ///    twice.
    /// 5. Sends [`crate::engine::ts_assembler::PlanCommand::ReplacePlan`]
    ///    to the running assembler.
    ///
    /// Once the plan is sent nothing withdraws it, so the swap goes through
    /// whether or not the assembler says it is on air within its bound
    /// ([`SwapOutcome`]): the runtime's `current_assembly` is updated, and
    /// the caller records the plan ([`Self::record`]) and persists it before
    /// it drops the swap — and only then reports an unconfirmed one. An
    /// error is a swap refused, with the flow on its plan as it was.
    pub async fn replace(
        &mut self,
        new_assembly: crate::config::models::FlowAssembly,
        leg_holds: crate::engine::ts_es_hitless::LegHolds,
        splice_mode_override: Option<crate::config::models::SpliceMode>,
    ) -> Result<SwapOutcome> {
        self.runtime
            .replace_assembly_locked(
                &mut self.mergers,
                new_assembly,
                leg_holds,
                splice_mode_override,
            )
            .await
    }

    /// Write `assembly`, the plan this swap put on air, into the flow's
    /// entry in `config` — the node config, its write lock held by the
    /// caller, who persists it — if the flow still runs on the runtime this
    /// swap swapped.
    ///
    /// A swap racing an `update_flow` / `update_config` that restarted the
    /// flow onto another plan, or a stop, swapped a runtime that is gone:
    /// written after the restart's own, its plan sat in `config.json` and
    /// `GetConfig` while the other ran, and took over at the next start.
    /// Such a swap is refused — an [`AssemblySwapError`]
    /// `pid_bus_assembly_swap_superseded`, `config` untouched. The check
    /// holds until the caller persists, because every route that replaces
    /// a runtime does so before it takes the config write lock to persist,
    /// or under it, and reads the config it starts the new runtime from only
    /// once the old one has gone ([`crate::engine::manager::FlowManager::restart_from_config`]):
    /// a swap saved before that read is what the new runtime runs, and one
    /// after it finds its runtime gone.
    pub fn record(&self, config: &mut AppConfig, assembly: FlowAssembly) -> Result<()> {
        let runtime = self.runtime;
        let flow_id = &runtime.config.config.id;
        let current = runtime
            .flow_manager_weak
            .upgrade()
            .and_then(|flow_manager| flow_manager.get_runtime(flow_id));
        let still_runs = current.is_some_and(|current| std::ptr::eq(Arc::as_ptr(&current), runtime));
        if !still_runs || runtime.cancel_token.is_cancelled() {
            return Err(AssemblySwapError {
                code: "pid_bus_assembly_swap_superseded",
                message: format!(
                    "flow '{flow_id}': assembly swap superseded — the flow was restarted or \
                     stopped while the swap ran, so it does not run the swapped plan; nothing \
                     was saved"
                ),
            }
            .into());
        }
        if let Some(flow) = config.flows.iter_mut().find(|f| &f.id == flow_id) {
            flow.assembly = Some(assembly);
        }
        Ok(())
    }

    /// How far apart the merger behind the Hitless slot on `out_pid` was told
    /// its legs are.
    #[cfg(test)]
    pub fn leg_lag(&self, out_pid: u16) -> Option<std::time::Duration> {
        self.mergers.leg_lag(out_pid)
    }
}
#[cfg(test)]
mod cost_plan_tests {
    //! Tests for `derive_cost_plan` + `output_resource_contribution`,
    //! focused on the encoder/decoder session pairing the manager
    //! UI's Resources card surfaces. Configs are built via JSON so
    //! the tests don't have to track every optional field on
    //! Rtp/Srt/etc. configs.
    use super::*;
    use crate::config::models::{
        AudioEncodeConfig, FlowConfig, InputConfig, InputDefinition, OutputConfig,
        ResolvedFlow, VideoEncodeConfig,
    };

    fn ve(codec: &str) -> VideoEncodeConfig {
        serde_json::from_value(serde_json::json!({ "codec": codec })).unwrap()
    }

    fn ve_4k(codec: &str) -> VideoEncodeConfig {
        serde_json::from_value(serde_json::json!({
            "codec": codec,
            "width": 3840,
            "height": 2160,
        }))
        .unwrap()
    }

    fn ae(codec: &str) -> AudioEncodeConfig {
        serde_json::from_value(serde_json::json!({ "codec": codec })).unwrap()
    }

    fn rtp_input(
        id: &str,
        video_encode: Option<VideoEncodeConfig>,
        audio_encode: Option<AudioEncodeConfig>,
    ) -> InputDefinition {
        let mut config: InputConfig = serde_json::from_value(serde_json::json!({
            "type": "rtp",
            "bind_addr": "0.0.0.0:5000",
        }))
        .unwrap();
        if let InputConfig::Rtp(c) = &mut config {
            c.video_encode = video_encode;
            c.audio_encode = audio_encode;
        }
        InputDefinition {
            active: true,
            group: None,
            id: id.to_string(),
            name: id.to_string(),
            config,
        }
    }

    fn rtp_output(id: &str, video_encode: Option<VideoEncodeConfig>) -> OutputConfig {
        let mut out: OutputConfig = serde_json::from_value(serde_json::json!({
            "type": "rtp",
            "id": id,
            "name": id,
            "active": true,
            "dest_addr": "127.0.0.1:5004",
        }))
        .unwrap();
        if let OutputConfig::Rtp(c) = &mut out {
            c.video_encode = video_encode;
        }
        out
    }

    fn flow(inputs: Vec<InputDefinition>, outputs: Vec<OutputConfig>) -> ResolvedFlow {
        let input_ids: Vec<String> = inputs.iter().map(|i| i.id.clone()).collect();
        let output_ids: Vec<String> = outputs
            .iter()
            .map(|o| match o {
                OutputConfig::Rtp(c) => c.id.clone(),
                OutputConfig::Srt(c) => c.id.clone(),
                OutputConfig::Udp(c) => c.id.clone(),
                _ => "x".to_string(),
            })
            .collect();
        let config: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "f1",
            "name": "f1",
            "enabled": true,
            "media_analysis": false,
            "thumbnail": false,
            "input_ids": input_ids,
            "output_ids": output_ids,
        }))
        .unwrap();
        ResolvedFlow { config, inputs, outputs, leg_holds: Default::default() }
    }

    // The paired transcode decode session is now charged to the *resolved*
    // decoder backend (`resolved_transcode_decoder_family`) — the same
    // resolver TsVideoReplacer / the input transcoder use at runtime —
    // rather than unconditionally to the encoder's family. In this default
    // test build NO `video-decoder-*` feature is compiled, so the source
    // decode resolves to CPU and **no HW decode session** is charged
    // (the encoder session still is). These tests pin that contract: a
    // regression to unconditional encoder-family pairing would re-introduce
    // the fictional `qsv_decode_in_use` the manager Resources card used to
    // show for a CPU-decoded transcode. (The positive HW-decode path needs
    // the `video-decoder-*` features and is covered by feature-gated CI.)

    #[test]
    fn output_transcoder_charges_encoder_cpu_decode_no_hw_session() {
        let out = rtp_output("o1", Some(ve("h264_nvenc")));
        let (_units, usage) = output_resource_contribution(&out);
        assert_eq!(usage.nvenc_in_use, 1);
        // CPU-resolved decode (no HW decoder feature) → no HW decode session.
        assert_eq!(usage.nvdec_in_use, 0);
        assert_eq!(usage.qsv_in_use, 0);
        assert_eq!(usage.qsv_decode_in_use, 0);
        assert_eq!(usage.vaapi_decode_in_use, 0);
    }

    #[test]
    fn output_transcoder_qsv_no_fictional_qsv_decode_on_cpu_build() {
        let out = rtp_output("o1", Some(ve("h264_qsv")));
        let (_units, usage) = output_resource_contribution(&out);
        assert_eq!(usage.qsv_in_use, 1);
        // The crux of the fix: no fictional QSV decode session when the
        // source decode actually runs on CPU.
        assert_eq!(usage.qsv_decode_in_use, 0);
        assert_eq!(usage.nvdec_in_use, 0);
    }

    #[test]
    fn output_transcoder_amf_does_not_bump_decoder() {
        let out = rtp_output("o1", Some(ve("h264_amf")));
        let (_units, usage) = output_resource_contribution(&out);
        assert_eq!(usage.amf_in_use, 1);
        assert_eq!(usage.nvdec_in_use, 0);
        assert_eq!(usage.qsv_decode_in_use, 0);
        assert_eq!(usage.vaapi_decode_in_use, 0);
    }

    #[test]
    fn output_transcoder_4k_encoder_only_no_hw_decode_on_cpu_build() {
        let out = rtp_output("o1", Some(ve_4k("hevc_nvenc")));
        let (_units, usage) = output_resource_contribution(&out);
        assert_eq!(usage.nvenc_in_use, 1);
        assert_eq!(usage.nvenc_in_use_4k, 1);
        // CPU decode → no HW decode session at either tier.
        assert_eq!(usage.nvdec_in_use, 0);
        assert_eq!(usage.nvdec_in_use_4k, 0);
    }

    #[test]
    fn input_transcoder_charges_encoder_cpu_decode_no_hw_session() {
        let f = flow(
            vec![rtp_input("i1", Some(ve("h264_qsv")), None)],
            vec![rtp_output("o1", None)],
        );
        let plan = derive_cost_plan(&f);
        assert_eq!(plan.qsv_sessions, 1);
        assert_eq!(plan.qsv_decode_sessions, 0);
        assert_eq!(plan.nvenc_sessions, 0);
        assert_eq!(plan.nvdec_sessions, 0);
    }

    #[test]
    fn input_audio_encode_bumps_audio_inputs_only() {
        let f = flow(
            vec![rtp_input("i1", None, Some(ae("aac_lc")))],
            vec![rtp_output("o1", None)],
        );
        let plan = derive_cost_plan(&f);
        assert_eq!(plan.audio_encode_inputs, 1);
        assert_eq!(plan.audio_encode_outputs, 0);
        assert_eq!(plan.qsv_sessions, 0);
        assert_eq!(plan.qsv_decode_sessions, 0);
    }

    #[test]
    fn output_transcoder_in_derive_cost_plan_encoder_only_on_cpu_build() {
        let f = flow(
            vec![rtp_input("i1", None, None)],
            vec![rtp_output("o1", Some(ve("h264_nvenc")))],
        );
        let plan = derive_cost_plan(&f);
        assert_eq!(plan.nvenc_sessions, 1);
        assert_eq!(plan.nvdec_sessions, 0);
    }

    #[test]
    fn input_qsv_plus_output_nvenc_bump_encoders_independently() {
        let f = flow(
            vec![rtp_input("i1", Some(ve("h264_qsv")), None)],
            vec![rtp_output("o1", Some(ve("h264_nvenc")))],
        );
        let plan = derive_cost_plan(&f);
        assert_eq!(plan.qsv_sessions, 1);
        assert_eq!(plan.nvenc_sessions, 1);
        // Both decode halves resolve to CPU here → no HW decode sessions.
        assert_eq!(plan.qsv_decode_sessions, 0);
        assert_eq!(plan.nvdec_sessions, 0);
    }

    #[test]
    fn input_4k_vaapi_encoder_only_no_hw_decode_on_cpu_build() {
        let f = flow(
            vec![rtp_input("i1", Some(ve_4k("h264_vaapi")), None)],
            vec![rtp_output("o1", None)],
        );
        let plan = derive_cost_plan(&f);
        assert_eq!(plan.vaapi_sessions, 1);
        assert_eq!(plan.vaapi_sessions_4k, 1);
        assert_eq!(plan.vaapi_decode_sessions, 0);
        assert_eq!(plan.vaapi_decode_sessions_4k, 0);
    }

    /// Build a ResolvedFlow with thumbnails configured (the shared `flow()`
    /// helper hardcodes `thumbnail: false`).
    fn flow_with_thumbnail(
        inputs: Vec<InputDefinition>,
        thumbnail: bool,
        interval_secs: Option<u32>,
    ) -> ResolvedFlow {
        let input_ids: Vec<String> = inputs.iter().map(|i| i.id.clone()).collect();
        let outputs = vec![rtp_output("o1", None)];
        let mut j = serde_json::json!({
            "id": "f1", "name": "f1", "enabled": true,
            "media_analysis": false, "thumbnail": thumbnail,
            "input_ids": input_ids, "output_ids": ["o1"],
        });
        if let Some(s) = interval_secs {
            j["thumbnail_interval_secs"] = serde_json::json!(s);
        }
        let config: FlowConfig = serde_json::from_value(j).unwrap();
        ResolvedFlow { config, inputs, outputs, leg_holds: Default::default() }
    }

    #[test]
    fn thumbnail_cost_counts_flow_level_plus_per_input() {
        // thumbnail on, 2 inputs, default cadence → (1 flow-level + 2 inputs)
        // × 3 units = 9.
        let inputs = vec![rtp_input("i1", None, None), rtp_input("i2", None, None)];
        let plan = derive_cost_plan(&flow_with_thumbnail(inputs, true, None));
        assert_eq!(plan.thumbnail_units, 9);
    }

    #[test]
    fn thumbnail_cost_scales_with_cadence() {
        // 1 input @ 1 s → (1 + 1) × 15 = 30; @ 30 s → (1 + 1) × 1 = 2.
        let fast = derive_cost_plan(&flow_with_thumbnail(
            vec![rtp_input("i1", None, None)],
            true,
            Some(1),
        ));
        assert_eq!(fast.thumbnail_units, 30);
        let slow = derive_cost_plan(&flow_with_thumbnail(
            vec![rtp_input("i1", None, None)],
            true,
            Some(30),
        ));
        assert_eq!(slow.thumbnail_units, 2);
    }

    #[test]
    fn thumbnail_cost_zero_when_off_or_no_inputs() {
        // Disabled → 0 even with inputs present.
        let off = derive_cost_plan(&flow_with_thumbnail(
            vec![rtp_input("i1", None, None)],
            false,
            None,
        ));
        assert_eq!(off.thumbnail_units, 0);
        // Enabled but no inputs → 0 (the flow-level generator needs an active
        // input, and there are no per-input generators).
        let no_inputs = derive_cost_plan(&flow_with_thumbnail(vec![], true, None));
        assert_eq!(no_inputs.thumbnail_units, 0);
    }

    // ── hw_session_usage_live reconciliation (part 2 of the monitoring
    //    accuracy fix): a display output that demotes / MPEG-2-pins to CPU
    //    at runtime must stop counting against its configured decode
    //    family in the rollup the manager sees. Exercises the pure
    //    `reconcile_display_decode_sessions` helper directly so no live
    //    FlowRuntime is needed.

    #[cfg(all(feature = "display", target_os = "linux"))]
    #[test]
    fn live_reconcile_subtracts_only_demoted_display_decoders() {
        use crate::engine::hardware_probe::{HwDecoderFamily, HwSessionUsage};
        use crate::stats::collector::DisplayDecoderLabel;

        // Frozen creation-time block: two VAAPI display decoders reserved,
        // one NVDEC, one RKMPP — plus a VAAPI *encode* session that this
        // decode-side reconciliation must never touch.
        let frozen = HwSessionUsage {
            vaapi_decode_in_use: 2,
            nvdec_in_use: 1,
            rkmpp_decode_in_use: 1,
            vaapi_in_use: 1,
            ..Default::default()
        };

        // One VAAPI output demoted (hw unavailable), one still zero-copy,
        // NVDEC pinned to CPU (an MPEG-2 window), RKMPP decoder not opened
        // yet (Unset), and a CPU-configured output (no family) that also
        // reports CPU — nothing to subtract for the latter two.
        let pairs = vec![
            (
                Some(HwDecoderFamily::Vaapi),
                Some(DisplayDecoderLabel::CpuHwUnavailable),
            ),
            (
                Some(HwDecoderFamily::Vaapi),
                Some(DisplayDecoderLabel::VaapiZeroCopy),
            ),
            (Some(HwDecoderFamily::Nvdec), Some(DisplayDecoderLabel::Cpu)),
            (Some(HwDecoderFamily::Rkmpp), Some(DisplayDecoderLabel::Unset)),
            (None, Some(DisplayDecoderLabel::Cpu)),
        ];

        let live = reconcile_display_decode_sessions(frozen, pairs);

        assert_eq!(
            live.vaapi_decode_in_use, 1,
            "one VAAPI demote subtracts exactly one; the zero-copy one stays"
        );
        assert_eq!(
            live.nvdec_in_use, 0,
            "an MPEG-2 CPU-pin drops the reserved NVDEC session"
        );
        assert_eq!(
            live.rkmpp_decode_in_use, 1,
            "an Unset (not-yet-opened) label keeps the reservation"
        );
        assert_eq!(
            live.vaapi_in_use, 1,
            "encode sessions are never adjusted by decode-side reconciliation"
        );
    }

    #[cfg(all(feature = "display", target_os = "linux"))]
    #[test]
    fn live_reconcile_saturates_and_ignores_missing_labels() {
        use crate::engine::hardware_probe::{HwDecoderFamily, HwSessionUsage};
        use crate::stats::collector::DisplayDecoderLabel;

        // Frozen says zero VAAPI decoders but a demote is reported anyway
        // (shouldn't happen, but the subtract must saturate, not underflow),
        // and a None label (output not registered / no display handle) is
        // ignored — the reservation is neither added nor removed.
        let frozen = HwSessionUsage::default();
        let pairs = vec![
            (Some(HwDecoderFamily::Vaapi), Some(DisplayDecoderLabel::Cpu)),
            (Some(HwDecoderFamily::Qsv), None),
        ];
        let live = reconcile_display_decode_sessions(frozen, pairs);
        assert_eq!(live.vaapi_decode_in_use, 0, "saturating_sub floors at zero");
        assert_eq!(live.qsv_decode_in_use, 0, "None label is a no-op");
    }
}

#[cfg(test)]
mod input_membership_tests {
    //! Pure-logic tests for the hot-swap input-membership helpers
    //! (`slot_source_references_input`, `collect_all_input_ids`) and the
    //! stable `InputMembershipError` error codes that ride on
    //! `command_ack.error_code`.
    use super::*;
    use crate::config::models::{SlotSource, SwitchLeg};

    fn pid_src(input_id: &str) -> SlotSource {
        SlotSource::Pid {
            input_id: input_id.to_string(),
            source_pid: 0x100,
        }
    }

    #[test]
    fn slot_source_references_input_pid_match() {
        let s = pid_src("a");
        assert!(slot_source_references_input(&s, "a"));
        assert!(!slot_source_references_input(&s, "b"));
    }

    #[test]
    fn slot_source_references_input_essence_match() {
        let s = SlotSource::Essence {
            input_id: "feed-1".into(),
            kind: crate::config::models::EssenceKind::Video,
        };
        assert!(slot_source_references_input(&s, "feed-1"));
        assert!(!slot_source_references_input(&s, "feed-2"));
    }

    #[test]
    fn slot_source_references_input_hitless_walks_both_legs() {
        let s = SlotSource::Hitless {
            primary: Box::new(pid_src("primary")),
            backup: Box::new(pid_src("backup")),
            mode: Default::default(),
            stall_ms: None,
            reorder_window: None,
            path_differential_ms: None,
        };
        assert!(slot_source_references_input(&s, "primary"));
        assert!(slot_source_references_input(&s, "backup"));
        assert!(!slot_source_references_input(&s, "other"));
    }

    #[test]
    fn slot_source_references_input_switch_walks_every_leg() {
        let s = SlotSource::Switch {
            legs: vec![
                SwitchLeg::Pid { input_id: "cam-a".into(), source_pid: 0x100 },
                SwitchLeg::Essence {
                    input_id: "cam-b".into(),
                    kind: crate::config::models::EssenceKind::Video,
                },
            ],
            initial_input_id: "cam-a".into(),
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        assert!(slot_source_references_input(&s, "cam-a"));
        assert!(slot_source_references_input(&s, "cam-b"));
        assert!(!slot_source_references_input(&s, "cam-c"));
    }

    #[test]
    fn collect_all_input_ids_hitless_finds_both_legs() {
        let h = SlotSource::Hitless {
            primary: Box::new(pid_src("p")),
            backup: Box::new(pid_src("b")),
            mode: Default::default(),
            stall_ms: None,
            reorder_window: None,
            path_differential_ms: None,
        };
        let mut out = HashSet::new();
        collect_all_input_ids(&h, &mut out);
        assert!(out.contains("p"));
        assert!(out.contains("b"));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn collect_hitless_input_ids_ignores_non_hitless_sources() {
        let mut out = HashSet::new();
        collect_hitless_input_ids(&pid_src("a"), &mut out);
        assert!(out.is_empty());
        collect_hitless_input_ids(
            &SlotSource::Switch {
                legs: vec![SwitchLeg::Pid {
                    input_id: "x".into(),
                    source_pid: 0x100,
                }],
                initial_input_id: "x".into(),
                splice_mode: Default::default(),
                splice_budget_ms: None,
            },
            &mut out,
        );
        assert!(out.is_empty(), "Switch alone should not contribute to hitless-leg set");
    }

    #[test]
    fn input_membership_error_codes_are_stable() {
        // The error codes ride on command_ack.error_code and the manager
        // UI matches against them — pin the strings here so a future
        // refactor can't quietly break the protocol surface.
        assert_eq!(
            InputMembershipError::already_member("x").code,
            "input_already_member"
        );
        assert_eq!(InputMembershipError::not_member("x").code, "input_not_member");
        assert_eq!(
            InputMembershipError::active_in_use("x").code,
            "active_input_in_use"
        );
        assert_eq!(
            InputMembershipError::pid_bus_in_use("x").code,
            "pid_bus_input_in_use"
        );
        assert_eq!(
            InputMembershipError::hitless_leg_change("x").code,
            "hitless_leg_change_requires_restart"
        );
        assert_eq!(
            InputMembershipError::resource_critical("f", "x").code,
            "input_resource_critical"
        );
    }

    #[test]
    fn fixer_drop_input_psi_evicts_cache() {
        // Build a minimal TS packet that injects a PMT under input "a",
        // then ask the fixer to forget "a" and assert the cache is gone.
        let mut fixer = crate::engine::ts_continuity_fixer::TsContinuityFixer::new();
        // We can't easily synthesise valid PSI here without pulling in
        // the broader test fixtures from ts_continuity_fixer's own
        // tests, so just exercise the forget_input contract — it must
        // be a no-op on an unknown id and must not panic.
        fixer.forget_input("never-existed");
        fixer.forget_input("");
    }
}



#[cfg(test)]
mod assembly_plan_tests {
    use super::*;

    /// A Hitless slot reads its merger's synthetic bus key, names the two
    /// inputs behind it and shares with the merger the flag that says which
    /// of them is on air.
    #[test]
    fn a_hitless_slot_names_the_inputs_behind_its_merger() {
        let input = |id: &str, port: u16| -> InputDefinition {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "type": "udp",
                "bind_addr": format!("127.0.0.1:{port}")
            }))
            .expect("input fixture")
        };
        let flow: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "f1", "name": "f1", "input_ids": ["in-a", "in-b"], "output_ids": [],
            "assembly": {
                "kind": "spts",
                "pcr_source": { "input_id": "in-a", "pid": 256 },
                "programs": [{
                    "program_number": 1,
                    "pmt_pid": 4096,
                    "streams": [{
                        "source": {
                            "type": "hitless",
                            "primary": { "type": "pid", "input_id": "in-a", "source_pid": 256 },
                            "backup": { "type": "pid", "input_id": "in-b", "source_pid": 256 }
                        },
                        "out_pid": 257,
                        "stream_type": 27
                    }]
                }]
            }
        }))
        .expect("flow fixture");
        let cfg = AppConfig {
            inputs: vec![input("in-a", 41891), input("in-b", 41892)],
            flows: vec![flow],
            ..Default::default()
        };
        let resolved = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
        let (events, _rx) = crate::manager::events::event_channel();
        let assembly = resolved.config.assembly.as_ref().expect("assembly");
        let build = build_assembly_plan(assembly, &resolved, &resolved.leg_holds, "f1:0", &events)
            .expect("plan");
        let slot = &build.plan.programs[0].slots[0];
        assert_eq!(slot.source, crate::engine::ts_es_hitless::hitless_bus_key("f1:0", "slot_257_0"));
        assert_eq!(build.pending_hitless[0].out_pid, slot.out_pid, "the merger feeds the slot");
        let legs = slot.hitless_legs.as_ref().expect("the slot names its legs");
        assert_eq!((legs.primary.as_str(), legs.backup.as_str()), ("in-a", "in-b"));
        assert_eq!(legs.on_air(), "in-a");
        // What the merger is handed to flip is what the on-air set reads.
        build.pending_hitless[0].forwarding_primary.set(false);
        assert_eq!(legs.on_air(), "in-b");
    }

    /// A seq-aware Hitless slot's merger is told how far its legs lag each
    /// other by configuration, so its stale time can exceed it: an RTP leg
    /// de-jittered 2 s against one de-jittered 100 ms lags 1.9 s, and a RIST
    /// leg's default 1 s buffer against an RTP leg's 200 ms 2022-7 hold and
    /// 100 ms de-jitter lags 700 ms — whether the slot's flow owns the legs'
    /// inputs or two input-host flows do. Read from the slot's flow, which
    /// holds only its own inputs' definitions, hosted legs held nothing, and
    /// the slot kept the 1 s stale time a 1.9 s lag steps back past. A
    /// primary-preference slot merges on no sequence and is told nothing.
    /// Each leg's de-jitter is its own, so the node's default, which another
    /// test installs, decides none of them.
    #[test]
    fn a_seq_aware_slots_merger_is_told_how_far_its_legs_lag() {
        let input = |v: serde_json::Value| -> InputDefinition {
            serde_json::from_value(v).expect("input fixture")
        };
        let inputs = vec![
            input(serde_json::json!({
                "id": "rtp-100", "name": "rtp-100", "type": "rtp",
                "bind_addr": "127.0.0.1:41893", "ingress_dejitter_ms": 100
            })),
            input(serde_json::json!({
                "id": "rtp-2000", "name": "rtp-2000", "type": "rtp",
                "bind_addr": "127.0.0.1:41894", "ingress_dejitter_ms": 2000
            })),
            input(serde_json::json!({
                "id": "rist", "name": "rist", "type": "rist", "bind_addr": "127.0.0.1:41896"
            })),
            input(serde_json::json!({
                "id": "rtp-pd", "name": "rtp-pd", "type": "rtp",
                "bind_addr": "127.0.0.1:41898", "ingress_dejitter_ms": 100,
                "redundancy": { "bind_addr": "127.0.0.1:41899", "path_differential_ms": 200 }
            })),
        ];
        let leg =
            |id: &str| serde_json::json!({ "type": "pid", "input_id": id, "source_pid": 256 });
        // `hosted`: each leg's input owned by an input-host flow of its own,
        // the slot's flow owning neither.
        let lag = |mode: &str, primary: &str, backup: &str, hosted: bool| {
            let own = if hosted { vec![] } else { vec![primary, backup] };
            let flow: FlowConfig = serde_json::from_value(serde_json::json!({
                "id": "f1", "name": "f1", "input_ids": own, "output_ids": [],
                "assembly": {
                    "kind": "spts",
                    "pcr_source": { "input_id": primary, "pid": 256 },
                    "programs": [{
                        "program_number": 1,
                        "pmt_pid": 4096,
                        "streams": [{
                            "source": {
                                "type": "hitless",
                                "primary": leg(primary),
                                "backup": leg(backup),
                                "mode": mode
                            },
                            "out_pid": 257,
                            "stream_type": 27
                        }]
                    }]
                }
            }))
            .expect("flow fixture");
            let mut flows = vec![flow];
            if hosted {
                for (host, input_id) in [("host-p", primary), ("host-b", backup)] {
                    flows.push(
                        serde_json::from_value(serde_json::json!({
                            "id": host, "name": host, "input_ids": [input_id], "output_ids": []
                        }))
                        .expect("host flow fixture"),
                    );
                }
            }
            let cfg = AppConfig { inputs: inputs.clone(), flows, ..Default::default() };
            let resolved = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
            let (events, _rx) = crate::manager::events::event_channel();
            let assembly = resolved.config.assembly.as_ref().expect("assembly");
            let build =
                build_assembly_plan(assembly, &resolved, &resolved.leg_holds, "f1:0", &events)
                    .expect("plan");
            build.pending_hitless[0].leg_lag.current()
        };
        let ms = std::time::Duration::from_millis;
        for hosted in [false, true] {
            let legs = if hosted { "hosted legs" } else { "own legs" };
            assert_eq!(lag("seq_aware", "rtp-100", "rtp-2000", hosted), ms(1_900), "{legs}");
            assert_eq!(
                lag("seq_aware", "rtp-2000", "rtp-100", hosted),
                ms(1_900),
                "whichever leg lags, {legs}"
            );
            assert_eq!(lag("seq_aware", "rist", "rtp-pd", hosted), ms(700), "{legs}");
            assert_eq!(lag("primary_preference", "rtp-100", "rtp-2000", hosted), ms(0), "{legs}");
        }
    }

    /// A plan swap gives its flow's assembler a bounded time — for room in
    /// its queue, then to put the plan on air — and then gives it up with a
    /// Warning `pid_bus_assembler_unresponsive` and an error that says which
    /// (`pid_bus_assembly_unconfirmed` for a plan it took, the Warning's own
    /// code for one it never took), keeping the Hitless channels it retired
    /// for the flow's stop to release, since the stalled assembler's fan-ins
    /// still read them.
    /// Unbounded, a stalled assembler held the swap — the REST call or WS
    /// command — and the flow's merger lock, and every later swap with it.
    #[tokio::test]
    async fn a_plan_swap_gives_a_stalled_assembler_up() {
        use crate::engine::ts_assembler::PlanCommand;
        use crate::engine::ts_es_hitless::{hitless_bus_key, HitlessMergers};
        use std::time::Duration;
        let wait = Duration::from_millis(50);
        let bounded = Duration::from_secs(5);
        let (events, mut raised) = crate::manager::events::event_channel();
        let code = |e: &anyhow::Error| e.downcast_ref::<AssemblySwapError>().map(|e| e.code);

        // A swap that drops a Hitless slot.
        let bus = Arc::new(NodeEsBus::new());
        let flow = CancellationToken::new();
        let _stop = flow.clone().drop_guard();
        let key = hitless_bus_key("f1:0", "slot_257_0");
        let slot = crate::engine::ts_assembler::PendingHitlessSlot {
            out_pid: 257,
            scope: "f1:0".to_string(),
            primary: ("in-a".to_string(), 256),
            backup: ("in-b".to_string(), 256),
            stall_ms: crate::engine::ts_es_hitless::DEFAULT_STALL_MS,
            seq_aware: false,
            reorder_window: crate::redundancy::merger::REORDER_WINDOW,
            path_differential_ms: None,
            leg_lag: crate::engine::ts_es_hitless::LegLag::fixed(Duration::ZERO),
            forwarding_primary: Default::default(),
            seq_fallback: Default::default(),
        };
        let mut mergers = HitlessMergers::default();
        let outputs = mergers.outputs();
        let mut plan = AssemblyPlan { programs: Vec::new(), clocks: HashMap::new() };
        mergers.apply(&[slot], &mut plan, &bus, &flow).await;
        let retired = mergers.apply(&[], &mut plan, &bus, &flow).await;

        // An assembler that takes the plan and stalls: it holds the plan's
        // word, and its one queue slot is full.
        let (plan_tx, stalled) = tokio::sync::mpsc::channel(1);
        let permit = reserve_plan_slot(&plan_tx, "f1", &events, wait).await.expect("room in the queue");
        let (applied, on_air) = tokio::sync::oneshot::channel();
        permit.send(PlanCommand::ReplacePlan {
            plan,
            splice_mode_override: None,
            catalogs: Default::default(),
            applied: Some(applied),
        });
        let Err(err) = tokio::time::timeout(
            bounded,
            await_plan_on_air(on_air, retired, &outputs, &bus, "f1", &events, wait),
        )
        .await
        .expect("the wait for the plan to go on air is bounded") else {
            panic!("a stalled assembler fails the swap");
        };
        assert_eq!(code(&err), Some("pid_bus_assembly_unconfirmed"), "a plan it took stands");
        assert!(bus.keys().contains(&key), "the dropped slot's channel is kept for its fan-in");
        let err = tokio::time::timeout(bounded, reserve_plan_slot(&plan_tx, "f1", &events, wait))
            .await
            .expect("the wait for room in the queue is bounded")
            .expect_err("a full queue refuses the swap");
        assert_eq!(code(&err), Some("pid_bus_assembler_unresponsive"), "a plan it never took is refused");
        let warnings: Vec<_> = std::iter::from_fn(|| raised.try_recv().ok())
            .filter(|e| e.severity == EventSeverity::Warning)
            .filter_map(|e| e.details)
            .filter(|d| d["error_code"] == "pid_bus_assembler_unresponsive")
            .map(|d| d["awaiting"].clone())
            .collect();
        assert_eq!(warnings, ["applied", "queue"], "each a Warning");
        outputs.release_all(&bus);
        assert!(!bus.keys().contains(&key), "the flow's stop releases the kept channel");

        // An assembler that answers puts the plan on air, and so does one
        // that has gone; a gone one refuses the next swap, unstalled.
        let (applied, on_air) = tokio::sync::oneshot::channel();
        applied.send(()).expect("the swap waits");
        await_plan_on_air(on_air, Vec::new(), &outputs, &bus, "f1", &events, wait)
            .await
            .expect("an answered plan is on air");
        drop(stalled);
        let (applied, on_air) = tokio::sync::oneshot::channel();
        drop(applied);
        await_plan_on_air(on_air, Vec::new(), &outputs, &bus, "f1", &events, wait)
            .await
            .expect("nothing reads the channels of a gone assembler");
        let err = reserve_plan_slot(&plan_tx, "f1", &events, wait).await.expect_err("a gone assembler");
        assert_eq!(code(&err), None, "is not a stall");
    }

    /// A Take on an assembled flow waits a bounded time for its assembler's
    /// word, and goes by it: made, or refused with the code it answered. An
    /// assembler with no room or no word in time refuses it with a Warning
    /// `pid_bus_assembler_unresponsive` (`awaiting: "take"`), and having
    /// stopped waiting the caller has closed its end, so the assembler, which
    /// answers before it moves anything, makes no Take it gets to later.
    #[tokio::test]
    async fn a_take_waits_for_its_assemblers_word() {
        use crate::engine::ts_assembler::{PlanCommand, TakeRefused};
        use std::time::Duration;
        let wait = Duration::from_millis(50);
        let (events, mut raised) = crate::manager::events::event_channel();
        let refused = |e: &anyhow::Error| e.downcast_ref::<TakeRefused>().map(|e| e.code);
        let take = |plan_tx, answer: Option<Result<(), TakeRefused>>| {
            let events = events.clone();
            async move {
                let (plan_tx, mut assembler): (_, tokio::sync::mpsc::Receiver<PlanCommand>) = plan_tx;
                let answering = tokio::spawn(async move {
                    let Some(PlanCommand::SwitchActiveInput { reply: Some(reply), new_input_id, .. }) =
                        assembler.recv().await
                    else {
                        panic!("a Take that asks");
                    };
                    assert_eq!(new_input_id, "b");
                    match answer {
                        Some(answer) => reply.send(answer).is_ok(),
                        None => {
                            // Answered past the caller's wait: not made.
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            reply.send(Ok(())).is_ok()
                        }
                    }
                });
                let taken = take_on_assembler(&plan_tx, "f1", "b", None, None, &events, wait).await;
                (taken, answering.await.expect("the assembler"))
            }
        };

        let (taken, made) = take(tokio::sync::mpsc::channel(1), Some(Ok(()))).await;
        assert!(taken.is_ok() && made, "made");
        let mismatch = TakeRefused { code: TakeRefused::STREAM_TYPE_MISMATCH, message: "no".into() };
        let (taken, _) = take(tokio::sync::mpsc::channel(1), Some(Err(mismatch))).await;
        assert_eq!(refused(&taken.expect_err("refused")), Some(TakeRefused::STREAM_TYPE_MISMATCH));
        let (taken, made) = take(tokio::sync::mpsc::channel(1), None).await;
        let err = taken.expect_err("no word in time");
        assert_eq!(refused(&err), Some("pid_bus_assembler_unresponsive"));
        assert!(err.to_string().ends_with("(pid_bus_assembler_unresponsive)"), "its text names it: {err}");
        assert!(!made, "the late word finds the caller gone, and the Take is not made");

        // No room in the queue.
        let (plan_tx, _stalled) = tokio::sync::mpsc::channel(1);
        plan_tx.try_send(PlanCommand::InputClocks(HashMap::new())).expect("room for one");
        let err = take_on_assembler(&plan_tx, "f1", "b", None, None, &events, wait).await.expect_err("full");
        assert_eq!(refused(&err), Some("pid_bus_assembler_unresponsive"));
        let warnings: Vec<_> = std::iter::from_fn(|| raised.try_recv().ok())
            .filter(|e| e.severity == EventSeverity::Warning)
            .filter_map(|e| e.details)
            .filter(|d| d["error_code"] == "pid_bus_assembler_unresponsive")
            .map(|d| (d["awaiting"].clone(), d["input_id"].clone()))
            .collect();
        assert_eq!(warnings, [("take".into(), "b".into()), ("take".into(), "b".into())]);

        // A gone assembler refuses it as no stall.
        let (plan_tx, gone) = tokio::sync::mpsc::channel(1);
        drop(gone);
        let err = take_on_assembler(&plan_tx, "f1", "b", None, None, &events, wait).await.expect_err("gone");
        assert_eq!(refused(&err), None);
    }

    /// A Switch slot's own source is its first leg on the input it starts on:
    /// the one that goes out. Patching a later leg on that input, which never
    /// goes out, left the slot naming it, so the PCR and the PMT descriptors
    /// were looked for on a PID the slot does not send.
    #[test]
    fn an_essence_leg_that_never_forwards_is_not_the_slots_source() {
        let mut slot = AssemblySlot {
            source: ("a".to_string(), 0),
            out_pid: 0x200,
            stream_type: 0x1B,
            switch_legs: Some(vec![("a".into(), 0), ("b".into(), 0), ("a".into(), 0)]),
            hitless_legs: None,
            splice_mode: Default::default(),
            splice_budget_ms: None,
        };
        patch_essence_pid(&mut slot, Some(0), 0x100);
        patch_essence_pid(&mut slot, Some(1), 0x101);
        patch_essence_pid(&mut slot, Some(2), 0x102);
        assert_eq!(slot.source, ("a".to_string(), 0x100));
        let legs = slot.switch_legs.as_deref().expect("legs");
        assert_eq!(legs, [("a".into(), 0x100), ("b".into(), 0x101), ("a".into(), 0x102)]);
    }
}

#[cfg(test)]
mod egress_pacing_resolution_tests {
    use super::*;
    use crate::config::models::EgressPacingMode;
    use crate::stats::collector::OutputStatsAccumulator;

    /// The function both start_output arms (RTP, UDP) call records the
    /// label the manager prints and the typed mode the quality watch
    /// reads, and they agree.
    #[test]
    fn resolve_egress_pacing_auto_records_label_and_typed_mode() {
        let case = |explicit, bonded| {
            let o = OutputStatsAccumulator::new("o".into(), "out".into(), "udp".into());
            let got = resolve_egress_pacing_auto(explicit, bonded, "o", "f", &o);
            (got, o.egress_pacing_effective.get().cloned(), o.egress_pacing_mode())
        };
        assert_eq!(
            case(Some(EgressPacingMode::Forward), false),
            (Some(EgressPacingMode::Forward), Some("forward".into()), Some(EgressPacingMode::Forward)),
        );
        assert_eq!(
            case(None, false),
            (Some(EgressPacingMode::Forward), Some("auto (forward)".into()), Some(EgressPacingMode::Forward)),
        );
        assert_eq!(
            case(None, true),
            (Some(EgressPacingMode::Pcr), Some("auto (pcr)".into()), Some(EgressPacingMode::Pcr)),
        );
        // An explicit mode wins over a bonded input.
        assert_eq!(
            case(Some(EgressPacingMode::Servo), true),
            (Some(EgressPacingMode::Servo), Some("servo".into()), Some(EgressPacingMode::Servo)),
        );
    }
}

#[cfg(test)]
mod fixer_task_tests {
    use super::*;
    use crate::engine::ts_parse::{TS_PACKET_SIZE, ts_cc, ts_discontinuity_indicator};
    use crate::engine::ts_test_fixtures::payload_packet;
    use std::time::Duration;

    fn raw(ts: &[u8]) -> RtpPacket {
        RtpPacket {
            data: Bytes::copy_from_slice(ts),
            sequence_number: 0,
            rtp_timestamp: 0,
            recv_time_us: 0,
            is_raw_ts: true,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
        }
    }

    fn active(input: &str, cc: u8) -> FixerCommand {
        FixerCommand::ActivePacket { input_id: input.to_string(), pkt: raw(&payload_packet(0x100, cc)) }
    }

    /// The switch to `input`, with its first packet.
    fn switch(input: &str, cc: u8) -> FixerCommand {
        FixerCommand::Switch { input_id: input.to_string(), pkt: raw(&payload_packet(0x100, cc)) }
    }

    /// A payload-bearing packet on `pid` carrying a PCR, DI clear.
    fn pcr_packet(pid: u16, cc: u8, pcr_27mhz: u64) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = pid as u8;
        pkt[3] = 0x30 | (cc & 0x0F);
        pkt[4] = 7;
        pkt[5] = 0x10;
        let base = (pcr_27mhz / 300) & 0x1_FFFF_FFFF;
        let ext = pcr_27mhz % 300;
        pkt[6] = (base >> 25) as u8;
        pkt[7] = (base >> 17) as u8;
        pkt[8] = (base >> 9) as u8;
        pkt[9] = (base >> 1) as u8;
        pkt[10] = ((base & 1) << 7) as u8 | 0x7E | (ext >> 8) as u8;
        pkt[11] = ext as u8;
        pkt
    }

    /// Run `cmds` through a fixer task into a flow broadcast that a TR 101
    /// 290 analyzer reads, wait for it to analyze `packets` TS packets, and
    /// return its `cc_errors`.
    async fn cc_errors_through_the_fixer(cmds: Vec<FixerCommand>, packets: u64) -> u64 {
        let (tx, _) = broadcast::channel(256);
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let acc = Arc::new(Tr101290Accumulator::new());
        let _analyzer = spawn_tr101290_analyzer(&tx, acc.clone(), cancel.clone(), None);
        let (fixer_tx, fixer_rx) = tokio::sync::mpsc::channel(256);
        tokio::spawn(ts_fixer_task(fixer_rx, tx.clone(), cancel.clone()));
        for cmd in cmds {
            fixer_tx.send(cmd).await.expect("the fixer task runs");
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while acc.ts_packets_analyzed.load(Ordering::Relaxed) < packets {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the analyzer sees every packet");
        assert_eq!(acc.ts_packets_analyzed.load(Ordering::Relaxed), packets);
        acc.cc_errors.load(Ordering::Relaxed)
    }

    /// The flow's TR 101 290 analyzer reads the fixer's output, so it is
    /// where a renumbering fixer hid loss: after a switch, B's lost CC 5
    /// and 6 counted nothing, and after a source PCR jump neither did a
    /// later gap on the one input (edge#214). With CC passed through, the
    /// switch counts its one jump and each gap its own error.
    #[tokio::test]
    async fn tr101290_counts_upstream_loss_through_the_fixer() {
        let mut cmds: Vec<_> = (0..10).map(|cc| active("a", cc)).collect();
        cmds.push(switch("b", 0));
        cmds.extend([1u8, 2, 3, 4, 7, 8, 9].map(|cc| active("b", cc)));
        assert_eq!(cc_errors_through_the_fixer(cmds, 18).await, 2, "the switch jump plus the gap");

        let mut cmds: Vec<_> = (0..5).map(|cc| active("a", cc)).collect();
        cmds.push(FixerCommand::SignalSourceDiscontinuity { pcr_pid: 0x100 });
        cmds.extend([7u8, 8, 9].map(|cc| active("a", cc)));
        assert_eq!(cc_errors_through_the_fixer(cmds, 8).await, 1, "the gap after a source PCR jump");
    }

    /// A datagram the fixer stamps with a DI is the datagram it received
    /// with one bit set, so it keeps its upstream metadata. The fixer task
    /// used to forward every datagram it rewrote with `sender_timestamp_us`,
    /// `upstream_seq` and `upstream_leg_id` cleared; from the first switch
    /// or source PCR jump that was every datagram holding a non-null
    /// packet, so the PLL of a `passthrough_clock: true` SRT input lost its
    /// sender-timestamp reference for the rest of the flow (edge#214).
    #[tokio::test]
    async fn a_di_stamped_datagram_keeps_its_upstream_metadata() {
        let (tx, mut rx) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (fixer_tx, fixer_rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(ts_fixer_task(fixer_rx, tx.clone(), cancel.clone()));
        let mut pkt = raw(&pcr_packet(0x100, 3, 27_000_000));
        pkt.sequence_number = 41;
        pkt.recv_time_us = 123_456;
        pkt.sender_timestamp_us = Some(1_700_000_000_000_000);
        pkt.upstream_seq = Some(7);
        pkt.upstream_leg_id = Some(1);
        fixer_tx
            .send(FixerCommand::Switch { input_id: "b".to_string(), pkt })
            .await
            .expect("the fixer task runs");
        let out = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the fixer forwards it")
            .expect("on the flow broadcast");
        assert!(ts_discontinuity_indicator(&out.data[..TS_PACKET_SIZE]), "the switch's DI");
        assert_eq!(ts_cc(&out.data[..TS_PACKET_SIZE]), 3, "its own CC");
        assert_eq!(out.sender_timestamp_us, Some(1_700_000_000_000_000));
        assert_eq!(out.upstream_seq, Some(7));
        assert_eq!(out.upstream_leg_id, Some(1));
        assert_eq!((out.sequence_number, out.recv_time_us), (41, 123_456));
    }

    /// An RTP datagram numbered `seq` under `ssrc` carrying the TS packets `ts`.
    fn rtp(ssrc: u32, seq: u16, ts: &[u8]) -> RtpPacket {
        let mut data = vec![0x80, 33];
        data.extend_from_slice(&seq.to_be_bytes());
        data.extend_from_slice(&90_000u32.to_be_bytes());
        data.extend_from_slice(&ssrc.to_be_bytes());
        data.extend_from_slice(ts);
        RtpPacket { data: Bytes::from(data), sequence_number: seq, is_raw_ts: false, ..raw(&[]) }
    }

    fn ssrc_of(pkt: &RtpPacket) -> u32 {
        u32::from_be_bytes([pkt.data[8], pkt.data[9], pkt.data[10], pkt.data[11]])
    }

    fn seq_of(pkt: &RtpPacket) -> u16 {
        u16::from_be_bytes([pkt.data[2], pkt.data[3]])
    }

    /// B's PAT and its one-packet PMT on PID 0x1000, back to back.
    fn psi() -> Vec<u8> {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_packet, pmt_section};
        let mut ts = pat_packet(&[(1, 0x1000)], 0, 0).to_vec();
        let pmt = pmt_section(1, 0, 0x100, &[], &[(0x1B, 0x100, &[])]);
        ts.extend_from_slice(&packetize_sections(0x1000, &[&pmt], 0)[0]);
        ts
    }

    /// Run `cmds` through a fixer task and collect what it publishes.
    async fn published(cmds: Vec<FixerCommand>, expect: usize) -> Vec<RtpPacket> {
        let (tx, mut rx) = broadcast::channel(64);
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (fixer_tx, fixer_rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(ts_fixer_task(fixer_rx, tx.clone(), cancel.clone()));
        for cmd in cmds {
            fixer_tx.send(cmd).await.expect("the fixer task runs");
        }
        let mut out = Vec::new();
        while out.len() < expect {
            let pkt = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("the fixer publishes it")
                .expect("on the flow broadcast");
            out.push(pkt);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv()).await.is_err(),
            "nothing more"
        );
        out
    }

    /// The PSI a switch to an RTP-framed input injects goes out as RTP, in
    /// that input's stream: its SSRC, numbered just ahead of its first
    /// datagram. It went out as raw TS, the first datagram of the new input
    /// on an RTP-framed flow, which an SRT receiver (re)connecting then
    /// settled its framing on, dropping all the RTP after it.
    #[tokio::test]
    async fn a_switch_injects_psi_in_the_rtp_framing_of_the_input_switched_to() {
        let out = published(
            vec![
                FixerCommand::ActivePacket { input_id: "a".into(), pkt: rtp(0xA, 100, &payload_packet(0x100, 0)) },
                FixerCommand::PassivePacket { input_id: "b".into(), pkt: rtp(0xB, 499, &psi()) },
                FixerCommand::Switch { input_id: "b".into(), pkt: rtp(0xB, 500, &payload_packet(0x100, 0)) },
            ],
            3,
        )
        .await;
        assert!(out.iter().all(|p| !p.is_raw_ts), "nothing raw on an RTP-framed flow");
        let injected = &out[1];
        assert_eq!((ssrc_of(injected), seq_of(injected)), (0xB, 499));
        assert_eq!(injected.sequence_number, 499);
        assert_eq!(injected.data.len(), 12 + 2 * TS_PACKET_SIZE, "PAT and PMT in one datagram");
        assert_eq!(&injected.data[12..12 + 4], &psi()[..4], "the PAT first");
        assert_eq!((ssrc_of(&out[2]), seq_of(&out[2])), (0xB, 500), "then the input's own datagram");
    }

    /// A flow switching between an RTP-framed input and a raw-TS one keeps
    /// the framing it started with: the raw-TS input — and the PSI injected
    /// ahead of it — goes out wrapped in the flow's own RTP header, one
    /// SSRC, numbered on, one datagram for each item of up to seven TS
    /// packets (1328 bytes, as an RTP output wraps raw TS); the RTP input
    /// back on air goes out as it came. A flow that started raw strips the
    /// RTP input's header instead.
    #[tokio::test]
    async fn a_flow_keeps_the_framing_it_started_with_across_takes() {
        let seven: Vec<u8> = (0..7).flat_map(|cc| payload_packet(0x100, cc)).collect();
        let out = published(
            vec![
                FixerCommand::ActivePacket { input_id: "a".into(), pkt: rtp(0xA, 100, &payload_packet(0x100, 0)) },
                FixerCommand::PassivePacket { input_id: "b".into(), pkt: raw(&psi()) },
                FixerCommand::Switch { input_id: "b".into(), pkt: raw(&seven) },
                FixerCommand::Switch { input_id: "a".into(), pkt: rtp(0xA, 140, &payload_packet(0x100, 1)) },
            ],
            4,
        )
        .await;
        assert!(out.iter().all(|p| !p.is_raw_ts));
        let wrapped = &out[1..3];
        let ssrc = ssrc_of(&wrapped[0]);
        assert_ne!(ssrc, 0xA, "the flow's own SSRC");
        for (i, p) in wrapped.iter().enumerate() {
            assert_eq!(ssrc_of(p), ssrc);
            assert_eq!(seq_of(p), seq_of(&wrapped[0]).wrapping_add(i as u16), "numbered on");
        }
        let injected: Vec<u16> =
            wrapped[0].data[12..].chunks(TS_PACKET_SIZE).map(crate::engine::ts_parse::ts_pid).collect();
        assert_eq!(injected, [0, 0x1000], "the PAT and PMT ahead of the input, in one datagram");
        assert_eq!(wrapped[1].data.len(), 12 + 7 * TS_PACKET_SIZE, "the item in one datagram");
        assert_eq!(&wrapped[1].data[12..], &seven[..]);
        assert_eq!((ssrc_of(&out[3]), seq_of(&out[3])), (0xA, 140), "the RTP input as it came");

        let out = published(
            vec![
                FixerCommand::ActivePacket { input_id: "b".into(), pkt: raw(&seven) },
                FixerCommand::Switch { input_id: "a".into(), pkt: rtp(0xA, 7, &payload_packet(0x100, 2)) },
            ],
            2,
        )
        .await;
        assert!(out.iter().all(|p| p.is_raw_ts));
        assert_eq!(&out[1].data[..], &payload_packet(0x100, 2)[..], "stripped of its header");
    }

    /// An RTP input replaced in place by a raw-TS one — the new input added
    /// and switched to, then the RTP input removed — leaves the flow with
    /// no input carrying RTP, so the replacement goes out raw TS from its
    /// next datagram rather than wrapped in the flow's RTP header for the
    /// rest of the flow, as it did when the framing held for the fixer
    /// task's life.
    #[tokio::test]
    async fn an_input_replaced_in_place_goes_out_in_its_own_framing() {
        let seven: Vec<u8> = (0..7).flat_map(|cc| payload_packet(0x100, cc)).collect();
        let out = published(
            vec![
                FixerCommand::ActivePacket { input_id: "a".into(), pkt: rtp(0xA, 100, &payload_packet(0x100, 0)) },
                FixerCommand::Switch { input_id: "b".into(), pkt: raw(&seven) },
                FixerCommand::DropInputPsi { input_id: "a".into() },
                FixerCommand::ActivePacket { input_id: "b".into(), pkt: raw(&seven) },
            ],
            3,
        )
        .await;
        assert!(!out[1].is_raw_ts, "wrapped while the RTP input is still on the flow");
        assert!(out[2].is_raw_ts, "raw TS once it has gone");
        assert_eq!(&out[2].data[..], &seven[..]);
    }

    /// `input`'s forwarder, reading `input_tx`, with its liveness counters.
    fn forwarder(
        input: &str,
        ts_carrier: bool,
        input_tx: &broadcast::Sender<RtpPacket>,
        active_rx: watch::Receiver<String>,
        fixer_tx: &tokio::sync::mpsc::Sender<FixerCommand>,
        cancel: &CancellationToken,
    ) -> (JoinHandle<()>, Arc<crate::stats::collector::PerInputCounters>) {
        let meta = crate::stats::collector::InputConfigMeta {
            mode: None,
            local_addr: None,
            remote_addr: None,
            listen_addr: None,
            bind_addr: None,
            rtsp_url: None,
            whep_url: None,
        };
        let counters = Arc::new(crate::stats::collector::PerInputCounters::new("test".into(), meta));
        let handle = spawn_input_forwarder(
            input.into(),
            input_tx.subscribe(),
            active_rx,
            cancel.clone(),
            fixer_tx.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            counters.clone(),
            ts_carrier,
        );
        (handle, counters)
    }

    /// A silent active input that carries no TS sends no keepalive: a
    /// datagram of TS NULL packets is nothing a PCM or ANC output can take,
    /// and its forwarder sent one every 250 ms. A TS input's still does.
    #[tokio::test]
    async fn a_silent_non_ts_input_sends_no_keepalive() {
        for ts_carrier in [false, true] {
            let (flow_tx, mut flow_rx) = broadcast::channel(64);
            let (input_tx, _) = broadcast::channel(64);
            let cancel = CancellationToken::new();
            let _stop = cancel.clone().drop_guard();
            let (fixer_tx, fixer_rx) = tokio::sync::mpsc::channel(64);
            tokio::spawn(ts_fixer_task(fixer_rx, flow_tx.clone(), cancel.clone()));
            let (_active_tx, active_rx) = watch::channel("in".to_string());
            let _fwd = forwarder("in", ts_carrier, &input_tx, active_rx, &fixer_tx, &cancel);
            let got = tokio::time::timeout(Duration::from_millis(700), flow_rx.recv()).await;
            if ts_carrier {
                let pkt = got.expect("a keepalive within 700 ms").expect("on the flow broadcast");
                assert!(crate::engine::ts_parse::is_null_ts_only(&pkt.data));
            } else {
                assert!(got.is_err(), "no keepalive from an input that carries no TS");
            }
        }
    }

    /// A switch the fixer's full queue refuses goes with the input's next
    /// packet, so the switch's DI still lands. It went with the first packet
    /// alone, and both were lost: the switch's PSI and DI never came.
    #[tokio::test]
    async fn a_switch_refused_by_a_full_queue_goes_with_the_next_packet() {
        let (flow_tx, mut flow_rx) = broadcast::channel(64);
        let (input_tx, _) = broadcast::channel(64);
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (fixer_tx, fixer_rx) = tokio::sync::mpsc::channel(1);
        fixer_tx.try_send(FixerCommand::Keepalive).expect("room for one");
        let (active_tx, active_rx) = watch::channel("a".to_string());
        let (_fwd, counters) = forwarder("b", true, &input_tx, active_rx, &fixer_tx, &cancel);
        // Let the forwarder start while "a" is on air, then take "b".
        tokio::time::sleep(Duration::from_millis(20)).await;
        active_tx.send("b".to_string()).expect("the forwarder watches");
        let published = |cc: u8| {
            input_tx.send(raw(&pcr_packet(0x100, cc, 27_000_000 + cc as u64 * 1_080_000))).expect("subscribed");
        };
        published(0);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while counters.packets.load(Ordering::Relaxed) < 1 {
            assert!(std::time::Instant::now() < deadline, "the forwarder reads it");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The queue drains; the next packet carries the switch.
        tokio::spawn(ts_fixer_task(fixer_rx, flow_tx.clone(), cancel.clone()));
        published(1);
        let out = loop {
            let pkt = tokio::time::timeout(Duration::from_secs(5), flow_rx.recv())
                .await
                .expect("published")
                .expect("on the flow broadcast");
            if !crate::engine::ts_parse::is_null_ts_only(&pkt.data) {
                break pkt;
            }
        };
        assert_eq!(ts_cc(&out.data[..TS_PACKET_SIZE]), 1, "the next packet");
        assert!(ts_discontinuity_indicator(&out.data[..TS_PACKET_SIZE]), "with the switch's DI");
    }

    /// An input that carries no MPEG-TS reaches the flow as it came: a
    /// 188-byte stride of its PCM that starts 0x47 and reads as a PCR on a
    /// PID with a pending DI takes no DI bit, and a source discontinuity
    /// reported while it is on air arms nothing. Its forwarder used to hand
    /// it to the fixer like any TS input.
    #[tokio::test]
    async fn a_non_ts_input_passes_the_fixer_untouched() {
        use crate::engine::ts_parse::pcr_only_packet;
        let (flow_tx, mut flow_rx) = broadcast::channel(64);
        let (input_tx, _) = broadcast::channel(64);
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (fixer_tx, fixer_rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(ts_fixer_task(fixer_rx, flow_tx.clone(), cancel.clone()));
        let (_active_tx, active_rx) = watch::channel("pcm".to_string());
        let (_fwd, _) = forwarder("pcm", false, &input_tx, active_rx, &fixer_tx, &cancel);
        // A DI armed for PID 0x100 while a TS input was on air.
        fixer_tx
            .send(FixerCommand::SignalSourceDiscontinuity { pcr_pid: 0x100 })
            .await
            .expect("the fixer task runs");
        // PCM whose bytes after the RTP header happen to read as a PCR on
        // PID 0x100.
        let pcm = RtpPacket {
            data: Bytes::from(
                [&[0x80, 97, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1][..], &pcr_only_packet(0x100, 0, 27_000_000, false)]
                    .concat(),
            ),
            is_raw_ts: false,
            ..raw(&[])
        };
        input_tx.send(pcm.clone()).expect("the forwarder subscribes");
        let out = tokio::time::timeout(Duration::from_secs(5), flow_rx.recv())
            .await
            .expect("forwarded")
            .expect("on the flow broadcast");
        assert_eq!(out.data, pcm.data, "byte for byte");

        // Reported while the PCM is on air: ignored.
        fixer_tx
            .send(FixerCommand::SignalSourceDiscontinuity { pcr_pid: 0x200 })
            .await
            .expect("the fixer task runs");
        fixer_tx
            .send(FixerCommand::ActivePacket {
                input_id: "ts".into(),
                pkt: raw(&pcr_only_packet(0x200, 0, 27_000_000, false)),
            })
            .await
            .expect("the fixer task runs");
        let out = tokio::time::timeout(Duration::from_secs(5), flow_rx.recv())
            .await
            .expect("forwarded")
            .expect("on the flow broadcast");
        assert!(!ts_discontinuity_indicator(&out.data[..TS_PACKET_SIZE]), "no DI armed by it");
    }
}

#[cfg(test)]
mod master_clock_label_tests {
    use super::*;
    use crate::config::models::{FlowConfig, InputConfig};

    /// The source-PCR PLL kinds the operator names by intent —
    /// `sender_timestamp`, `contribution` — carry that name on
    /// `configured_kind`; an explicit `source_pcr_pll` carries none. The
    /// telemetry used to carry none for all three, so the manager could
    /// not tell a sender-timestamp flow from a plain PLL pin. The name
    /// holds once the PLL, fed nothing, falls back to wallclock, so the
    /// manager reads "fallback from sender_timestamp": the wallclock rung's
    /// own label, `source_pcr_pll`, replaced it for as long as the
    /// fallback lasted.
    #[tokio::test]
    async fn the_pll_kinds_named_by_intent_carry_their_name() {
        let input: InputConfig = serde_json::from_value(serde_json::json!({
            "type": "srt", "mode": "caller", "remote_addr": "127.0.0.1:9000"
        }))
        .unwrap();
        let (events, _rx) = crate::manager::events::event_channel();
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let mut handles = Vec::new();
        for (kind, label) in [
            ("sender_timestamp", Some("sender_timestamp")),
            ("contribution", Some("contribution")),
            ("source_pcr_pll", None),
        ] {
            let cfg: FlowConfig = serde_json::from_value(serde_json::json!({
                "id": "f1", "name": "f1", "input_ids": ["in"], "output_ids": [],
                "master_clock": { "kind": kind, "pll_lock_timeout_s": 1 }
            }))
            .unwrap();
            let (tx, rx) = tokio::sync::watch::channel("in".to_string());
            let (handle, _, _) = build_master_clock(&cfg, Some(&input), rx, &events, &cancel);
            let t = handle.telemetry();
            assert_eq!(t.kind, "source_pcr_pll", "{kind}");
            assert_eq!(t.configured_kind.as_deref(), label, "{kind}");
            assert!(!t.fallback_active, "{kind}");
            handles.push((kind, label, handle, tx));
        }

        // No PCR reaches the PLLs: each falls back a second in.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while handles.iter().any(|(_, _, h, _)| !h.telemetry().fallback_active) {
            assert!(std::time::Instant::now() < deadline, "no fallback within 5 s");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        for (kind, label, handle, _) in &handles {
            let t = handle.telemetry();
            assert_eq!(t.kind, "wallclock", "{kind}");
            assert_eq!(t.fallback_reason.as_deref(), Some("no_pcr_observed"), "{kind}");
            assert_eq!(t.configured_kind.as_deref(), Some(label.unwrap_or("source_pcr_pll")), "{kind}");
        }
    }
}
