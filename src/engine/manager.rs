// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use anyhow::{Result, bail};
use dashmap::DashMap;

use crate::config::models::{OutputConfig, ResolvedFlow, ResourceLimitAction};
use crate::manager::events::{Event, EventSender, EventSeverity, category};
use crate::stats::collector::StatsCollector;

use super::flow::FlowRuntime;
use super::packet::RtpPacket;
use super::resource_monitor::SystemResourceState;
use super::ts_es_bus::NodeEsBus;
use super::ts_psi_catalog::PsiCatalogStore;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Central coordinator for the lifecycle of all media flows in the system.
///
/// `FlowManager` owns a concurrent map of [`FlowRuntime`] instances keyed by
/// their unique flow ID. It is the single entry point that the REST API layer
/// calls to create, stop, inspect, or mutate running flows.
///
/// Internally, each flow is reference-counted (`Arc<FlowRuntime>`) so that
/// the manager can hand out references without holding a lock across async
/// boundaries. The underlying [`DashMap`] provides lock-free concurrent reads
/// and fine-grained per-shard write locks, making it safe to call methods from
/// multiple Tokio tasks simultaneously (e.g., concurrent REST requests).
///
/// # Thread Safety
///
/// All public methods are `&self` and can be called concurrently. Flow
/// creation and destruction are serialized per flow ID by the `DashMap` shard
/// lock, so duplicate flow IDs are detected atomically.
pub struct FlowManager {
    /// Active flow runtimes, keyed by flow_id.
    /// Uses `DashMap` for lock-free concurrent reads and fine-grained write locks.
    flows: DashMap<String, Arc<FlowRuntime>>,
    /// Flows currently inside `destroy_flow`, i.e. removed from `flows` but
    /// still stopping.
    ///
    /// `destroy_flow` removes the entry BEFORE awaiting `stop()`, which awaits
    /// up to 5 s per output handle plus 5 s per input handle plus 5 s per
    /// forwarder, sequentially — a 3-output/2-input flow can be absent from the
    /// registry for tens of seconds. WS commands are `tokio::spawn`ed per frame
    /// and so overlap freely, and inside that window a concurrent command could
    /// not tell "this flow does not exist" from "this flow is mid-restart".
    /// Both silently succeeded on a runtime that adopted nothing (issue #88).
    ///
    /// A separate set rather than a state enum on `flows` deliberately: the
    /// registry stays exactly the lock-free `DashMap<String, Arc<FlowRuntime>>`
    /// every hot path already reads, and this is consulted only by control-plane
    /// commands that are about to refuse.
    stopping: DashMap<String, ()>,
    /// Global stats collector shared across all flows; each flow registers
    /// itself here on creation and unregisters on destruction.
    stats: Arc<StatsCollector>,
    /// Whether ffmpeg is available on this device (detected at startup).
    /// Used to gate optional thumbnail generation per flow.
    ffmpeg_available: bool,
    /// Event sender for forwarding operational events to the manager.
    event_sender: EventSender,
    /// System resource state — read for flow gating when resources are critical.
    resource_state: Arc<SystemResourceState>,
    /// Action to take when resources are critical. `None` or `Alarm` = no gating.
    resource_action: Option<ResourceLimitAction>,
    /// Static hardware capabilities — read for HW-encoder oversubscription
    /// checks at flow start. `None` on builds where the probe didn't run
    /// (legacy startup paths / tests). Soft warning only, never blocks
    /// flow creation.
    static_caps: Option<Arc<crate::engine::hardware_probe::StaticCapabilities>>,
    /// Per-edge runtime registry that tracks which `(device, audio_device)`
    /// physical display output is currently held. When two flows target
    /// the same pair, the second parks here until the holder releases.
    /// Only built into the FlowManager on hosts where the `display`
    /// feature is enabled (Linux + the `display` Cargo feature).
    #[cfg(all(feature = "display", target_os = "linux"))]
    display_claim_registry: Arc<crate::display::claim_registry::DisplayClaimRegistry>,
    /// WebRTC session registry. Held so flow lifecycle (destroy + WHIP
    /// hot-remove) can clean up the per-flow signalling channels +
    /// session sessions. `None` on builds without the `webrtc` feature.
    /// Optional even with the feature on because the registry is
    /// constructed at the HTTP server layer; not all entry points wire
    /// it through (e.g. `tests` and `examples` that exercise the engine
    /// in isolation).
    #[cfg(feature = "webrtc")]
    webrtc_sessions:
        Option<Arc<crate::api::webrtc::registry::WebrtcSessionRegistry>>,
    /// Node-wide elementary-stream bus. Shared `Arc` across every
    /// assembled flow on the edge — passthrough flows never touch it.
    /// Channels are keyed by `(input_id, source_pid)`; input IDs are
    /// globally unique on the node so the key shape already covers the
    /// node-wide scope. Owned here so that — once assignment uniqueness
    /// is lifted in Phase 2 of the PES Switch redesign — multiple flows
    /// can subscribe to the same input's ES channels without spawning
    /// duplicate demuxers.
    node_es_bus: Arc<NodeEsBus>,
    /// Per-input node-wide broadcast publishers (PES Switch Phase 2.1).
    /// One entry per running input on the node, keyed by `input_id`
    /// (globally unique). The owning flow's input task publishes onto
    /// the [`NodeInputPublisher::sender`]; any consumer on the node —
    /// the flow's own forwarder, a sibling flow's assembly slot, or a
    /// shared `TsEsDemuxer` — subscribes via [`Self::subscribe_input`].
    ///
    /// Lifecycle: registered by `FlowRuntime::start` for every input
    /// it owns; unregistered on flow stop. Cross-flow references go
    /// inactive when the owning flow stops (subscribers see
    /// `RecvError::Closed` on the next `recv()`) — graceful degrade
    /// that mirrors the operator-facing "this input is offline"
    /// state, not a panic.
    input_publishers: DashMap<String, Arc<NodeInputPublisher>>,
    /// The last [`NodeInputPublisher::generation`] handed out, node-wide.
    publisher_generation: AtomicU64,
    /// Refcounted per-input `TsEsDemuxer` registry (PES Switch
    /// Phase 2.1). When a flow's assembly references `input_id`, it
    /// calls [`Self::acquire_demuxer`] which returns a
    /// [`DemuxerHandle`]: spawns the demuxer task on first reference,
    /// increments refcount on subsequent references. Drop on
    /// `DemuxerHandle` decrements; the task exits when the count
    /// reaches zero. This is the single point that prevents the
    /// duplicate-demuxer / duplicate-bus-publish bug when two flows
    /// both reference the same input on the node.
    demuxers: DashMap<String, Arc<DemuxerSlot>>,
    /// The receive hold each input on the node last started with, which
    /// seq-aware Hitless mergers follow for their legs' lag, whichever flow
    /// owns the legs' inputs.
    leg_holds: Arc<crate::engine::ts_es_hitless::LegHoldRegistry>,
}

/// One node-wide publisher entry for a running input. Held by every
/// consumer that wants this input's bytes via [`FlowManager::subscribe_input`].
pub struct NodeInputPublisher {
    /// Stable per-input handle so consumers can `.subscribe()` for a
    /// fresh `broadcast::Receiver`. Cloned freely; the underlying
    /// channel is bounded so a slow consumer drops, never blocks.
    pub sender: broadcast::Sender<RtpPacket>,
    /// Per-input PSI (PAT/PMT) catalogue store. Created here so the
    /// catalogue can be reached node-wide via [`FlowManager::psi_catalog_for_input`]
    /// for cross-flow Essence-slot resolution (PES Switch Phase 2.2b).
    /// The owning flow's PSI observer task writes to this store; both
    /// the owning flow's [`crate::stats::collector::PerInputCounters`]
    /// and any foreign flow's assembler resolver hold an `Arc` clone
    /// and read the same snapshot. Non-TS inputs spawn no observer
    /// (gated on `InputConfig::is_ts_carrier`); the store stays empty.
    pub psi_catalog: Arc<PsiCatalogStore>,
    /// Which registration this is: every [`FlowManager::register_input_publisher`]
    /// takes a new one, larger than any before it on the node. A demuxer
    /// records the one it subscribed to ([`DemuxerSlot::generation`]), and
    /// the flow that registered it the one it may unregister
    /// ([`FlowManager::unregister_input_publisher`]).
    pub generation: u64,
}

/// What [`FlowManager::register_input_publisher`] hands the flow starting
/// the input.
pub struct PublisherRegistration {
    /// The input's PSI catalogue, kept across registrations of the input.
    pub psi_catalog: Arc<PsiCatalogStore>,
    /// The registration's [`NodeInputPublisher::generation`], which the flow
    /// keeps to unregister this registration and no later one.
    pub generation: u64,
}

/// A running flow holding what another flow's input needs to start, as
/// [`FlowManager::input_held_elsewhere`] finds it: the flow, and its input
/// of the same id or binding the same address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputHolder {
    pub flow_id: String,
    pub input_id: String,
}

/// One node-wide refcounted `TsEsDemuxer` task. The owning
/// [`FlowManager`] keeps an `Arc<DemuxerSlot>` in [`FlowManager::demuxers`];
/// each [`DemuxerHandle`] handed to a flow holds its own clone of the
/// `Arc`, and `Drop::drop` on the handle decrements `refcount`. When
/// the count hits zero the slot's `cancel` token is fired and the
/// demuxer task wakes up + exits.
pub struct DemuxerSlot {
    /// Demuxer task handle. Kept for completeness; in production the
    /// task watches `cancel` rather than being explicitly joined.
    #[allow(dead_code)]
    join: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// Cancellation token. Fired when `refcount` reaches zero so the
    /// demuxer task exits cleanly without leaking subscribers.
    cancel: CancellationToken,
    /// Live subscriber count. Atomically incremented when a
    /// [`DemuxerHandle`] is created; decremented in `Drop::drop`.
    /// When this transitions from `1` to `0`, the slot fires
    /// `cancel` to terminate the underlying task. Tracked
    /// independently of `Arc::strong_count` because the slot itself
    /// is kept alive in the `FlowManager::demuxers` map while any
    /// consumer holds a handle.
    refcount: AtomicUsize,
    /// Input ID this demuxer is fed by. Persisted on the slot for
    /// the cleanup path on `release_demuxer`.
    input_id: String,
    /// The [`NodeInputPublisher::generation`] of the publisher the task
    /// subscribed to: the only one it ever reads.
    generation: u64,
}

/// RAII handle returned by [`FlowManager::acquire_demuxer`]. Dropping
/// it decrements the slot's refcount; when the last handle drops, the
/// underlying demuxer task is cancelled and removed from
/// [`FlowManager::demuxers`].
pub struct DemuxerHandle {
    slot: Arc<DemuxerSlot>,
    manager: std::sync::Weak<FlowManager>,
}

impl DemuxerHandle {
    /// A token cancelled once this demuxer has stopped: its last holder let
    /// it go, its input's publisher went away (an owning flow that stopped
    /// or restarted), which ends the task for good, or another publisher of
    /// its input registered ([`FlowManager::register_input_publisher`]).
    pub fn stopped(&self) -> CancellationToken {
        self.slot.cancel.clone()
    }
}

impl Drop for DemuxerHandle {
    fn drop(&mut self) {
        // `fetch_sub` returns the previous value — `1` means we just
        // decremented to zero and own the cleanup.
        let prev = self.slot.refcount.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            self.slot.cancel.cancel();
            if let Some(manager) = self.manager.upgrade() {
                // Remove the slot from the map so a subsequent
                // `acquire_demuxer` for the same input spawns a fresh
                // demuxer rather than reusing a cancelled one.
                //
                // By identity, not by key: between our `fetch_sub` above
                // and this removal a concurrent `acquire_demuxer` may have
                // installed a *successor* slot under the same input id.
                // Removing by key alone would evict that live demuxer,
                // which this handle never owned. The predicate runs under
                // the shard write lock, so the test and the removal are
                // atomic.
                manager
                    .demuxers
                    .remove_if(&self.slot.input_id, |_, v| Arc::ptr_eq(v, &self.slot));
            }
        }
    }
}


/// Clears a flow's `stopping` mark when the teardown leaves scope.
///
/// A guard rather than a bare `remove` at the end of `destroy_flow` because
/// `runtime.stop()` sits between the two, and a panic or an early return there
/// would otherwise leave the flow permanently marked stopping — which every
/// control-plane command would then refuse, turning a transient window into a
/// permanent one.
struct StoppingGuard<'a> {
    flows: &'a DashMap<String, ()>,
    flow_id: &'a str,
}

impl Drop for StoppingGuard<'_> {
    fn drop(&mut self) {
        self.flows.remove(self.flow_id);
    }
}

impl FlowManager {
    /// Create a new `FlowManager` with no active flows.
    ///
    /// The provided [`StatsCollector`] is shared with every flow that is
    /// subsequently created, allowing the stats subsystem to aggregate
    /// metrics across all flows.
    pub fn new(
        stats: Arc<StatsCollector>,
        ffmpeg_available: bool,
        event_sender: EventSender,
        resource_state: Arc<SystemResourceState>,
        resource_action: Option<ResourceLimitAction>,
        static_caps: Option<Arc<crate::engine::hardware_probe::StaticCapabilities>>,
        #[cfg(all(feature = "display", target_os = "linux"))]
        display_claim_registry: Arc<crate::display::claim_registry::DisplayClaimRegistry>,
        #[cfg(feature = "webrtc")]
        webrtc_sessions: Option<
            Arc<crate::api::webrtc::registry::WebrtcSessionRegistry>,
        >,
    ) -> Self {
        Self {
            flows: DashMap::new(),
            stopping: DashMap::new(),
            stats,
            ffmpeg_available,
            event_sender,
            resource_state,
            resource_action,
            static_caps,
            #[cfg(all(feature = "display", target_os = "linux"))]
            display_claim_registry,
            #[cfg(feature = "webrtc")]
            webrtc_sessions,
            node_es_bus: Arc::new(NodeEsBus::new()),
            input_publishers: DashMap::new(),
            publisher_generation: AtomicU64::new(0),
            demuxers: DashMap::new(),
            leg_holds: Default::default(),
        }
    }

    /// The node's record of the receive hold each input started with
    /// ([`crate::engine::ts_es_hitless::LegHoldRegistry`]).
    pub fn leg_holds(&self) -> Arc<crate::engine::ts_es_hitless::LegHoldRegistry> {
        self.leg_holds.clone()
    }

    /// Accessor for the WebRTC session registry (if wired). Used by
    /// `FlowRuntime::remove_input` to unregister WHIP-server inputs
    /// without going through the WS-layer plumbing.
    #[cfg(feature = "webrtc")]
    pub fn webrtc_sessions(
        &self,
    ) -> Option<&Arc<crate::api::webrtc::registry::WebrtcSessionRegistry>> {
        self.webrtc_sessions.as_ref()
    }

    /// Get a clone of the node-wide elementary-stream bus handle. Used
    /// by `FlowRuntime::start` so assembled flows share one bus across
    /// the node; passthrough flows never call this. Phase 2 of the PES
    /// Switch redesign will use this accessor from non-create_flow
    /// paths (e.g. cross-flow assembly editor + node-wide demuxer
    /// registry); today only `create_flow` references the field.
    #[allow(dead_code)]
    pub fn node_es_bus(&self) -> Arc<NodeEsBus> {
        Arc::clone(&self.node_es_bus)
    }

    /// Register the broadcast publisher for an input that's about to
    /// start running on this node. Called by `FlowRuntime::start` once
    /// it has created the input's per-input broadcast channel; gives
    /// node-wide consumers (cross-flow assembly slots, the shared
    /// `TsEsDemuxer` registry, foreign-flow Essence resolvers) a way
    /// to attach without re-creating the channel.
    ///
    /// Returns the per-input [`PsiCatalogStore`] so the caller can pass
    /// the same `Arc` to its `PerInputCounters` (so the per-flow
    /// snapshot path keeps using the catalogue) and to its PSI observer
    /// task. Reusing an existing entry's catalogue lets the input
    /// publisher be re-registered without losing PSI history; in
    /// today's single-owner reality this path is taken only after a
    /// flow restart on the same input. Returns as well the registration's
    /// generation, which the caller hands back to
    /// [`Self::unregister_input_publisher`]: a flow takes out only its own
    /// registration, never one another flow has made since.
    ///
    /// Idempotent on the publisher slot: re-registering an `input_id`
    /// replaces the previous broadcast `Sender` so cross-flow
    /// consumers attaching afterwards see the new owner's bytes.
    ///
    /// The input's demuxer, if one runs on an earlier publisher, is ended
    /// here ([`DemuxerHandle::stopped`]): it reads that publisher alone and
    /// can never follow, and its own task may not see the old channel close
    /// for a while yet — not until the last of the old run's senders goes,
    /// which a slow input task can hold past its flow's stop. Left running
    /// until then, it would be taken for live by the next consumer of the
    /// input and by every holder judging whether to take it again.
    #[allow(dead_code)]
    pub fn register_input_publisher(
        &self,
        input_id: &str,
        sender: broadcast::Sender<RtpPacket>,
    ) -> PublisherRegistration {
        // `entry` keeps it atomic against concurrent register calls for
        // the same input id (e.g. a flow stop+restart racing), and the
        // generation taken under it orders them.
        let (psi_catalog, generation) = {
            let entry = self
                .input_publishers
                .entry(input_id.to_string())
                .and_modify(|existing| {
                    let psi = Arc::clone(&existing.psi_catalog);
                    *existing = Arc::new(NodeInputPublisher {
                        sender: sender.clone(),
                        psi_catalog: psi,
                        generation: self.publisher_generation.fetch_add(1, Ordering::AcqRel) + 1,
                    });
                })
                .or_insert_with(|| {
                    Arc::new(NodeInputPublisher {
                        sender: sender.clone(),
                        psi_catalog: Arc::new(PsiCatalogStore::new()),
                        generation: self.publisher_generation.fetch_add(1, Ordering::AcqRel) + 1,
                    })
                });
            (Arc::clone(&entry.value().psi_catalog), entry.value().generation)
        };
        // Taken once the publisher entry is let go: `acquire_demuxer` holds
        // a demuxer entry while it reads the publishers, so holding both
        // here the other way round could deadlock. A demuxer built from
        // this publisher meanwhile has its generation, and is left alone.
        let stale = self
            .demuxers
            .get(input_id)
            .map(|slot| Arc::clone(slot.value()))
            .filter(|slot| slot.generation < generation);
        if let Some(slot) = stale {
            slot.cancel.cancel();
        }
        PublisherRegistration {
            psi_catalog,
            generation,
        }
    }

    /// An input's publisher has come up — its flow started it, started it
    /// again, or swapped it in — and the owner's own demuxer of it, if the
    /// owner runs one, is attached: every running assembled flow whose plan
    /// reads the input and holds no live demuxer of it takes one
    /// ([`FlowRuntime::take_foreign_demuxers`]). Without this an assembled
    /// flow started before its input-host flow, or one whose host restarted
    /// (which ends the demuxer it held: [`Self::register_input_publisher`]),
    /// kept its slots on the input dark until its next plan swap.
    ///
    /// On a task of its own, off the input's start, which takes no lock and
    /// may run inside one. A flow starting at the same time, not yet among
    /// the running flows, takes what it missed once it is
    /// ([`Self::create_flow`]).
    ///
    /// `owner`, the flow that started the input, is passed over: what its
    /// plan reads of its own inputs it reads through its own demuxer. Asked,
    /// it could not yet tell the input for its own, since a hot add records
    /// it among the flow's inputs only once it has started, and would take a
    /// second hold of its demuxer as another flow's.
    pub fn input_publisher_started(self: &Arc<Self>, input_id: &str, owner: &str) {
        let manager = Arc::downgrade(self);
        let input_id = input_id.to_string();
        let owner = owner.to_string();
        tokio::spawn(async move {
            let Some(manager) = manager.upgrade() else {
                return;
            };
            let running: Vec<Arc<FlowRuntime>> = manager
                .flows
                .iter()
                .filter(|flow| *flow.key() != owner)
                .map(|flow| Arc::clone(flow.value()))
                .collect();
            drop(manager);
            for flow in running {
                flow.take_foreign_demuxers(Some(&input_id)).await;
            }
        });
    }

    /// Unregister an input's publisher when the owning flow stops or lets
    /// the input go: the registration of `generation`, the one
    /// [`Self::register_input_publisher`] gave that flow, and no other.
    /// Another flow may have registered the input since — a whole-config
    /// push moving it from one flow to another, a flow taking it on while the
    /// flow giving it up still ran it — and a late removal by the first must
    /// not take out the publisher of the second, which every consumer of the
    /// input on the node looks up. Idempotent. Up to 0.119.0 any removal took
    /// out whatever was registered under the id (edge#244).
    pub fn unregister_input_publisher(&self, input_id: &str, generation: u64) {
        self.input_publishers
            .remove_if(input_id, |_, publisher| publisher.generation == generation);
    }

    /// Subscribe to a node-wide input's broadcast channel. Returns
    /// `None` when the input isn't running on this node — caller
    /// should treat that as "input offline" rather than a fatal error.
    #[allow(dead_code)]
    pub fn subscribe_input(&self, input_id: &str) -> Option<broadcast::Receiver<RtpPacket>> {
        self.input_publishers.get(input_id).map(|e| e.value().sender.subscribe())
    }

    /// Look up the per-input PSI catalogue for cross-flow Essence-slot
    /// resolution (PES Switch Phase 2.2b). Returns the same `Arc` the
    /// owning flow holds via its `PerInputCounters`. Returns `None`
    /// when the input isn't running on this node — caller treats that
    /// as the same "no catalogue" state as a TS-bearing input that
    /// hasn't yet emitted a PAT/PMT (resolver bails with
    /// `pid_bus_essence_no_catalogue`).
    #[allow(dead_code)]
    pub fn psi_catalog_for_input(&self, input_id: &str) -> Option<Arc<PsiCatalogStore>> {
        self.input_publishers
            .get(input_id)
            .map(|e| Arc::clone(&e.value().psi_catalog))
    }

    /// Acquire a refcounted handle to the node-wide `TsEsDemuxer` for
    /// `input_id`. The first caller spawns the demuxer task via
    /// `spawn_fn`; subsequent callers reuse it. The handle's `Drop`
    /// decrements the refcount; when the last handle drops, the
    /// demuxer task is cancelled and removed from the registry.
    ///
    /// Returns `None` when the demuxer can't be spawned — typically
    /// because the input isn't running (`spawn_fn` returns `None`).
    ///
    /// `spawn_fn` receives the slot's cancel token + the input's
    /// publisher subscriber so the demuxer task can hook up its
    /// upstream + cancellation in one shot. Today's caller is
    /// `flow.rs::finalize_spts_assembler` — the function lives here
    /// so the refcounting + lifecycle stay opaque to flow code.
    #[allow(dead_code)]
    pub fn acquire_demuxer<F>(self: &Arc<Self>, input_id: &str, spawn_fn: F) -> Option<DemuxerHandle>
    where
        F: FnOnce(broadcast::Receiver<RtpPacket>, CancellationToken) -> Option<JoinHandle<()>>,
    {
        // Fast path: existing slot. Use `entry` API to avoid a
        // get-then-insert race when two flows acquire simultaneously.
        //
        // A mapped slot is only reusable while its task is still alive.
        // The demuxer holds a `broadcast::Receiver` derived from ONE
        // specific publisher `Sender`, and `register_input_publisher`
        // *replaces* that sender when an input restarts — an already
        // attached demuxer can never follow. The task therefore cancels
        // its own token on every exit path (see the demuxer consumer in
        // `flow.rs`), `register_input_publisher` cancels it as soon as a
        // newer publisher replaces its own, and a cancelled slot is
        // treated as absent here so
        // the entry is rebuilt against the live publisher. Without this,
        // a slot whose task has exited stays mapped forever and every
        // later consumer of that input adopts the corpse and goes silent.
        let entry = self.demuxers.entry(input_id.to_string());
        let rebuild = |slot: &Arc<DemuxerSlot>| slot.cancel.is_cancelled();
        let slot = match entry {
            dashmap::Entry::Occupied(mut occupied) if rebuild(occupied.get()) => {
                let fresh = Self::spawn_demuxer_slot(self, input_id, spawn_fn)?;
                occupied.insert(Arc::clone(&fresh));
                fresh
            }
            dashmap::Entry::Occupied(occupied) => Arc::clone(occupied.get()),
            dashmap::Entry::Vacant(vacant) => {
                let fresh = Self::spawn_demuxer_slot(self, input_id, spawn_fn)?;
                vacant.insert(Arc::clone(&fresh));
                fresh
            }
        };
        // Bump the refcount BEFORE returning the handle so concurrent
        // Drop of a sibling handle never falsely cancels the task.
        slot.refcount.fetch_add(1, Ordering::AcqRel);
        Some(DemuxerHandle {
            slot,
            manager: Arc::downgrade(self),
        })
    }

    /// Build one demuxer slot: subscribe to the input's *current*
    /// publisher, mint a cancel token, and hand both to `spawn_fn`.
    /// Returns `None` when the input has no publisher registered or the
    /// caller declines to spawn — the two conditions that used to be
    /// folded into `or_try_insert_with`'s `Result<_, ()>`.
    fn spawn_demuxer_slot<F>(
        self: &Arc<Self>,
        input_id: &str,
        spawn_fn: F,
    ) -> Option<Arc<DemuxerSlot>>
    where
        F: FnOnce(broadcast::Receiver<RtpPacket>, CancellationToken) -> Option<JoinHandle<()>>,
    {
        let (rx, generation) = self
            .input_publishers
            .get(input_id)
            .map(|e| (e.value().sender.subscribe(), e.value().generation))?;
        let cancel = CancellationToken::new();
        let join = spawn_fn(rx, cancel.clone())?;
        Some(Arc::new(DemuxerSlot {
            join: tokio::sync::Mutex::new(Some(join)),
            cancel,
            refcount: AtomicUsize::new(0),
            input_id: input_id.to_string(),
            generation,
        }))
    }

    /// Get a clone of the event sender for passing to sub-components.
    /// Retained for use by future sub-components that need to emit events.
    #[allow(dead_code)]
    pub fn event_sender(&self) -> &EventSender {
        &self.event_sender
    }

    /// Whether ffmpeg is available on this device.
    /// Retained as public accessor for thumbnail feature gating.
    #[allow(dead_code)]
    pub fn ffmpeg_available(&self) -> bool {
        self.ffmpeg_available
    }

    /// Return the number of flows that are currently active (running).
    ///
    /// This is a snapshot value; flows may start or stop concurrently.
    pub fn active_flow_count(&self) -> usize {
        self.flows.len()
    }

    /// Sum the per-flow `cost_units` budget consumption across every
    /// running flow. Each `FlowRuntime` carries the units it pays at
    /// start time (computed via `engine::hardware_probe::compute_flow_cost_units`).
    /// Surfaced on `HealthPayload.resource_budget.units_used` so the
    /// manager UI can render `units_used / units_total` percentage.
    pub fn total_cost_units(&self) -> u32 {
        self.flows.iter().map(|r| r.value().cost_units()).sum()
    }

    /// Sum the per-flow hardware-encoder session usage across every
    /// running flow, returning the per-family `HwSessionUsage` block
    /// the manager attaches to `HealthPayload.resource_budget`.
    /// Pairs with the static `hw_session_limits` probe so the manager
    /// UI can render `nvenc_in_use / nvenc_max_sessions` chips and
    /// alarm when usage exceeds capacity.
    ///
    /// Rolls up each flow's `hw_session_usage_live()` — the frozen
    /// creation-time block reconciled against the live decoder label of
    /// its display outputs — so a display output that has demoted (or
    /// MPEG-2-pinned) HW→CPU at runtime stops counting against its decode
    /// family here, keeping both the Resources card and the manager's
    /// oversubscription watchdog honest.
    pub fn total_hw_sessions(&self) -> crate::engine::hardware_probe::HwSessionUsage {
        let mut acc = crate::engine::hardware_probe::HwSessionUsage::default();
        for entry in self.flows.iter() {
            let f = entry.value().hw_session_usage_live();
            acc.nvenc_in_use = acc.nvenc_in_use.saturating_add(f.nvenc_in_use);
            acc.qsv_in_use = acc.qsv_in_use.saturating_add(f.qsv_in_use);
            acc.videotoolbox_in_use = acc
                .videotoolbox_in_use
                .saturating_add(f.videotoolbox_in_use);
            acc.amf_in_use = acc.amf_in_use.saturating_add(f.amf_in_use);
            acc.vaapi_in_use = acc.vaapi_in_use.saturating_add(f.vaapi_in_use);
            acc.rkmpp_in_use = acc.rkmpp_in_use.saturating_add(f.rkmpp_in_use);
            acc.nvenc_in_use_4k = acc.nvenc_in_use_4k.saturating_add(f.nvenc_in_use_4k);
            acc.qsv_in_use_4k = acc.qsv_in_use_4k.saturating_add(f.qsv_in_use_4k);
            acc.amf_in_use_4k = acc.amf_in_use_4k.saturating_add(f.amf_in_use_4k);
            acc.vaapi_in_use_4k = acc.vaapi_in_use_4k.saturating_add(f.vaapi_in_use_4k);
            acc.rkmpp_in_use_4k = acc.rkmpp_in_use_4k.saturating_add(f.rkmpp_in_use_4k);
            acc.nvdec_in_use = acc.nvdec_in_use.saturating_add(f.nvdec_in_use);
            acc.qsv_decode_in_use = acc.qsv_decode_in_use.saturating_add(f.qsv_decode_in_use);
            acc.vaapi_decode_in_use = acc
                .vaapi_decode_in_use
                .saturating_add(f.vaapi_decode_in_use);
            acc.nvdec_in_use_4k = acc.nvdec_in_use_4k.saturating_add(f.nvdec_in_use_4k);
            acc.qsv_decode_in_use_4k = acc
                .qsv_decode_in_use_4k
                .saturating_add(f.qsv_decode_in_use_4k);
            acc.vaapi_decode_in_use_4k = acc
                .vaapi_decode_in_use_4k
                .saturating_add(f.vaapi_decode_in_use_4k);
            acc.rkmpp_decode_in_use = acc
                .rkmpp_decode_in_use
                .saturating_add(f.rkmpp_decode_in_use);
            acc.rkmpp_decode_in_use_4k = acc
                .rkmpp_decode_in_use_4k
                .saturating_add(f.rkmpp_decode_in_use_4k);
        }
        acc
    }

    /// Check if a flow is currently running
    pub fn is_running(&self, flow_id: &str) -> bool {
        self.flows.contains_key(flow_id)
    }

    /// Look up a running flow's [`FlowRuntime`] by id.
    ///
    /// Returns `None` if the flow isn't currently active. Callers get
    /// an `Arc<FlowRuntime>` clone so they can read runtime handles
    /// (e.g. the PID-bus assembler's `plan_tx` for `update_flow_assembly`)
    /// without holding the DashMap shard lock.
    /// Find a running output's stats accumulator by output id, across
    /// every flow.
    ///
    /// Outputs are unique across flows (assignment uniqueness is enforced
    /// at validation), so the first match is the only match. Used by the
    /// control plane to reach per-output shared state — currently the
    /// epoch-lock anchor cell — without threading a second registry
    /// alongside the stats one.
    pub fn output_stats(
        &self,
        output_id: &str,
    ) -> Option<Arc<crate::stats::collector::OutputStatsAccumulator>> {
        self.flows.iter().find_map(|entry| {
            entry
                .value()
                .stats
                .output_stats
                .get(output_id)
                .map(|o| o.value().clone())
        })
    }

    pub fn get_runtime(&self, flow_id: &str) -> Option<Arc<FlowRuntime>> {
        self.flows.get(flow_id).map(|r| r.value().clone())
    }

    /// Snapshot every running flow's `(flow_id, recording_id)` pair for
    /// flows that currently hold a [`crate::replay::writer::RecordingHandle`].
    /// Used by the `list_recordings` dispatcher to decorate orphan-vs-armed
    /// rows and by `delete_recording` to refuse a delete on an armed
    /// recording without scanning the manager DB. The DashMap is iterated
    /// once and the result is materialised before returning, so callers
    /// don't pin shard locks while walking the disk.
    #[cfg(feature = "replay")]
    pub fn flows_with_recording(&self) -> Vec<(String, String)> {
        self.flows
            .iter()
            .filter_map(|r| {
                let flow_id = r.key().clone();
                r.value()
                    .recording_handle
                    .as_ref()
                    .map(|h| (flow_id, h.recording_id.clone()))
            })
            .collect()
    }

    /// Whether [`Self::create_flow`] refuses every start right now: system
    /// resources are critical and `resource_limits.critical_action` is
    /// `gate_flows`. A caller about to stop a running flow in order to start
    /// it again asks first, since the restart would be refused and leave the
    /// flow down. [`Self::add_input`] is gated on the same condition.
    pub fn flow_starts_gated(&self) -> bool {
        self.resource_state.resources_critical.load(Ordering::Relaxed)
            && matches!(self.resource_action, Some(ResourceLimitAction::GateFlows))
    }

    /// Create and start a new media flow from the given configuration.
    ///
    /// This performs the full bring-up sequence:
    /// 1. Validates that no flow with the same ID is already running.
    /// 2. Delegates to [`FlowRuntime::start`] which spawns the input task,
    ///    creates the broadcast channel, and spawns all output tasks.
    /// 3. Inserts the resulting `FlowRuntime` into the active flows map.
    ///
    /// # Errors
    ///
    /// Returns an error if a flow with the same `config.id` is already running
    /// or if the underlying input/output tasks fail to initialize (e.g., socket
    /// bind failure, SRT connection error).
    pub async fn create_flow(self: &Arc<Self>, config: ResolvedFlow) -> Result<Arc<FlowRuntime>> {
        // Gate flow creation when system resources are critical
        if self.flow_starts_gated() {
                self.event_sender.emit_flow_with_details(
                    EventSeverity::Warning,
                    category::SYSTEM_RESOURCES,
                    format!("Flow '{}' creation blocked: system resources critical", config.config.id),
                    &config.config.id,
                    serde_json::json!({"flow_id": config.config.id}),
                );
                bail!(
                    "Cannot start flow '{}': system resources critical (CPU or RAM threshold exceeded)",
                    config.config.id
                );
            }

        if self.flows.contains_key(&config.config.id) {
            bail!("Flow '{}' is already running", config.config.id);
        }

        let flow_id = config.config.id.clone();
        match FlowRuntime::start(
            config.clone(),
            Arc::clone(&self.stats),
            self.ffmpeg_available,
            self.event_sender.clone(),
            #[cfg(all(feature = "display", target_os = "linux"))]
            Arc::clone(&self.display_claim_registry),
            Arc::clone(&self.node_es_bus),
            Arc::clone(self),
        ).await {
            Ok(runtime) => {
                let runtime = Arc::new(runtime);
                self.flows.insert(flow_id.clone(), runtime.clone());
                // An input of another flow its plan reads may have started
                // while this one started, too early to be held at its start
                // and too late for its publisher's coming up to find this
                // flow among the running ones
                // ([`Self::input_publisher_started`]).
                runtime.take_foreign_demuxers(None).await;
                self.event_sender.emit_flow(
                    EventSeverity::Info,
                    category::FLOW,
                    format!("Flow '{}' started", flow_id),
                    &flow_id,
                );
                // HW-encoder oversubscribe check — soft warning only.
                // Runs after the flow joins `self.flows` so
                // `total_hw_sessions()` includes its contribution. We
                // never block the create on this; the alarm just
                // tells the operator to re-plan their HW assignments.
                self.emit_hw_oversubscribe_warnings(&flow_id);
                Ok(runtime)
            }
            Err(e) => {
                self.event_sender.emit_flow(
                    EventSeverity::Critical,
                    category::FLOW,
                    format!("Flow '{}' failed to start: {e}", flow_id),
                    &flow_id,
                );
                Err(e)
            }
        }
    }

    /// Compare the live per-family HW encoder session usage against the
    /// startup-probed limits, emitting one Warning event per family
    /// that exceeds capacity. Each event carries
    /// `error_code: hw_encoder_oversubscribed` plus structured
    /// `details` (family / in_use / max_sessions) so the manager UI
    /// can highlight the right family without parsing free-text.
    /// No-op when no static capabilities snapshot was attached or when
    /// no family was probed.
    fn emit_hw_oversubscribe_warnings(&self, flow_id: &str) {
        let Some(caps) = self.static_caps.as_ref() else {
            return;
        };
        let usage = self.total_hw_sessions();

        // Encoder side — H.264 / HEVC transcodes on flow outputs. Same
        // shape as before; `error_code: hw_encoder_oversubscribed`.
        let enc = &caps.hw_encoder_session_limits;
        if !enc.is_empty() {
            let checks: [(Option<u32>, u32, &'static str); 5] = [
                (enc.nvenc_max_sessions, usage.nvenc_in_use, "nvenc"),
                (enc.qsv_max_sessions, usage.qsv_in_use, "qsv"),
                (enc.amf_max_sessions, usage.amf_in_use, "amf"),
                (enc.vaapi_max_sessions, usage.vaapi_in_use, "vaapi"),
                (enc.rkmpp_max_sessions, usage.rkmpp_in_use, "rkmpp"),
            ];
            for (max, in_use, family) in checks {
                if let Some(max) = max
                    && in_use > max {
                        let msg = format!(
                            "Flow '{flow_id}' caused {family} encoder oversubscription: \
                            {in_use} sessions in use, {max} probed at startup. \
                            Reduce HW transcodes or restart on a host with more capacity."
                        );
                        self.event_sender.emit_flow_with_details(
                            EventSeverity::Warning,
                            category::SYSTEM_RESOURCES,
                            msg,
                            flow_id,
                            serde_json::json!({
                                "error_code": "hw_encoder_oversubscribed",
                                "family": family,
                                "role": "encoder",
                                "in_use": in_use,
                                "max_sessions": max,
                                "flow_id": flow_id,
                            }),
                        );
                    }
            }
        }

        // Decoder side — currently only HW-decoded `display` outputs
        // pay against these limits. Same Warning-level surface so the
        // manager can render a single chip with `family + role`
        // discriminators.
        let dec = &caps.hw_decoder_session_limits;
        if !dec.is_empty() {
            // RKMPP encode and decode are separate probes against one
            // physical VPU (`hardware_probe`: "a distinct probe … not a
            // shared counter"), so a decoder check independent of the
            // encoder one above is the correct shape, not a duplicate.
            let dec_checks: [(Option<u32>, u32, &'static str); 4] = [
                (dec.nvdec_max_sessions, usage.nvdec_in_use, "nvdec"),
                (dec.qsv_max_sessions, usage.qsv_decode_in_use, "qsv"),
                (dec.vaapi_max_sessions, usage.vaapi_decode_in_use, "vaapi"),
                (dec.rkmpp_max_sessions, usage.rkmpp_decode_in_use, "rkmpp"),
            ];
            for (max, in_use, family) in dec_checks {
                if let Some(max) = max
                    && in_use > max {
                        let msg = format!(
                            "Flow '{flow_id}' caused {family} decoder oversubscription: \
                            {in_use} sessions in use, {max} probed at startup. \
                            Drop a HW-decoded display output or restart on a host with more capacity."
                        );
                        self.event_sender.emit_flow_with_details(
                            EventSeverity::Warning,
                            category::SYSTEM_RESOURCES,
                            msg,
                            flow_id,
                            serde_json::json!({
                                "error_code": "hw_decoder_oversubscribed",
                                "family": family,
                                "role": "decoder",
                                "in_use": in_use,
                                "max_sessions": max,
                                "flow_id": flow_id,
                            }),
                        );
                    }
            }
        }
    }

    /// Stop and remove a running flow by its ID.
    ///
    /// Cancels the flow's cancellation token (which stops input and all
    /// output tasks), removes the flow from the active map, and unregisters
    /// its stats from the global collector.
    ///
    /// # Errors
    ///
    /// Returns an error if no flow with the given ID is currently running.
    pub async fn destroy_flow(&self, flow_id: &str) -> Result<()> {
        if let Some((_, runtime)) = self.flows.remove(flow_id) {
            // Published for the whole teardown so an overlapping command can see
            // "stopping" rather than "absent" — see the `stopping` field.
            self.stopping.insert(flow_id.to_string(), ());
            let _guard = StoppingGuard {
                flows: &self.stopping,
                flow_id,
            };
            runtime.stop().await;
            self.stats.unregister_flow(flow_id);
            // Clear the flow's WebRTC session entries (WHIP input channel,
            // WHEP output channel, bearer tokens, in-flight sessions). Long-
            // standing TODO in `webrtc.rs::unregister_flow` — without this,
            // a browser pairing against the now-dead flow id hits a closed
            // `mpsc::Sender` instead of a clean "no WHIP for this flow".
            #[cfg(feature = "webrtc")]
            if let Some(reg) = self.webrtc_sessions.as_ref() {
                reg.unregister_flow(flow_id);
            }
            self.event_sender.emit_flow(
                EventSeverity::Info,
                category::FLOW,
                format!("Flow '{flow_id}' stopped"),
                flow_id,
            );
            Ok(())
        } else {
            bail!("Flow '{}' is not running", flow_id);
        }
    }

    /// Restart flow `flow_id` from the node config: stop it if it runs, then
    /// start it from `config` as it stands once the old run has gone.
    ///
    /// The order is what keeps a PID-bus plan swap honest
    /// ([`crate::engine::flow::AssemblySwap::record`]): a swap that saves its
    /// plan before the stop saves it where this start reads it, and one that
    /// saves after the stop finds its run gone and is refused. Resolved
    /// first and stopped after, as the REST restart and IS-05 receiver
    /// activation did, a swap saved in between put its plan in `config.json`
    /// while the restarted flow ran the one read before — until the next
    /// start changed the plan on air.
    ///
    /// # Errors
    ///
    /// The flow is not in `config` once stopped, it does not resolve, or it
    /// does not start — left stopped in each case.
    pub async fn restart_from_config(
        self: &Arc<Self>,
        config: &tokio::sync::RwLock<crate::config::models::AppConfig>,
        flow_id: &str,
    ) -> Result<Arc<FlowRuntime>> {
        if self.is_running(flow_id) {
            let _ = self.destroy_flow(flow_id).await;
        }
        let resolved = {
            let config = config.read().await;
            let Some(flow) = config.flows.iter().find(|f| f.id == flow_id) else {
                bail!("Flow '{flow_id}' not found in config");
            };
            config.resolve_flow(flow)?
        };
        self.create_flow(resolved).await
    }

    /// Stop a running flow. This is an alias for [`destroy_flow`](Self::destroy_flow)
    /// and fully tears down the flow (cancels tasks, removes from map, unregisters stats).
    ///
    /// # Errors
    ///
    /// Returns an error if the flow is not currently running.
    pub async fn stop_flow(&self, flow_id: &str) -> Result<()> {
        self.destroy_flow(flow_id).await
    }

    /// Hot-add a new output to an already-running flow.
    ///
    /// The output subscribes to the flow's existing broadcast channel and
    /// begins receiving packets immediately. This enables adding destinations
    /// at runtime without restarting the flow or interrupting other outputs.
    /// A passive output is attached with no task and receives nothing until
    /// it is switched on ([`FlowRuntime::add_output`]).
    ///
    /// # Errors
    ///
    /// Returns an error if the flow is not running, if the id already has a
    /// task on this flow, or if the engine refuses to start the output (a type
    /// this build does not carry, say). A socket failure comes later, on the
    /// output's own task.
    pub async fn add_output(&self, flow_id: &str, output: OutputConfig) -> Result<()> {
        let output_id = output.id().to_string();
        let passive = !output.active();
        let runtime = self
            .flows
            .get(flow_id)
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        match runtime.add_output(output, &runtime.stats).await {
            Ok(()) => {
                let message = if passive {
                    format!("Output '{output_id}' attached to flow '{flow_id}', not started: it is passive")
                } else {
                    format!("Output '{output_id}' added to flow '{flow_id}'")
                };
                self.event_sender.emit_flow(
                    EventSeverity::Info,
                    category::FLOW,
                    message,
                    flow_id,
                );
                Ok(())
            }
            Err(e) => {
                self.event_sender.emit_flow(
                    EventSeverity::Warning,
                    category::FLOW,
                    format!("Output '{output_id}' failed to start on flow '{flow_id}': {e}"),
                    flow_id,
                );
                Err(e)
            }
        }
    }

    /// Put a definition on a running flow in place of whatever task its id
    /// has there: any running task is stopped, then [`add_output`](Self::add_output)
    /// starts the definition, or attaches it with no task when it is passive.
    ///
    /// # Errors
    ///
    /// As [`add_output`](Self::add_output). A failed stop is logged here and
    /// `add_output` then refuses the id that is still running.
    pub async fn replace_output(&self, flow_id: &str, output: OutputConfig) -> Result<()> {
        let output_id = output.id().to_string();
        if self.output_is_running(flow_id, &output_id).await
            && let Err(e) = self.remove_output(flow_id, &output_id).await
        {
            tracing::warn!(
                "Failed to stop output '{output_id}' on flow '{flow_id}' to replace it: {e}"
            );
        }
        self.add_output(flow_id, output).await
    }

    /// Whether `output_id` has a task handle on `flow_id`, which a task that has
    /// exited keeps until something removes it. A passive output, or a flow that
    /// is not running, answers `false`.
    pub async fn output_is_running(&self, flow_id: &str, output_id: &str) -> bool {
        match self.flows.get(flow_id) {
            Some(runtime) => runtime.output_handles.read().await.contains_key(output_id),
            None => false,
        }
    }

    /// Return the IDs of every output currently running on a flow, or `None`
    /// if the flow itself is not running.
    ///
    /// Reads from `FlowRuntime.output_handles` — this reflects **live runtime
    /// state**, not the config. `update_flow` / `update_config` reconciliation
    /// uses this as the authoritative "what's currently attached" set so
    /// orphan outputs (tasks that survived a previous teardown but are no
    /// longer referenced by the config) get torn down on the next update.
    pub async fn running_output_ids(&self, flow_id: &str) -> Option<Vec<String>> {
        let runtime = self.flows.get(flow_id)?;
        let handles = runtime.output_handles.read().await;
        Some(handles.keys().cloned().collect())
    }

    /// Return the IDs of every input currently attached to a running flow,
    /// or `None` if the flow itself is not running.
    ///
    /// Reads from `FlowRuntime.input_handles` — this reflects **live runtime
    /// state**, not the config. The future `update_flow` / `update_config`
    /// input-set diff uses this as the authoritative "what's currently
    /// attached" set so a hot-add / hot-remove dispatch correctly identifies
    /// the deltas against the running flow.
    #[allow(dead_code)] // Phase 1 wires callers via the update_flow / update_config diff.
    /// `true` while `destroy_flow` is tearing this flow down.
    ///
    /// A flow that is stopping is neither running nor absent, and a control-plane
    /// command that cannot tell the difference will act on a phantom: adds fail
    /// "Flow is not running", the removal loop iterates nothing, and the push
    /// persists and acks success having adopted none of itself (#88).
    pub fn is_stopping(&self, flow_id: &str) -> bool {
        self.stopping.contains_key(flow_id)
    }

    pub async fn running_input_ids(&self, flow_id: &str) -> Option<Vec<String>> {
        let runtime = self.flows.get(flow_id)?;
        let handles = runtime.input_handles.read().await;
        Some(handles.keys().cloned().collect())
    }

    /// The running flow other than `flow_id` that still holds what `def`
    /// needs to start: an input of `def`'s id, or another input binding an
    /// address `def` binds ([`crate::config::validation::inputs_share_a_bind`]).
    /// `None` when no other flow holds either.
    ///
    /// For a whole-config push moving inputs between running flows
    /// (`update_config`), which holds a flow's addition back until the flow
    /// holding it lets it go (edge#244). `flow_id` itself is passed over: an
    /// addition on the address of the flow's own outgoing input is that
    /// flow's own reconcile's to order.
    ///
    /// It does not see a flow being destroyed, which has left the running
    /// flows before its stop releases its sockets, nor an address an output
    /// binds. An input meeting one of those meets the bind failure it always
    /// did.
    pub async fn input_held_elsewhere(
        &self,
        flow_id: &str,
        def: &crate::config::models::InputDefinition,
    ) -> Option<InputHolder> {
        // Collected first: no map guard is held across the awaits below.
        let others: Vec<(String, Arc<FlowRuntime>)> = self
            .flows
            .iter()
            .filter(|flow| flow.key() != flow_id)
            .map(|flow| (flow.key().clone(), Arc::clone(flow.value())))
            .collect();
        for (other, runtime) in others {
            if runtime.input_handles.read().await.contains_key(&def.id) {
                return Some(InputHolder {
                    flow_id: other,
                    input_id: def.id.clone(),
                });
            }
            let by_address = runtime
                .live_inputs
                .read()
                .await
                .iter()
                .find(|d| d.id != def.id && crate::config::validation::inputs_share_a_bind(d, def))
                .map(|d| d.id.clone());
            if let Some(input_id) = by_address {
                return Some(InputHolder {
                    flow_id: other,
                    input_id,
                });
            }
        }
        None
    }

    /// Return the set of input ids that appear inside any `Hitless` slot
    /// (primary or backup) of the flow's current assembly plan, or
    /// `None` if the flow is not running.
    ///
    /// Used by the `update_flow` / `update_config` diff to decide whether
    /// a change to the flow's saved roster adds or removes an input a
    /// Hitless slot reads, which restarts the flow instead of going through
    /// the surgical `add_input` / `remove_input` paths. `remove_input`
    /// refuses to take a leg out; `add_input` starts one, and the slot takes
    /// it in place, so an input saved as a member that is not running (the
    /// rollback of a failed bind leaves one) comes back with no restart on
    /// the next edit that changes the roster in another way.
    pub async fn flow_hitless_inputs(
        &self,
        flow_id: &str,
    ) -> Option<std::collections::HashSet<String>> {
        let runtime = self.flows.get(flow_id)?;
        Some(runtime.assembly_hitless_inputs().await)
    }

    /// Add a single input to a running flow without disturbing other
    /// inputs or any outputs (hot-add).
    ///
    /// Thin wrapper over [`FlowRuntime::add_input`]. Looks up the running
    /// flow, delegates the spawn, emits an Info event on success, and
    /// propagates the structured `error_code` on failure via the
    /// `InputMembershipError` payload attached to the returned
    /// `anyhow::Error` — WS handlers downcast to recover the code.
    ///
    /// # Errors
    ///
    /// - `Flow '...' is not running` if the flow id is unknown.
    /// - The runtime's `InputMembershipError` variants
    ///   (`input_already_member`, `pid_bus_master_clock_mismatch`)
    ///   propagated verbatim, and `input_resource_critical` while flow
    ///   starts are gated. An input the running plan reads as a Hitless
    ///   leg is not refused (it was `hitless_leg_change_requires_restart`
    ///   up to 0.119.0): see [`FlowRuntime::add_input`].
    /// - Asynchronous bind failures (`port_conflict`, `bind_failed`) do
    ///   NOT surface here; the WS handler uses
    ///   `wait_for_first_bind_failure` to detect them within
    ///   `FIRST_BIND_WAIT` and call [`Self::roll_back_added_input`] for
    ///   rollback.
    pub async fn add_input(
        self: &Arc<Self>,
        flow_id: &str,
        input_def: crate::config::models::InputDefinition,
    ) -> Result<crate::engine::flow::HotAddedInputInfo> {
        let input_id = input_def.id.clone();
        // Resource-critical gate — mirrors `create_flow`. Refuses with a
        // structured `input_resource_critical` `error_code` so the manager
        // UI shows the same banner it uses for the create path. Other
        // resource modes (alarm-only) fall through.
        if self.flow_starts_gated() {
            self.event_sender.emit_flow_with_details(
                EventSeverity::Warning,
                category::SYSTEM_RESOURCES,
                format!(
                    "Hot-add of input '{input_id}' to flow '{flow_id}' blocked: \
                     system resources critical"
                ),
                flow_id,
                serde_json::json!({
                    "error_code": "input_resource_critical",
                    "flow_id": flow_id,
                    "input_id": input_id,
                }),
            );
            return Err(anyhow::Error::new(
                crate::engine::flow::InputMembershipError::resource_critical(
                    flow_id, &input_id,
                ),
            ));
        }
        let runtime = self
            .flows
            .get(flow_id)
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        match runtime.add_input(input_def, self).await {
            Ok(info) => {
                self.event_sender.emit_flow(
                    EventSeverity::Info,
                    category::FLOW,
                    format!("Input '{input_id}' added to flow '{flow_id}'"),
                    flow_id,
                );
                Ok(info)
            }
            Err(e) => {
                self.event_sender.emit_flow(
                    EventSeverity::Warning,
                    category::FLOW,
                    format!("Input '{input_id}' failed to add to flow '{flow_id}': {e}"),
                    flow_id,
                );
                Err(e)
            }
        }
    }

    /// Remove a single input from a running flow without disturbing other
    /// inputs or outputs (hot-remove).
    ///
    /// Thin wrapper over [`FlowRuntime::remove_input`]. Cancels the
    /// input's child cancellation token, awaits its task handles, drops
    /// the entry from the runtime's live state. The fixer's per-input
    /// PSI cache is evicted via a `FixerCommand::DropInputPsi` message
    /// so a later re-add under the same id doesn't carry stale PAT/PMT.
    ///
    /// # Errors
    ///
    /// - `Flow '...' is not running` if the flow id is unknown.
    /// - The runtime's `InputMembershipError` variants
    ///   (`input_not_member`, `active_input_in_use`,
    ///   `pid_bus_input_in_use`, `hitless_leg_change_requires_restart`)
    ///   propagated verbatim.
    pub async fn remove_input(&self, flow_id: &str, input_id: &str) -> Result<()> {
        let runtime = self
            .flows
            .get(flow_id)
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        runtime.remove_input(input_id).await?;
        self.event_sender.emit_flow(
            EventSeverity::Info,
            category::FLOW,
            format!("Input '{input_id}' removed from flow '{flow_id}'"),
            flow_id,
        );
        Ok(())
    }

    /// Take back an input [`Self::add_input`] has just added to `flow_id`
    /// because it failed to start or lost a race to a conflicting edit.
    ///
    /// Thin wrapper over [`FlowRuntime::roll_back_added_input`], which
    /// refuses as [`Self::remove_input`] does but takes out an input the
    /// running plan reads as a Hitless leg (edge#247). Emits the same Info
    /// event on success.
    pub async fn roll_back_added_input(&self, flow_id: &str, input_id: &str) -> Result<()> {
        let runtime = self
            .flows
            .get(flow_id)
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        runtime.roll_back_added_input(input_id).await?;
        self.event_sender.emit_flow(
            EventSeverity::Info,
            category::FLOW,
            format!("Input '{input_id}' removed from flow '{flow_id}'"),
            flow_id,
        );
        Ok(())
    }

    /// Remove a single output from a running flow without affecting other outputs.
    ///
    /// Cancels the output's child cancellation token, which causes its task
    /// to exit, and unregisters the output's stats from the flow accumulator.
    ///
    /// # Errors
    ///
    /// Returns an error if the flow or output is not found.
    pub async fn remove_output(&self, flow_id: &str, output_id: &str) -> Result<()> {
        let runtime = self
            .flows
            .get(flow_id)
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        runtime.remove_output(output_id).await?;
        self.event_sender.emit_flow(
            EventSeverity::Info,
            category::FLOW,
            format!("Output '{output_id}' removed from flow '{flow_id}'"),
            flow_id,
        );
        Ok(())
    }

    /// Atomically switch the active input of a running flow.
    ///
    /// All inputs are already running (warm passive); the switch only
    /// updates the active-input watch channel, so no task restart happens
    /// and outputs see no discontinuity.
    ///
    /// # Errors
    ///
    /// Returns an error if the flow is not running or `new_input_id` is not
    /// a member of the flow.
    /// Apply a new thumbnail capture cadence to a running flow's generators
    /// (flow-level + per-input) live, without a restart. Errors only if the
    /// flow isn't currently running.
    pub fn apply_thumbnail_interval(
        &self,
        flow_id: &str,
        new_interval_secs: Option<u32>,
    ) -> Result<()> {
        let runtime = self
            .flows
            .get(flow_id)
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        runtime.apply_thumbnail_interval(new_interval_secs);
        Ok(())
    }

    pub async fn switch_active_input(
        &self,
        flow_id: &str,
        new_input_id: &str,
        splice_mode_override: Option<crate::config::models::SpliceMode>,
    ) -> Result<()> {
        // The runtime, not the registry's guard on it: a Take on an assembled
        // flow waits for its assembler.
        let runtime = self
            .flows
            .get(flow_id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        let previous_input_id = runtime.active_input_tx.borrow().clone();
        // PID-bus / Flow Assembly: when the flow has a running assembler, the
        // Take is its first, and the active input moves only once it has
        // said it makes it. It walks every Switch slot whose leg list
        // contains `new_input_id`, flips that slot's active-leg pointer,
        // bumps the owning program's PMT version, and arms DI=1 on the next
        // PCR for the slot's out_pid. Slots without a matching leg are
        // silently skipped. It refuses the whole Take where a slot it would
        // move has a leg on the input of another codec than the slot's PMT
        // names (`pid_bus_take_stream_type_mismatch`), and the flow stays as
        // it was.
        //
        // `splice_mode_override` lets the caller bypass the slot's
        // config-time `splice_mode` for *this one switch* — useful for
        // ad-hoc operator overrides without reconfiguring the flow.
        // The assembler honours the override on a per-call basis; the
        // config-time value remains the slot's default.
        if runtime.pid_bus_assembler_handle.is_some() {
            // A stranger is refused before the assembler moves anything.
            runtime.ensure_input_member(new_input_id).await?;
            runtime.take_on_assembler(new_input_id, splice_mode_override).await?;
        }
        runtime.switch_active_input(new_input_id).await?;
        if runtime.pid_bus_assembler_handle.is_none()
            && let Some(mode) = splice_mode_override
        {
            // Passthrough flow: there is no assembler to honour a
            // PES-aligned / forced-PMT-bump splice. The TsContinuityFixer
            // does a plain seamless cut. Surface a Warning so the operator
            // knows the per-switch override had no effect rather than
            // swallowing it silently — PES Switch is an assembled-flow
            // (SPTS / MPTS / PID-bus) feature only.
            let mode_str = match mode {
                crate::config::models::SpliceMode::PmtBump => "pmt_bump",
                crate::config::models::SpliceMode::PesAligned => "pes_aligned",
            };
            self.event_sender.send(Event {
                severity: EventSeverity::Warning,
                category: category::FLOW.to_string(),
                message: format!(
                    "Flow '{flow_id}': splice override '{mode_str}' ignored — flow is passthrough \
                     (no PID-bus assembler); used the default seamless cut"
                ),
                details: Some(serde_json::json!({
                    "error_code": "splice_override_ignored",
                    "requested_mode": mode_str,
                    "reason": "flow_not_assembled",
                    "new_input_id": new_input_id,
                })),
                flow_id: Some(flow_id.to_string()),
                input_id: Some(new_input_id.to_string()),
                output_id: None,
            });
        }
        self.event_sender.send(Event {
            severity: EventSeverity::Info,
            category: category::FLOW.to_string(),
            message: format!("Flow '{flow_id}': active input switched to '{new_input_id}'"),
            details: Some(serde_json::json!({
                "previous_input_id": previous_input_id,
            })),
            flow_id: Some(flow_id.to_string()),
            input_id: Some(new_input_id.to_string()),
            output_id: None,
        });
        Ok(())
    }

    /// Move a flow's active-input pointer **without** signalling the PID-bus
    /// assembler.
    ///
    /// [`Self::switch_active_input`] is the operator's Take: it moves the
    /// pointer *and* pushes `PlanCommand::SwitchActiveInput`, which walks every
    /// Switch slot whose leg list carries the new id, flips that slot's
    /// active-leg pointer, bumps the owning program's PMT version and arms DI=1
    /// on the next PCR — a real splice, on air.
    ///
    /// The config-diff reconciler needs only the pointer. It calls this when
    /// the input a config change is deleting happens to be the one on air:
    /// `FlowRuntime::remove_input` refuses that removal by reading
    /// `active_input_tx` alone, so handing the slot to a surviving member is
    /// the whole of what unblocks it. Firing a splice as well would cut an
    /// assembled flow's program over to a different leg when nothing in the
    /// operator's edit asked for one — and on that path the `active` flag is
    /// not even read, which is why `hold_active_inputs` exempts assembled
    /// flows outright.
    pub async fn reassign_active_input(&self, flow_id: &str, new_input_id: &str) -> Result<()> {
        let runtime = self
            .flows
            .get(flow_id)
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        let previous_input_id = runtime.active_input_tx.borrow().clone();
        runtime.switch_active_input(new_input_id).await?;
        // Still an Info event: what is on air genuinely changed, and an
        // operator watching the flow needs to see that as plainly as a Take.
        self.event_sender.send(Event {
            severity: EventSeverity::Info,
            category: category::FLOW.to_string(),
            message: format!(
                "Flow '{flow_id}': active input moved to '{new_input_id}' — \
                 '{previous_input_id}' was on air and is being removed by a config change"
            ),
            details: Some(serde_json::json!({
                "previous_input_id": previous_input_id,
                "reason": "config_diff_removed_active_input",
            })),
            flow_id: Some(flow_id.to_string()),
            input_id: Some(new_input_id.to_string()),
            output_id: None,
        });
        Ok(())
    }

    /// Bring a running flow's runtime into line with `output`'s `active` flag.
    ///
    /// `output` is the definition as the caller holds it now. Active starts a
    /// task if none is running, which includes one that has exited; passive
    /// stops one if it is. Either way the output stays attached in the config.
    ///
    /// # Errors
    ///
    /// Returns an error if the flow is not running or the engine refuses the
    /// start; a Warning `output_activate_failed` event records the second.
    pub async fn set_output_active(&self, flow_id: &str, output: OutputConfig) -> Result<()> {
        let output_id = output.id().to_string();
        let active = output.active();
        let state = if active { "active" } else { "passive" };
        let runtime = self
            .flows
            .get(flow_id)
            .ok_or_else(|| anyhow::anyhow!("Flow '{}' is not running", flow_id))?;
        if let Err(e) = runtime.set_output_active(output, &runtime.stats).await {
            self.event_sender.send(Event {
                severity: EventSeverity::Warning,
                category: category::FLOW.to_string(),
                message: format!("Flow '{flow_id}': output '{output_id}' could not be set {state}: {e}"),
                details: Some(serde_json::json!({
                    "error_code": "output_activate_failed",
                    "active": active,
                    "error": e.to_string(),
                })),
                flow_id: Some(flow_id.to_string()),
                input_id: None,
                output_id: Some(output_id),
            });
            return Err(e);
        }
        self.event_sender.send(Event {
            severity: EventSeverity::Info,
            category: category::FLOW.to_string(),
            message: format!("Flow '{flow_id}': output '{output_id}' set {state}"),
            details: Some(serde_json::json!({
                "active": active,
            })),
            flow_id: Some(flow_id.to_string()),
            input_id: None,
            output_id: Some(output_id),
        });
        Ok(())
    }

    /// Atomically start every member flow of a flow group.
    ///
    /// Spawns each member's `FlowRuntime::start` in parallel via
    /// [`futures_util::future::join_all`]. If **any** member fails to start,
    /// every member that did successfully start is rolled back via
    /// `flow.stop()` and an `Err` is returned. This gives operators an
    /// all-or-nothing guarantee for groups that share a PTP domain or that
    /// must activate as a unit (audio + ANC, dual-feed talkback, etc.).
    ///
    /// **Note on barrier semantics:** "atomic" here means the *futures*
    /// complete in the same scheduler tick — i.e., the members start within
    /// roughly one tokio task wakeup of each other (typically << 1 ms on a
    /// quiet runtime). This is sufficient for IS-05 immediate activation; a
    /// stricter time-aligned start (using a `tokio::sync::Barrier` to gate
    /// the input task spawn until all members are bound) is a follow-up.
    pub async fn start_flow_group(
        self: &Arc<Self>,
        group_id: &str,
        members: Vec<ResolvedFlow>,
    ) -> Result<()> {
        if members.is_empty() {
            bail!("Flow group '{}' has no members to start", group_id);
        }
        // Avoid double-starting members that are already running.
        let already_running: Vec<&ResolvedFlow> = members
            .iter()
            .filter(|f| self.flows.contains_key(&f.config.id))
            .collect();
        if !already_running.is_empty() {
            bail!(
                "Cannot start flow group '{}': member flow(s) already running: {}",
                group_id,
                already_running
                    .iter()
                    .map(|f| f.config.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        // Spawn all member starts in parallel.
        let starts = futures_util::future::join_all(
            members
                .iter()
                .cloned()
                .map(|cfg| {
                    let this = Arc::clone(self);
                    async move { (cfg.config.id.clone(), this.create_flow(cfg).await) }
                }),
        )
        .await;

        // Check for any failures.
        let mut started_ids: Vec<String> = Vec::new();
        let mut first_error: Option<(String, anyhow::Error)> = None;
        for (id, res) in starts {
            match res {
                Ok(_) => started_ids.push(id),
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some((id, e));
                    }
                }
            }
        }

        if let Some((failed_id, err)) = first_error {
            // Roll back: stop every member that DID start.
            tracing::error!(
                "Flow group '{}' start failed at member '{failed_id}': {err}; rolling back {} started members",
                group_id,
                started_ids.len()
            );
            for id in &started_ids {
                let _ = self.destroy_flow(id).await;
            }
            self.event_sender.emit(
                EventSeverity::Critical,
                category::FLOW_GROUP,
                format!("Flow group '{group_id}' start rolled back: member '{failed_id}' failed: {err}"),
            );
            bail!(
                "Flow group '{group_id}' start failed at member '{failed_id}': {err} (rolled back)"
            );
        }

        self.event_sender.emit(
            EventSeverity::Info,
            category::FLOW_GROUP,
            format!(
                "Flow group '{group_id}' started ({} members)",
                started_ids.len()
            ),
        );
        Ok(())
    }

    /// Stop every member flow of a flow group in parallel. Best-effort:
    /// individual member stop failures are logged but do not abort the
    /// remaining stops. The group is considered stopped once all member
    /// runtimes have exited.
    pub async fn stop_flow_group(&self, group_id: &str, member_ids: &[String]) -> Result<()> {
        if member_ids.is_empty() {
            return Ok(());
        }
        let stops = futures_util::future::join_all(
            member_ids
                .iter()
                .map(|id| async move { (id.clone(), self.destroy_flow(id).await) }),
        )
        .await;
        let mut failures: Vec<String> = Vec::new();
        for (id, res) in stops {
            if let Err(e) = res {
                tracing::warn!("Flow group '{group_id}' stop_flow_group: member '{id}' stop error: {e}");
                failures.push(id);
            }
        }
        self.event_sender.emit(
            EventSeverity::Info,
            category::FLOW_GROUP,
            format!(
                "Flow group '{group_id}' stopped ({} members; {} failures)",
                member_ids.len() - failures.len(),
                failures.len()
            ),
        );
        Ok(())
    }

    /// Gracefully stop all running flows, typically called during application shutdown.
    ///
    /// Removes every active flow from the map and stops them all at once, as
    /// [`Self::stop_flow_group`] does a group's members. Each flow's input and
    /// output tasks will observe the cancellation and exit. This method does
    /// not return until every flow's [`FlowRuntime::stop`] has.
    ///
    /// At once rather than one after another, because a stop can wait: up to
    /// 10 s for a recorder to finish closing its segments, on the stalled
    /// volume that is when a recorder needs it. In turn, a node recording a
    /// handful of flows spent that once per flow — past systemd's stop
    /// timeout — before any later flow had even been cancelled.
    pub async fn stop_all(&self) {
        let ids: Vec<String> = self.flows.iter().map(|e| e.key().clone()).collect();
        let runtimes: Vec<Arc<FlowRuntime>> = ids
            .iter()
            .filter_map(|id| self.flows.remove(id).map(|(_, runtime)| runtime))
            .collect();
        futures_util::future::join_all(runtimes.iter().map(|runtime| runtime.stop())).await;
        tracing::info!("All flows stopped");
    }

    /// [`Self::stop_all`] for a process that is exiting, within `budget`:
    /// `false` if the flows had not all stopped by then.
    ///
    /// What is left of a stop past the budget is abandoned — acceptable only
    /// because the process is about to exit, and needed because it is about
    /// to be killed: what follows the flows on the way out (the tunnels, the
    /// bond policy routes) has to run inside the service's stop timeout.
    pub async fn stop_all_within(&self, budget: std::time::Duration) -> bool {
        tokio::time::timeout(budget, self.stop_all()).await.is_ok()
    }

    /// Return a reference to the global [`StatsCollector`].
    ///
    /// Callers (e.g., the REST API stats endpoint) use this to read aggregated
    /// metrics for all flows without needing direct access to individual
    /// `FlowRuntime` instances.
    pub fn stats(&self) -> &Arc<StatsCollector> {
        &self.stats
    }
}

#[cfg(test)]
mod tests {
    //! PES Switch Phase 2.1c tests: NodeInputPublisher + refcounted
    //! DemuxerSlot infrastructure. These tests verify the lifecycle
    //! semantics in isolation — the wiring into FlowRuntime lands in
    //! Stage 2 with its own integration tests.

    use super::*;
    use crate::stats::collector::StatsCollector;
    use std::sync::atomic::Ordering;

    fn make_fm() -> Arc<FlowManager> {
        make_fm_with_events().0
    }

    /// [`make_fm`], with the events it raises.
    fn make_fm_with_events() -> (
        Arc<FlowManager>,
        tokio::sync::mpsc::Receiver<crate::manager::events::Event>,
    ) {
        let stats = Arc::new(StatsCollector::new());
        let (event_sender, rx) = crate::manager::events::event_channel();
        let resource_state = Arc::new(crate::engine::resource_monitor::SystemResourceState::new());
        let fm = Arc::new(FlowManager::new(
            stats,
            false,
            event_sender,
            resource_state,
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        (fm, rx)
    }

    /// A UDP output at `port`, carrying an `audio_encode` so it has a cost.
    fn costed_output(id: &str, port: u16, active: bool) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": active, "type": "udp",
            "dest_addr": format!("127.0.0.1:{port}"),
            "audio_encode": { "codec": "aac_lc" },
        }))
        .expect("output fixture")
    }

    /// Flow `f1` running on a UDP input bound to `port`, listing `outputs`.
    async fn start_flow_with(fm: &Arc<FlowManager>, port: u16, outputs: Vec<OutputConfig>) {
        let config: crate::config::models::AppConfig = serde_json::from_value(serde_json::json!({
            "version": 2,
            "server": { "listen_addr": "127.0.0.1", "listen_port": 8080 },
            "inputs": [{
                "id": "a", "name": "a", "active": true,
                "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
            }],
            "outputs": outputs,
            "flows": [{
                "id": "f1", "name": "f1", "input_ids": ["a"],
                "output_ids": outputs.iter().map(|o| o.id().to_string()).collect::<Vec<_>>(),
            }],
        }))
        .expect("config fixture");
        let resolved = config.resolve_flow(&config.flows[0]).expect("resolve");
        fm.create_flow(resolved).await.expect("create_flow");
    }

    /// `active` says whether a task may exist: `add_output` is the one place
    /// every hot route ends, so it holds the rule, and its event does not claim
    /// a start that did not happen.
    #[tokio::test]
    async fn add_output_attaches_a_passive_output_without_starting_it() {
        let (fm, mut events) = make_fm_with_events();
        start_flow_with(&fm, 27860, vec![]).await;
        fm.add_output("f1", costed_output("o", 27861, false)).await.expect("add_output");
        assert_eq!(fm.running_output_ids("f1").await, Some(vec![]));
        assert!(!fm.output_is_running("f1", "o").await);
        let messages: Vec<String> =
            std::iter::from_fn(|| events.try_recv().ok()).map(|e| e.message).collect();
        assert!(
            messages.iter().any(|m| m.contains("attached to flow 'f1', not started")),
            "{messages:?}"
        );
        assert!(!messages.iter().any(|m| m.contains("added to flow")), "{messages:?}");
        let _ = fm.destroy_flow("f1").await;
    }

    /// Inserting over a running handle would leave the old task running with
    /// nothing able to stop it.
    #[tokio::test]
    async fn add_output_refuses_an_id_already_running() {
        let fm = make_fm();
        start_flow_with(&fm, 27862, vec![costed_output("o", 27863, true)]).await;
        let refused = fm.add_output("f1", costed_output("o", 27864, true)).await;
        assert!(
            refused.is_err_and(|e| e.to_string().contains("already running")),
            "a second task under one id must be refused"
        );
        assert_eq!(fm.running_output_ids("f1").await, Some(vec!["o".to_string()]));
        let _ = fm.destroy_flow("f1").await;
    }

    /// The stop goes through `remove_output`, so the output's contribution
    /// leaves the totals and each start adds it back once.
    #[tokio::test]
    async fn switching_an_output_off_and_on_leaves_the_cost_budget_where_it_was() {
        let fm = make_fm();
        start_flow_with(&fm, 27865, vec![costed_output("o", 27866, true)]).await;
        let before = fm.total_cost_units();
        assert!(before > 0);
        for _ in 0..3 {
            fm.set_output_active("f1", costed_output("o", 27866, false)).await.expect("off");
            assert!(fm.total_cost_units() < before, "the stop must subtract its cost");
            assert!(!fm.output_is_running("f1", "o").await);
            fm.set_output_active("f1", costed_output("o", 27866, true)).await.expect("on");
            assert!(fm.output_is_running("f1", "o").await);
        }
        assert_eq!(fm.total_cost_units(), before);
        let _ = fm.destroy_flow("f1").await;
    }

    /// Asking for the state an output is already in changes nothing.
    #[tokio::test]
    async fn set_output_active_is_idempotent() {
        let fm = make_fm();
        start_flow_with(&fm, 27867, vec![costed_output("o", 27868, true)]).await;
        let token = {
            let runtime = fm.get_runtime("f1").expect("f1 runs");
            let handles = runtime.output_handles.read().await;
            handles.get("o").expect("running").cancel_token.clone()
        };
        fm.set_output_active("f1", costed_output("o", 27868, true)).await.expect("on");
        assert!(!token.is_cancelled(), "a running output is left alone");
        fm.set_output_active("f1", costed_output("o", 27868, false)).await.expect("off");
        fm.set_output_active("f1", costed_output("o", 27868, false)).await.expect("off again");
        assert!(!fm.output_is_running("f1", "o").await);
        let _ = fm.destroy_flow("f1").await;
    }

    /// Stated as an MXL output, which the engine refuses on a build without
    /// that feature.
    #[cfg(not(feature = "mxl"))]
    #[tokio::test]
    async fn a_failed_activation_raises_output_activate_failed() {
        let (fm, mut events) = make_fm_with_events();
        start_flow_with(&fm, 27869, vec![]).await;
        let mxl: OutputConfig = serde_json::from_value(serde_json::json!({
            "id": "m", "name": "m", "type": "mxl_audio",
            "domain_path": "/dev/shm/bilbycast-test", "flow_name": "f",
        }))
        .expect("output fixture");
        assert!(fm.set_output_active("f1", mxl).await.is_err());
        let raised = std::iter::from_fn(|| events.try_recv().ok()).any(|e| {
            e.output_id.as_deref() == Some("m")
                && e.flow_id.as_deref() == Some("f1")
                && e.details.as_ref().is_some_and(|d| d["error_code"] == "output_activate_failed")
        });
        assert!(raised, "the failed start is reported");
        let _ = fm.destroy_flow("f1").await;
    }

    #[tokio::test]
    async fn input_publisher_round_trip() {
        let fm = make_fm();
        let (tx, _rx_drop) = broadcast::channel::<RtpPacket>(8);
        let registration = fm.register_input_publisher("in-a", tx.clone());
        let mut rx = fm.subscribe_input("in-a").expect("publisher registered");
        // Publish via the cloned sender; subscriber should see it.
        let pkt = RtpPacket {
            data: bytes::Bytes::from_static(&[0u8; 8]),
            sequence_number: 0,
            rtp_timestamp: 0,
            recv_time_us: 0,
            upstream_seq: None,
            upstream_leg_id: None,
            sender_timestamp_us: None,
            is_raw_ts: true,
        };
        tx.send(pkt).expect("send ok");
        let got = rx.recv().await.expect("recv ok");
        assert_eq!(got.data.len(), 8);
        // Unregister, subscribe should return None now.
        fm.unregister_input_publisher("in-a", registration.generation);
        assert!(fm.subscribe_input("in-a").is_none());
    }

    #[tokio::test]
    async fn subscribe_input_returns_none_when_absent() {
        let fm = make_fm();
        assert!(fm.subscribe_input("ghost").is_none());
    }

    #[tokio::test]
    async fn acquire_demuxer_refcount_lifecycle() {
        let fm = make_fm();
        let (tx, _) = broadcast::channel::<RtpPacket>(8);
        fm.register_input_publisher("in-a", tx);
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let cancel_seen = Arc::new(AtomicUsize::new(0));
        let spawn_fn = |spawn_count: Arc<AtomicUsize>, cancel_seen: Arc<AtomicUsize>| {
            move |_rx: broadcast::Receiver<RtpPacket>, cancel: CancellationToken| -> Option<JoinHandle<()>> {
                spawn_count.fetch_add(1, Ordering::Relaxed);
                let seen = cancel_seen.clone();
                Some(tokio::spawn(async move {
                    cancel.cancelled().await;
                    seen.fetch_add(1, Ordering::Relaxed);
                }))
            }
        };
        // First acquire spawns; refcount = 1.
        let h1 = fm
            .acquire_demuxer("in-a", spawn_fn(spawn_count.clone(), cancel_seen.clone()))
            .expect("first acquire");
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);
        // Second acquire reuses; refcount = 2.
        let h2 = fm
            .acquire_demuxer("in-a", spawn_fn(spawn_count.clone(), cancel_seen.clone()))
            .expect("second acquire reuses");
        assert_eq!(
            spawn_count.load(Ordering::Relaxed),
            1,
            "demuxer must be spawned exactly once"
        );
        // Drop one handle; task must still be running (refcount 2 → 1).
        drop(h1);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(cancel_seen.load(Ordering::Relaxed), 0, "task lives while refcount > 0");
        // Drop the last handle; cancel should fire.
        drop(h2);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(
            cancel_seen.load(Ordering::Relaxed),
            1,
            "task must be cancelled when last handle drops"
        );
        // Re-acquire after cleanup → spawns a fresh demuxer.
        let _h3 = fm
            .acquire_demuxer("in-a", spawn_fn(spawn_count.clone(), cancel_seen.clone()))
            .expect("re-acquire spawns afresh");
        assert_eq!(
            spawn_count.load(Ordering::Relaxed),
            2,
            "after cleanup, next acquire spawns a new demuxer"
        );
    }

    /// A demuxer whose task has exited must not be adopted by the next
    /// consumer. The task's `broadcast::Receiver` is bound to one specific
    /// publisher `Sender`; `register_input_publisher` installs a *new*
    /// channel on restart, so an already-attached demuxer can never follow
    /// it. Before this was fixed the dead slot stayed mapped forever and
    /// every later consumer of that input adopted the corpse and went
    /// silent with no error — reachable with a single assembled flow
    /// referencing a passthrough input-host flow's input.
    #[tokio::test]
    async fn dead_demuxer_slot_is_rebuilt_not_adopted() {
        let fm = make_fm();
        let (tx, _keep) = broadcast::channel::<RtpPacket>(8);
        fm.register_input_publisher("in-a", tx);
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_fn = |spawn_count: Arc<AtomicUsize>| {
            move |_rx: broadcast::Receiver<RtpPacket>,
                  cancel: CancellationToken|
                  -> Option<JoinHandle<()>> {
                spawn_count.fetch_add(1, Ordering::Relaxed);
                // Model the real consumer: cancel our own token on exit.
                Some(tokio::spawn(async move {
                    cancel.cancelled().await;
                    cancel.cancel();
                }))
            }
        };

        // Consumer A acquires and keeps its handle held — this is the
        // input-host case, where the flow that owns the input is NOT the
        // flow holding the demuxer handle.
        let held = fm
            .acquire_demuxer("in-a", spawn_fn(spawn_count.clone()))
            .expect("first acquire");
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);

        // The demuxer task dies on its own (upstream closed), marking the
        // slot dead. The handle is still held, so refcount never reaches
        // zero and the old code would never remove the slot.
        held.slot.cancel.cancel();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(held.slot.cancel.is_cancelled());

        // The input restarts with a brand new channel.
        let (tx2, _keep2) = broadcast::channel::<RtpPacket>(8);
        fm.register_input_publisher("in-a", tx2);

        // Consumer B must get a FRESH demuxer bound to the live publisher,
        // not the dead one still sitting in the map.
        let fresh = fm
            .acquire_demuxer("in-a", spawn_fn(spawn_count.clone()))
            .expect("acquire after the task died must rebuild");
        assert_eq!(
            spawn_count.load(Ordering::Relaxed),
            2,
            "a cancelled slot must be replaced, not adopted"
        );
        assert!(
            !fresh.slot.cancel.is_cancelled(),
            "the rebuilt slot must be live"
        );
        assert!(
            !Arc::ptr_eq(&fresh.slot, &held.slot),
            "the rebuilt slot must be a different object"
        );

        // Dropping the stale handle must NOT evict the successor slot.
        drop(held);
        assert!(
            fm.demuxers.contains_key("in-a"),
            "dropping a stale handle must not remove the live successor"
        );
    }

    /// A demuxer whose input's publisher a restart replaced is ended at the
    /// new publisher's registration, though the old channel has not closed:
    /// the next consumer gets a demuxer of the new publisher, and a holder of
    /// the old one is told. A demuxer of the new publisher is left alone by a
    /// registration that comes after it. Before, the old one ran on until the
    /// last sender of the old run went — past its flow's stop when an input
    /// task was slow to end — and was adopted meanwhile, silent for good.
    #[tokio::test]
    async fn a_new_publisher_ends_the_demuxer_of_the_one_before() {
        let fm = make_fm();
        let (tx, _rx) = broadcast::channel::<RtpPacket>(8);
        let old_sender = tx.clone();
        fm.register_input_publisher("in-a", tx);
        let spawned = Arc::new(AtomicUsize::new(0));
        let spawn_fn = |spawned: Arc<AtomicUsize>| {
            move |_rx: broadcast::Receiver<RtpPacket>, cancel: CancellationToken| -> Option<JoinHandle<()>> {
                spawned.fetch_add(1, Ordering::Relaxed);
                Some(tokio::spawn(async move { cancel.cancelled().await }))
            }
        };
        let held = fm.acquire_demuxer("in-a", spawn_fn(spawned.clone())).expect("first acquire");

        // The input restarts; a sender of its old run is still alive.
        let (tx2, _rx2) = broadcast::channel::<RtpPacket>(8);
        fm.register_input_publisher("in-a", tx2);
        assert!(held.stopped().is_cancelled(), "its holder is told it has ended");
        let fresh = fm.acquire_demuxer("in-a", spawn_fn(spawned.clone())).expect("acquire");
        assert_eq!(spawned.load(Ordering::Relaxed), 2, "a demuxer of the new publisher");
        assert!(!Arc::ptr_eq(&fresh.slot, &held.slot));
        assert!(!fresh.stopped().is_cancelled(), "not ended by the registration before it");
        drop(old_sender);

        // Registered again, even with nothing stopped between, it is ended
        // in its turn.
        let (tx3, _rx3) = broadcast::channel::<RtpPacket>(8);
        fm.register_input_publisher("in-a", tx3);
        assert!(fresh.stopped().is_cancelled());
        let newest = fm.acquire_demuxer("in-a", spawn_fn(spawned.clone())).expect("acquire");
        assert!(!newest.stopped().is_cancelled());
        assert_eq!(spawned.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn acquire_demuxer_returns_none_when_no_publisher() {
        let fm = make_fm();
        let result = fm.acquire_demuxer("ghost", |_rx, _cancel| {
            panic!("spawn_fn must not be called when no publisher exists");
        });
        assert!(result.is_none());
    }

    /// PES Switch Phase 2.2b: registering an input publisher returns a
    /// catalogue Arc the owning flow can pass through to its
    /// `PerInputCounters`. The same catalogue is reachable
    /// node-wide via `psi_catalog_for_input` so foreign-flow Essence
    /// resolvers can read it.
    #[tokio::test]
    async fn psi_catalog_shared_via_register_input_publisher() {
        let fm = make_fm();
        let (tx, _rx_drop) = broadcast::channel::<RtpPacket>(8);
        let cat_owner = fm.register_input_publisher("in-a", tx).psi_catalog;
        // Foreign-side lookup returns the SAME Arc.
        let cat_foreign = fm.psi_catalog_for_input("in-a").expect("registered");
        assert!(
            Arc::ptr_eq(&cat_owner, &cat_foreign),
            "owner + foreign lookup must share the same PsiCatalogStore Arc"
        );
        // Unknown input id returns None.
        assert!(fm.psi_catalog_for_input("ghost").is_none());
    }

    /// PES Switch Phase 2.2b: re-registering the same input id (e.g.
    /// after a flow restart on the same input) preserves the catalogue
    /// Arc so any foreign reader holding it continues to see updates
    /// from the new publisher's observer task. The broadcast `Sender`
    /// is replaced; the catalogue is not.
    #[tokio::test]
    async fn psi_catalog_preserved_across_re_register() {
        let fm = make_fm();
        let (tx1, _rx1_drop) = broadcast::channel::<RtpPacket>(8);
        let cat1 = fm.register_input_publisher("in-a", tx1).psi_catalog;
        let (tx2, _rx2_drop) = broadcast::channel::<RtpPacket>(8);
        let cat2 = fm.register_input_publisher("in-a", tx2).psi_catalog;
        assert!(
            Arc::ptr_eq(&cat1, &cat2),
            "re-registering an input id must keep the same PsiCatalogStore"
        );
    }

    /// PES Switch Phase 2.2b: unregistering drops the catalogue entry
    /// from the registry, so a subsequent lookup returns None and a
    /// fresh registration creates a new store.
    #[tokio::test]
    async fn psi_catalog_dropped_on_unregister() {
        let fm = make_fm();
        let (tx1, _rx1_drop) = broadcast::channel::<RtpPacket>(8);
        let first = fm.register_input_publisher("in-a", tx1);
        fm.unregister_input_publisher("in-a", first.generation);
        assert!(fm.psi_catalog_for_input("in-a").is_none());
        let (tx2, _rx2_drop) = broadcast::channel::<RtpPacket>(8);
        let cat2 = fm.register_input_publisher("in-a", tx2).psi_catalog;
        assert!(
            !Arc::ptr_eq(&first.psi_catalog, &cat2),
            "fresh registration after unregister must allocate a new store"
        );
    }

    /// A flow lets go of the registration it made and no later one: a
    /// late removal by a flow giving an input up leaves in place the
    /// publisher another flow registered since, taking the input on
    /// (edge#244: a whole-config push moving an input to a flow listed
    /// ahead of the flow giving it up left the input with no publisher, and
    /// every consumer looking it up took it for not running).
    #[tokio::test]
    async fn unregistering_an_input_publisher_leaves_a_later_registration_in_place() {
        let fm = make_fm();
        let (tx1, _rx1_drop) = broadcast::channel::<RtpPacket>(8);
        let first = fm.register_input_publisher("in-a", tx1);
        let (tx2, _rx2_drop) = broadcast::channel::<RtpPacket>(8);
        let second = fm.register_input_publisher("in-a", tx2.clone());
        assert!(second.generation > first.generation);
        fm.unregister_input_publisher("in-a", first.generation);
        let _rx = fm
            .subscribe_input("in-a")
            .expect("the later registration stands");
        assert_eq!(
            tx2.receiver_count(),
            2,
            "and it is the later publisher's channel"
        );
        assert!(fm.psi_catalog_for_input("in-a").is_some());
        fm.unregister_input_publisher("in-a", second.generation);
        assert!(
            fm.subscribe_input("in-a").is_none(),
            "its own registration goes"
        );
    }

    fn input(value: serde_json::Value) -> crate::config::models::InputDefinition {
        serde_json::from_value(value).expect("input fixture")
    }

    /// A removed SRT input takes its telemetry with it. What it dropped on
    /// air stays the flow's, but re-added under the same id as a UDP input
    /// and taken to air, it must not report the removed incarnation's drops,
    /// stats or link as its own.
    #[tokio::test]
    async fn a_removed_srt_input_takes_its_drops_with_it() {
        let fm = make_fm();
        let main = serde_json::json!({
            "id": "main", "name": "main", "active": true,
            "type": "udp", "bind_addr": "127.0.0.1:41871"
        });
        let backup = |kind: &str| match kind {
            "srt" => serde_json::json!({
                "id": "backup", "name": "backup", "type": "srt",
                "mode": "listener", "local_addr": "127.0.0.1:41872"
            }),
            _ => serde_json::json!({
                "id": "backup", "name": "backup", "type": "udp",
                "bind_addr": "127.0.0.1:41873"
            }),
        };
        let cfg = crate::config::models::AppConfig {
            inputs: vec![input(main), input(backup("srt"))],
            flows: vec![serde_json::from_value(serde_json::json!({
                "id": "f1", "name": "f1", "input_ids": ["main", "backup"], "output_ids": []
            }))
            .expect("flow fixture")],
            ..Default::default()
        };
        let runtime = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        let mut srt = None;
        for _ in 0..200 {
            srt = runtime.stats.srt_input_stats.get("backup").map(|e| e.value().clone());
            if srt.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let srt = srt.expect("the SRT input registers its telemetry");
        // On air for a while, on a lossy link, then cut away from.
        fm.switch_active_input("f1", "backup", None).await.expect("take the SRT input");
        srt.leg.send_replace(Some(crate::stats::models::SrtLegStats {
            ms_recv_tsbpd_delay: 120,
            rtt_ms: 180.0,
            ..Default::default()
        }));
        srt.count_recv_drops(300);
        fm.switch_active_input("f1", "main", None).await.expect("back to main");

        fm.remove_input("f1", "backup").await.expect("remove the standby");
        assert!(runtime.stats.srt_input_stats.get("backup").is_none());
        fm.add_input("f1", input(backup("udp"))).await.expect("re-add as UDP");
        fm.switch_active_input("f1", "backup", None).await.expect("take it");

        let snap = runtime.stats.snapshot();
        let live = snap.inputs_live.as_ref().expect("inputs registered");
        let entry = live.iter().find(|l| l.input_id == "backup").expect("re-added");
        assert_eq!(entry.srt_recv_dropped, None, "a UDP input measures no SRT drops");
        assert!(snap.input.srt_stats.is_none(), "nor has SRT stats");
        assert_eq!(snap.input.packets_lost, 300, "what it dropped on air stays counted");
        let reason = snap
            .health_reasons
            .iter()
            .find(|r| r.code == "srt_recv_dropped")
            .expect("and so does its reason");
        assert!(
            !reason.detail.contains("RTT 180 ms"),
            "the hint names the removed link: {}",
            reason.detail
        );
        let _ = fm.destroy_flow("f1").await;
    }

    /// A hot swap leaves one merger behind each Hitless slot: the one the
    /// slot already had when the swap leaves the slot alone, a new one when
    /// it changes the slot, none when it drops the slot. So every packet
    /// reaches the slot's bus key once, and the on-air set follows the
    /// merger that runs. A dropped slot's bus channel leaves the node-wide
    /// bus with its merger, and every Hitless channel of the flow when the
    /// flow stops — the bus kept each one's ring for the life of the node —
    /// with no fan-in reporting a source that disappeared.
    #[tokio::test]
    async fn a_plan_swap_leaves_one_merger_per_hitless_slot() {
        use crate::engine::ts_es_bus::EsPacket;
        use std::time::Duration;
        let (fm, mut events) = make_fm_with_events();
        let udp = |id: &str, port: u16| {
            input(serde_json::json!({
                "id": id, "name": id, "type": "udp",
                "bind_addr": format!("127.0.0.1:{port}")
            }))
        };
        // Slot 0 carries PCR from `in-c`; slot 1 is the Hitless slot over
        // `in-a` / `in-b`. A third slot, one more for the assembler to
        // report, tells when a swap is on air.
        let assembly = |stall_ms: u64, hitless: bool| -> serde_json::Value {
            let pid = |input_id: &str, pid: u16| {
                serde_json::json!({ "type": "pid", "input_id": input_id, "source_pid": pid })
            };
            let mut streams = vec![serde_json::json!({
                "source": pid("in-c", 256), "out_pid": 256, "stream_type": 27
            })];
            if hitless {
                streams.push(serde_json::json!({
                    "source": {
                        "type": "hitless", "stall_ms": stall_ms,
                        "primary": pid("in-a", 257), "backup": pid("in-b", 257)
                    },
                    "out_pid": 257, "stream_type": 15
                }));
            }
            serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": "in-c", "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": streams }]
            })
        };
        let with_marker = |mut asm: serde_json::Value| {
            asm["programs"][0]["streams"].as_array_mut().unwrap().push(serde_json::json!({
                "source": { "type": "pid", "input_id": "in-c", "source_pid": 258 },
                "out_pid": 258, "stream_type": 15
            }));
            serde_json::from_value::<crate::config::models::FlowAssembly>(asm)
                .expect("assembly fixture")
        };
        let flow = serde_json::json!({
            "id": "f1", "name": "f1",
            "input_ids": ["in-c", "in-a", "in-b"], "output_ids": [],
            "assembly": assembly(50, true)
        });
        let cfg = crate::config::models::AppConfig {
            inputs: vec![
                udp("in-c", 41981),
                udp("in-a", 41982),
                udp("in-b", 41983),
            ],
            flows: vec![serde_json::from_value(flow).expect("flow fixture")],
            ..Default::default()
        };
        let runtime = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");

        // A failed assertion must not leave the flow running: its input
        // threads would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let bus = fm.node_es_bus();
            let runtime = runtime.clone();
            async move {
                let (merged, merged_pid) = runtime.hitless_bus_key(257);
                let primary = bus.sender_for("in-a", 257, 0x0F);
                let backup = bus.sender_for("in-b", 257, 0x0F);
                let packet = || EsPacket {
                    source_pid: 257,
                    stream_type: 0x0F,
                    payload: bytes::Bytes::from_static(&[0x47; 188]),
                    is_pusi: false,
                    has_pcr: false,
                    pcr: None,
                    recv_time_us: 0,
                    upstream_seq: None,
                };
                // How many copies of one primary packet reach the slot's bus key.
                let copies = || async {
                    let mut rx = bus.subscribe(&merged, merged_pid);
                    // No receiver at all once no merger reads the leg.
                    let _ = primary.send(packet());
                    let mut n = 0;
                    while let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
                        n += 1;
                    }
                    n
                };
                let on_air = |id: &str| runtime.stats.on_air.contains(id);
                let slots_on_air = |n: u32| {
                    let health = runtime.stats.assembly_health.read().unwrap();
                    health.as_ref().is_some_and(|h| h.total_slots == n)
                };
                async fn wait_until(what: &str, ok: impl Fn() -> bool) {
                    for _ in 0..300 {
                        if ok() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    panic!("timed out waiting until {what}");
                }
                assert_eq!(copies().await, 1, "one merger at start");

                // A swap that leaves the Hitless slot alone keeps its merger.
                runtime.replace_assembly(with_marker(assembly(50, true)), None).await.expect("swap");
                wait_until("the swap is on air", || slots_on_air(3)).await;
                assert_eq!(copies().await, 1, "a kept slot keeps its one merger");
                // Its failover still moves the on-air leg.
                tokio::time::sleep(Duration::from_millis(120)).await;
                backup.send(packet()).expect("the merger subscribes");
                wait_until("the backup is on air", || on_air("in-b") && !on_air("in-a")).await;

                // A swap that changes the slot replaces its merger, which starts on
                // the primary.
                runtime.replace_assembly(with_marker(assembly(5000, true)), None).await.expect("swap");
                wait_until("the new merger's primary is on air", || on_air("in-a")).await;
                assert_eq!(copies().await, 1, "a changed slot gets one new merger");

                // A swap that drops the slot stops its merger, and takes its
                // channel off the bus.
                runtime.replace_assembly(with_marker(assembly(5000, false)), None).await.expect("swap");
                assert!(
                    !bus.keys().contains(&(merged.clone(), merged_pid)),
                    "a dropped slot's channel is released"
                );
                assert_eq!(copies().await, 0, "a dropped slot keeps no merger");
                wait_until("the swap is on air", || slots_on_air(2)).await;
                assert!(!on_air("in-a") && !on_air("in-b"), "nor anything on air");

                // A swap holds the next one off until it is dropped — the
                // caller's persist included — and the next one's no-op check
                // finds the plan the first left running.
                let wanted = with_marker(assembly(50, true));
                let mut first = runtime.begin_assembly_swap().await;
                let second = tokio::spawn({
                    let runtime = runtime.clone();
                    let wanted = wanted.clone();
                    async move { runtime.begin_assembly_swap().await.runs(&wanted).await }
                });
                let on_air = first.replace(wanted, Default::default(), None).await.expect("swap");
                assert!(matches!(on_air, crate::engine::flow::SwapOutcome::OnAir));
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(!second.is_finished(), "a second swap waits for the first");
                drop(first);
                assert!(second.await.expect("second swap"), "and finds the first's plan running");
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
        let left: Vec<_> =
            fm.node_es_bus().keys().into_iter().filter(|(k, _)| k.starts_with("hitless:f1:")).collect();
        assert!(left.is_empty(), "a stopped flow's Hitless channels are released: {left:?}");
        // Let any fan-in that saw a channel close report it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(event) = events.try_recv() {
            let code = event.details.as_ref().and_then(|d| d["error_code"].as_str());
            assert_ne!(code, Some("pid_bus_slot_source_closed"), "{}", event.message);
        }
    }

    /// A `config.json` holding an assembly whose PMT would not fit one TS
    /// packet loads, and only that flow is refused at its start
    /// (`pid_bus_psi_too_large`, Critical, naming the flow and the counts),
    /// the node's other flows starting as usual. A running flow refuses a
    /// plan swap past the limit the same way and keeps its plan on air.
    /// Until the limit, such a flow started, its assembler thread panicked
    /// writing the PMT past its packet, and the flow read running and sent
    /// nothing; a swap across it was acked and saved.
    #[tokio::test]
    async fn an_assembly_past_one_psi_packet_is_refused_at_start_alone() {
        let (fm, mut events) = make_fm_with_events();
        let assembly = |input_id: &str, streams: u16| -> crate::config::models::FlowAssembly {
            serde_json::from_value(serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": input_id, "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams":
                    (0..streams).map(|i| serde_json::json!({
                        "source": { "type": "pid", "input_id": input_id, "source_pid": 256 + i },
                        "out_pid": 256 + i, "stream_type": 27
                    })).collect::<Vec<_>>()
                }]
            }))
            .expect("assembly fixture")
        };
        let flow = |id: &str, input_id: &str, streams: u16| -> crate::config::models::FlowConfig {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "input_ids": [input_id], "output_ids": [],
                "assembly": assembly(input_id, streams)
            }))
            .expect("flow fixture")
        };
        let cfg = crate::config::models::AppConfig {
            inputs: vec![
                input(serde_json::json!({
                    "id": "in-wide", "name": "in-wide", "type": "udp", "bind_addr": "127.0.0.1:41946"
                })),
                input(serde_json::json!({
                    "id": "in-ok", "name": "in-ok", "type": "udp", "bind_addr": "127.0.0.1:41947"
                })),
            ],
            flows: vec![flow("wide", "in-wide", 34), flow("ok", "in-ok", 2)],
            ..Default::default()
        };
        crate::config::validation::validate_config(&cfg).expect("the node boots on it");

        let refused = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .err()
            .expect("the wide flow does not start");
        assert!(refused.to_string().contains("pid_bus_psi_too_large"), "{refused}");
        assert!(fm.get_runtime("wide").is_none());
        let critical = std::iter::from_fn(|| events.try_recv().ok())
            .find(|e| e.details.as_ref().is_some_and(|d| d["error_code"] == "pid_bus_psi_too_large"))
            .expect("a Critical names the refusal");
        assert_eq!(critical.severity, crate::manager::events::EventSeverity::Critical);
        assert_eq!(critical.flow_id.as_deref(), Some("wide"));
        let details = critical.details.expect("details");
        assert_eq!((details["program_number"].as_u64(), details["streams"].as_u64()), (Some(1), Some(34)));
        assert_eq!(details["max_streams"].as_u64(), Some(33));

        let runtime = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[1]).expect("resolve"))
            .await
            .expect("the other flow starts");
        let checks = tokio::spawn({
            let runtime = runtime.clone();
            async move {
                let mut swap = runtime.begin_assembly_swap().await;
                let err = swap
                    .replace(assembly("in-ok", 34), Default::default(), None)
                    .await
                    .expect_err("a swap past the limit is refused");
                assert!(err.to_string().contains("pid_bus_psi_too_large"), "{err}");
                assert!(swap.runs(&assembly("in-ok", 2)).await, "the old plan stays on air");
                let at_the_limit = swap
                    .replace(assembly("in-ok", 33), Default::default(), None)
                    .await
                    .expect("a swap to the limit is taken");
                assert!(matches!(at_the_limit, crate::engine::flow::SwapOutcome::OnAir));
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("ok").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// A plan swap is saved only onto the run it swapped. A swap racing an
    /// `update_flow` / `update_config` that restarted the flow onto another
    /// plan, or a stop, swapped a run that is gone: saved after the
    /// restart's own, its plan sat in `config.json` and `GetConfig` while
    /// the other ran, and took over at the next start. It is refused,
    /// `pid_bus_assembly_swap_superseded`, with the config untouched.
    #[tokio::test]
    async fn a_plan_swap_is_saved_only_onto_the_run_it_swapped() {
        let fm = make_fm();
        let assembly = |marker: bool| -> crate::config::models::FlowAssembly {
            let mut streams = vec![serde_json::json!({
                "source": { "type": "pid", "input_id": "in-c", "source_pid": 256 },
                "out_pid": 256, "stream_type": 27
            })];
            if marker {
                streams.push(serde_json::json!({
                    "source": { "type": "pid", "input_id": "in-c", "source_pid": 258 },
                    "out_pid": 258, "stream_type": 15
                }));
            }
            serde_json::from_value(serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": "in-c", "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": streams }]
            }))
            .expect("assembly fixture")
        };
        let flow = serde_json::json!({
            "id": "f1", "name": "f1", "input_ids": ["in-c"], "output_ids": [],
            "assembly": assembly(false)
        });
        let cfg = crate::config::models::AppConfig {
            inputs: vec![input(serde_json::json!({
                "id": "in-c", "name": "in-c", "type": "udp", "bind_addr": "127.0.0.1:41937"
            }))],
            flows: vec![serde_json::from_value(flow).expect("flow fixture")],
            ..Default::default()
        };
        let code = |e: &anyhow::Error| {
            e.downcast_ref::<crate::engine::flow::AssemblySwapError>().map(|e| e.code)
        };
        let saved = |config: &crate::config::models::AppConfig| config.flows[0].assembly.clone();

        // A swap on the run that runs is saved.
        let first = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        // A failed assertion must not leave the flow running: its input
        // thread would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                let mut swap = first.begin_assembly_swap().await;
                let on_air =
                    swap.replace(assembly(true), Default::default(), None).await.expect("swap");
                assert!(matches!(on_air, crate::engine::flow::SwapOutcome::OnAir));
                let mut config = cfg.clone();
                swap.record(&mut config, assembly(true)).expect("the run swapped runs");
                assert_eq!(saved(&config), Some(assembly(true)));

                // The flow restarts onto its configured plan while the swap
                // is held: the swap no longer saves.
                fm.destroy_flow("f1").await.expect("stop");
                let second = fm
                    .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
                    .await
                    .expect("restart");
                let mut config = cfg.clone();
                let err = swap.record(&mut config, assembly(true)).expect_err("a restarted flow");
                assert_eq!(code(&err), Some("pid_bus_assembly_swap_superseded"));
                assert_eq!(saved(&config), Some(assembly(false)), "the config keeps the plan that runs");
                drop(swap);

                // Nor onto a run that stopped.
                let swap = second.begin_assembly_swap().await;
                second.stop().await;
                let err = swap.record(&mut config, assembly(true)).expect_err("a stopped flow");
                assert_eq!(code(&err), Some("pid_bus_assembly_swap_superseded"));
                assert_eq!(saved(&config), Some(assembly(false)));
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// A restart reads the flow's config only once the old run has gone: a
    /// plan swap saved before the restart is the plan the flow restarts on,
    /// and one still in flight when the restart replaces the run is refused,
    /// so `config.json` never names a plan the flow does not run. The REST
    /// restart and IS-05 activation used to resolve the config first and stop
    /// the flow after, and a swap saved in between was saved while the flow
    /// restarted on the plan read before it. Here the config is held for
    /// writing while the restart runs: resolving first, it could not stop the
    /// flow at all.
    #[tokio::test]
    async fn a_restart_reads_the_config_once_the_old_run_has_gone() {
        use std::time::Duration;
        let fm = make_fm();
        let assembly = |out_pid: u16| -> crate::config::models::FlowAssembly {
            serde_json::from_value(serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": "in-c", "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [{
                    "source": { "type": "pid", "input_id": "in-c", "source_pid": 256 },
                    "out_pid": out_pid, "stream_type": 27
                }] }]
            }))
            .expect("assembly fixture")
        };
        let flow = serde_json::json!({
            "id": "f1", "name": "f1", "input_ids": ["in-c"], "output_ids": [],
            "assembly": assembly(256)
        });
        let cfg = crate::config::models::AppConfig {
            inputs: vec![input(serde_json::json!({
                "id": "in-c", "name": "in-c", "type": "udp", "bind_addr": "127.0.0.1:41936"
            }))],
            flows: vec![serde_json::from_value(flow).expect("flow fixture")],
            ..Default::default()
        };
        let first = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        let config = Arc::new(tokio::sync::RwLock::new(cfg));
        // A failed assertion must not leave the flow running: its input
        // thread would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                // Saved before the restart: the flow restarts on it.
                let swap = first.begin_assembly_swap().await;
                swap.record(&mut *config.write().await, assembly(300)).expect("the run runs");
                drop(swap);
                let second = fm.restart_from_config(&config, "f1").await.expect("restart");
                assert!(second.begin_assembly_swap().await.runs(&assembly(300)).await);

                // In flight when the restart replaces the run: refused.
                let swap = second.begin_assembly_swap().await;
                let mut held = config.write().await;
                let restart = tokio::spawn({
                    let (fm, config) = (fm.clone(), config.clone());
                    async move { fm.restart_from_config(&config, "f1").await }
                });
                for _ in 0..300 {
                    if fm.get_runtime("f1").is_none() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(fm.get_runtime("f1").is_none(), "the old run stops before the config is read");
                swap.record(&mut held, assembly(400)).expect_err("its run is gone");
                drop(held);
                drop(swap);
                let third = restart.await.expect("join").expect("restart");
                assert!(third.begin_assembly_swap().await.runs(&assembly(300)).await);
                assert_eq!(config.read().await.flows[0].assembly, Some(assembly(300)));
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// An assembly of `slots`, each the JSON of a slot's source, on one
    /// program: out PIDs 512 up, the PCR on PID 256 of `pcr_input`.
    fn assembly_of(pcr_input: &str, slots: &[serde_json::Value]) -> crate::config::models::FlowAssembly {
        let streams: Vec<_> = slots
            .iter()
            .enumerate()
            .map(|(i, source)| {
                serde_json::json!({ "source": source, "out_pid": 512 + i, "stream_type": 27 })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "kind": "spts",
            "pcr_source": { "input_id": pcr_input, "pid": 256 },
            "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": streams }]
        }))
        .expect("assembly fixture")
    }

    fn pid_source(input: &str, pid: u16) -> serde_json::Value {
        serde_json::json!({ "type": "pid", "input_id": input, "source_pid": pid })
    }

    /// A Switch source with a leg on PID `pid` of each of `legs`, the first
    /// its initial one.
    fn switch_source(legs: &[&str], pid: u16) -> serde_json::Value {
        serde_json::json!({
            "type": "switch",
            "initial_input_id": legs[0],
            "legs": legs.iter().map(|leg| pid_source(leg, pid)).collect::<Vec<_>>()
        })
    }

    /// Flow `f1` of `members` with `assembly`, over UDP inputs a, b and c on
    /// `port` and the two after it, `active` on air.
    fn assembled_flow(
        port: u16,
        members: &[&str],
        active: &str,
        assembly: &crate::config::models::FlowAssembly,
    ) -> crate::config::models::ResolvedFlow {
        let udp = |(i, id): (usize, &&str)| {
            input(serde_json::json!({
                "id": id, "name": id, "active": *id == active, "type": "udp",
                "bind_addr": format!("127.0.0.1:{}", port + i as u16)
            }))
        };
        let cfg = crate::config::models::AppConfig {
            inputs: ["a", "b", "c"].iter().enumerate().map(udp).collect(),
            flows: vec![serde_json::from_value(serde_json::json!({
                "id": "f1", "name": "f1", "input_ids": members, "output_ids": [],
                "assembly": assembly
            }))
            .expect("flow fixture")],
            ..Default::default()
        };
        cfg.resolve_flow(&cfg.flows[0]).expect("resolve")
    }

    /// Wait until `f1` plays from exactly `inputs` of a, b and c.
    async fn plays(runtime: &Arc<crate::engine::flow::FlowRuntime>, inputs: &[&str]) {
        for _ in 0..300 {
            if ["a", "b", "c"].iter().all(|id| runtime.stats.on_air.contains(id) == inputs.contains(id)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {inputs:?} on air");
    }

    /// The PCR_PID of the next PMT on PID 4096 of `out`.
    async fn pmt_pcr_pid(out: &mut broadcast::Receiver<RtpPacket>) -> u16 {
        use crate::engine::ts_parse::{ts_pid, ts_pusi};
        let pmt = async {
            loop {
                let bundle = out.recv().await.expect("the flow runs");
                for p in bundle.data.chunks_exact(188) {
                    if ts_pid(p) == 4096 && ts_pusi(p) {
                        return u16::from_be_bytes([p[13], p[14]]) & 0x1FFF;
                    }
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), pmt).await.expect("a PMT")
    }

    /// Waits for a PMT on PID 4096 of `out` that names `pcr_pid` as its
    /// PCR_PID. A receiver subscribed just after a plan swap can still read
    /// the PMT the last PSI tick put in the assembler's bundle before the
    /// swap, so the first PMT it sees may name the old plan's PCR_PID.
    async fn awaits_pmt_pcr_pid(out: &mut broadcast::Receiver<RtpPacket>, pcr_pid: u16) {
        let mut seen = Vec::new();
        let named = async {
            loop {
                let pid = pmt_pcr_pid(out).await;
                if pid == pcr_pid {
                    return;
                }
                seen.push(pid);
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(5), named).await.is_err() {
            panic!("no PMT named PCR_PID {pcr_pid}; seen {seen:?}");
        }
    }

    /// The details of the `pid_bus_master_clock_mismatch` events raised, all
    /// Critical, with their text.
    fn mismatches(
        events: &mut tokio::sync::mpsc::Receiver<crate::manager::events::Event>,
    ) -> Vec<(serde_json::Value, String)> {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| Some((e.details?, e.message, e.severity)))
            .filter(|(d, ..)| d["error_code"] == "pid_bus_master_clock_mismatch")
            .map(|(d, message, severity)| {
                assert_eq!(severity, EventSeverity::Critical);
                (d, message)
            })
            .collect()
    }

    /// Run `checks` on `fm`'s flows, and stop `f1` whether they pass or not: a
    /// flow left running would hold the test runtime's shutdown forever.
    async fn then_stop(fm: &Arc<FlowManager>, checks: impl Future<Output = ()> + Send + 'static) {
        let outcome = tokio::spawn(checks).await;
        let _ = fm.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// A program switched between two independent encoders starts, follows
    /// a Take, and starts again on the input the Take left active. It did
    /// neither: two UDP inputs are two clocks, and the PCR source is one leg
    /// of its slot, which a restart on the other looked for in vain
    /// (`pid_bus_pcr_source_unresolved`).
    #[tokio::test]
    async fn a_switch_between_two_encoders_starts_and_restarts() {
        let (fm, mut events) = make_fm_with_events();
        let legs = ["a", "b"];
        let slots = [switch_source(&legs, 256), switch_source(&legs, 257)];
        let assembly = assembly_of("a", &slots);
        let runtime = fm
            .create_flow(assembled_flow(42101, &legs, "a", &assembly))
            .await
            .expect("two encoders, switched as one");
        let checks = {
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                plays(&runtime, &["a"]).await;
                fm.switch_active_input("f1", "b", None).await.expect("a Take");
                plays(&runtime, &["b"]).await;
            }
        };
        then_stop(&fm, checks).await;

        // The PCR stays on the slot whose leg it names, or goes to the first
        // slot that reads its input when it names none.
        let second = assembly_of("a", &[switch_source(&legs, 257), switch_source(&legs, 256)]);
        let elsewhere = assembly_of("a", &[switch_source(&legs, 258), switch_source(&legs, 259)]);
        let pinned = assembly_of("a", &[pid_source("other", 257), pid_source("a", 258)]);
        for (assembly, plays_from, pcr_out_pid) in [
            (assembly, "b", 512),
            (second, "b", 513),
            (elsewhere, "b", 512),
            (pinned, "a", 513),
        ] {
            let runtime = fm
                .create_flow(assembled_flow(42101, &legs, "b", &assembly))
                .await
                .expect("a start on the other leg");
            let mut out = runtime.broadcast_tx.subscribe();
            let checks = {
                let runtime = runtime.clone();
                async move {
                    plays(&runtime, &[plays_from]).await;
                    assert_eq!(pmt_pcr_pid(&mut out).await, pcr_out_pid);
                }
            };
            then_stop(&fm, checks).await;
        }
        assert!(mismatches(&mut events).is_empty());
    }

    /// Seed `catalogue` as if its input's PMT listed PID 256 as H.264 and PID
    /// 257 as `second`.
    fn seed_pmt(catalogue: &crate::engine::ts_psi_catalog::PsiCatalogStore, second: u8) {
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

    /// A Take that would put a slot's leg of another codec under the slot's
    /// PMT is refused whole: the active input stays, nothing goes on air from
    /// the input, the error carries `pid_bus_take_stream_type_mismatch` and
    /// the Warning of that code is the one event; no "switched" event says
    /// otherwise. Once the input's PMT names the slot's codec the same Take
    /// is made. The active input used to move before the assembler was asked.
    #[tokio::test]
    async fn a_take_to_a_leg_of_another_codec_moves_nothing() {
        use crate::engine::ts_assembler::TakeRefused;
        let (fm, mut events) = make_fm_with_events();
        let legs = ["a", "b"];
        let assembly = assembly_of("a", &[switch_source(&legs, 256), switch_source(&legs, 257)]);
        let runtime = fm
            .create_flow(assembled_flow(42160, &legs, "a", &assembly))
            .await
            .expect("a switched program");
        let catalogue = runtime.stats.per_input_counters.get("b").expect("b's counters").psi_catalog.clone();
        let seed = move |second: u8| seed_pmt(&catalogue, second);
        let checks = {
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                plays(&runtime, &["a"]).await;
                while events.try_recv().is_ok() {}
                seed(0x24);
                let err = fm.switch_active_input("f1", "b", None).await.expect_err("refused");
                let refused = err.downcast_ref::<TakeRefused>().expect("a refused Take");
                assert_eq!(refused.code, TakeRefused::STREAM_TYPE_MISMATCH);
                assert_eq!(runtime.active_input_tx.borrow().as_str(), "a");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                plays(&runtime, &["a"]).await;
                let said: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                    .map(|e| (e.severity, e.details.map(|d| d["error_code"].clone()), e.message))
                    .collect();
                assert_eq!(said.len(), 1, "{said:?}");
                assert_eq!(said[0].0, EventSeverity::Warning);
                assert_eq!(said[0].1, Some(TakeRefused::STREAM_TYPE_MISMATCH.into()));

                seed(27);
                fm.switch_active_input("f1", "b", None).await.expect("the same Take, matched");
                assert_eq!(runtime.active_input_tx.borrow().as_str(), "b");
                plays(&runtime, &["b"]).await;
            }
        };
        then_stop(&fm, checks).await;
    }

    /// A Take to an input that joined the flow after its assembler started is
    /// judged by that input's PMT as well. The assembler's catalogues were
    /// gathered at its start, when the input did not run, and an input's
    /// catalogue is made when it joins, so the assembler had none for it and
    /// made the Take to a leg of another codec unjudged.
    #[tokio::test]
    async fn a_take_to_an_input_that_joined_is_judged_by_its_pmt() {
        use crate::engine::ts_assembler::TakeRefused;
        let (fm, mut events) = make_fm_with_events();
        let legs = ["a", "c"];
        let assembly = assembly_of("a", &[switch_source(&legs, 256), switch_source(&legs, 257)]);
        let runtime = fm
            .create_flow(assembled_flow(42180, &["a"], "a", &assembly))
            .await
            .expect("a switched program, c not yet a member");
        let checks = {
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                plays(&runtime, &["a"]).await;
                let c = input(serde_json::json!({
                    "id": "c", "name": "c", "type": "udp", "bind_addr": "127.0.0.1:42182"
                }));
                fm.add_input("f1", c).await.expect("c joins");
                let catalogue =
                    runtime.stats.per_input_counters.get("c").expect("c's counters").psi_catalog.clone();
                while events.try_recv().is_ok() {}
                seed_pmt(&catalogue, 0x24);
                let err = fm.switch_active_input("f1", "c", None).await.expect_err("refused");
                let refused = err.downcast_ref::<TakeRefused>().expect("a refused Take");
                assert_eq!(refused.code, TakeRefused::STREAM_TYPE_MISMATCH);
                assert_eq!(runtime.active_input_tx.borrow().as_str(), "a");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                plays(&runtime, &["a"]).await;
                let said: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                    .filter_map(|e| e.details)
                    .filter(|d| d["error_code"] == TakeRefused::STREAM_TYPE_MISMATCH)
                    .map(|d| (d["input_id"].clone(), d["out_pid"].clone(), d["leg_stream_type"].clone()))
                    .collect();
                assert_eq!(said, [("c".into(), 513.into(), 0x24.into())]);

                seed_pmt(&catalogue, 27);
                fm.switch_active_input("f1", "c", None).await.expect("the same Take, matched");
                assert_eq!(runtime.active_input_tx.borrow().as_str(), "c");
                plays(&runtime, &["c"]).await;
            }
        };
        then_stop(&fm, checks).await;
    }

    /// An input that joins a running assembled flow is read by its PMT as one
    /// the flow started with is, before any Take to it: where its PMT has the
    /// PCR of a Switch leg on it on a PID of its own, the assembler takes that
    /// PID's PCR feed, so a Take to it finds the PCR it waits for. Its
    /// catalogue never reached the assembler, which took no feed of it.
    #[tokio::test]
    async fn an_input_that_joined_is_read_by_its_pmt_before_a_take() {
        use crate::engine::ts_psi_catalog::*;
        let (fm, _events) = make_fm_with_events();
        let legs = ["a", "c"];
        let assembly = assembly_of("a", &[switch_source(&legs, 256), switch_source(&legs, 257)]);
        let runtime = fm
            .create_flow(assembled_flow(42200, &["a"], "a", &assembly))
            .await
            .expect("a switched program, c not yet a member");
        let checks = {
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                plays(&runtime, &["a"]).await;
                let c = input(serde_json::json!({
                    "id": "c", "name": "c", "type": "udp", "bind_addr": "127.0.0.1:42202"
                }));
                fm.add_input("f1", c).await.expect("c joins");
                let catalogue =
                    runtime.stats.per_input_counters.get("c").expect("c's counters").psi_catalog.clone();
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
                    pcr_pid: Some(0x1FE),
                    streams: vec![stream(256, 27), stream(257, 27)],
                };
                PsiCatalogStore::seed_for_test(
                    &catalogue,
                    PsiCatalog { programs: vec![program], last_updated_us: 1 },
                );
                let feeds = || fm.node_es_bus().sender_for("c", 0x1FE, 0).receiver_count();
                for _ in 0..300 {
                    if feeds() == 1 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                assert_eq!(feeds(), 1, "c's PCR feed, with no Take to c");
                assert_eq!(runtime.active_input_tx.borrow().as_str(), "a");
            }
        };
        then_stop(&fm, checks).await;
    }

    /// A Hitless slot whose backup is on an input that is not running when
    /// the slot starts — a saved member a failed bind rolled back, or an
    /// input a plan swap named — takes that input when it is hot-added under
    /// it (edge#247): the add is not refused, the plan and the slot's merger
    /// are the ones it had, nothing goes off air, and the slot fails over to
    /// the new leg and back. End to end: datagrams into each input's UDP
    /// socket, through its demuxer and the bus to the merger, and on through
    /// the assembler out of the flow. Up to 0.119.0 the add was refused
    /// `hitless_leg_change_requires_restart`, and the slot ran on its primary
    /// alone until the flow restarted.
    #[tokio::test]
    async fn a_hitless_slot_takes_a_leg_hot_added_under_it() {
        use crate::engine::ts_es_bus::EsPacket;
        use crate::engine::ts_parse::extract_pes_pts;
        use std::time::Duration;
        let (fm, mut events) = make_fm_with_events();
        let port = 42210;
        let (b_port, c_port) = (port + 1, port + 2);
        let hitless = serde_json::json!({
            "type": "hitless", "stall_ms": 100,
            "primary": pid_source("b", 257), "backup": pid_source("c", 257)
        });
        let assembly = assembly_of("a", &[pid_source("a", 256), hitless]);
        let runtime = fm
            .create_flow(assembled_flow(port, &["a", "b"], "a", &assembly))
            .await
            .expect("a Hitless slot whose backup's input is not running");
        let checks = {
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                let bus = fm.node_es_bus();
                // Taken before the add: what the slot forwards after it comes
                // out of the channel it had, so out of the merger it had.
                let (merged, merged_pid) = runtime.hitless_bus_key(513);
                let mut merged_rx = bus.subscribe(&merged, merged_pid);
                let mut out = runtime.broadcast_tx.subscribe();
                let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("a sender");
                // One round: a's PCR and ES on 256, and PID 257 from each
                // input whose port is in `legs`, b's stamped from 900 000 000
                // and c's from 1 800 000 000, so a packet out of the merger
                // says which leg it came from.
                let round = |i: u64, legs: &[u16]| {
                    let stamp = 3_600 * i;
                    for pcr in [true, false] {
                        let _ = sock.send_to(&es_packet(256, 900_000_000 + stamp, pcr).payload, ("127.0.0.1", port));
                    }
                    for &leg in legs {
                        let base = if leg == b_port { 900_000_000 } else { 1_800_000_000 };
                        let _ = sock.send_to(&es_packet(257, base + stamp, false).payload, ("127.0.0.1", leg));
                    }
                };
                // The legs the merger forwarded within `wait`, by stamp.
                async fn forwarded(rx: &mut broadcast::Receiver<EsPacket>, wait: Duration) -> Vec<char> {
                    let end = tokio::time::Instant::now() + wait;
                    let mut legs = Vec::new();
                    while let Ok(Ok(es)) = tokio::time::timeout_at(end, rx.recv()).await {
                        match extract_pes_pts(&es.payload) {
                            Some(pts) if pts >= 1_800_000_000 => legs.push('c'),
                            Some(_) => legs.push('b'),
                            None => {}
                        }
                    }
                    legs
                }
                // Send rounds on `legs` until the merger forwards `leg`;
                // whether it did within about 3 s.
                let i = std::sync::atomic::AtomicU64::new(0);
                let next = || i.fetch_add(1, Ordering::Relaxed) + 1;
                let mut until_forwarded = async |legs: &[u16], leg: char| {
                    for _ in 0..60 {
                        round(next(), legs);
                        if forwarded(&mut merged_rx, Duration::from_millis(50)).await.contains(&leg) {
                            return true;
                        }
                    }
                    false
                };

                assert!(until_forwarded(&[b_port], 'b').await, "the primary, b, forwarded");
                plays(&runtime, &["a", "b"]).await;

                let c = input(serde_json::json!({
                    "id": "c", "name": "c", "type": "udp", "bind_addr": format!("127.0.0.1:{c_port}")
                }));
                fm.add_input("f1", c).await.expect("c joins: the slot reads it as its backup");
                let mut members = fm.running_input_ids("f1").await.expect("running");
                members.sort();
                assert_eq!(members, ["a", "b", "c"]);

                // b stops: the slot fails over to c, which it reads through
                // the merger it had.
                assert!(until_forwarded(&[c_port], 'c').await, "the slot fails over to c");
                plays(&runtime, &["a", "c"]).await;
                // And c goes out of the flow on the slot's out_pid: once what
                // b sent has gone, nothing but c sends PID 257.
                let _ = es_out(&mut out, &[513], Duration::from_millis(300)).await;
                let mut seen = Vec::new();
                for _ in 0..20 {
                    round(next(), &[c_port]);
                    seen.extend(es_out(&mut out, &[513], Duration::from_millis(50)).await);
                    if seen.iter().any(|s| s.2.is_some()) {
                        break;
                    }
                }
                assert!(seen.iter().any(|s| s.2.is_some()), "c's ES out of the flow: {seen:?}");

                // b comes back: the slot returns to its primary.
                assert!(until_forwarded(&[b_port, c_port], 'b').await, "the slot returns to b");
                plays(&runtime, &["a", "b"]).await;

                assert_eq!(runtime.current_assembly.lock().await.as_ref(), Some(&assembly), "the plan it had");
                assert!(bus.keys().contains(&(merged, merged_pid)), "and its merger's channel");
                let said: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                    .filter(|e| e.severity != EventSeverity::Info)
                    .map(|e| e.message)
                    .collect();
                assert!(!said.iter().any(|m| m.contains("'c'")), "nothing refused of c: {said:?}");
            }
        };
        then_stop(&fm, checks).await;
    }

    /// A Hitless leg's input hot-added under its slot is taken back out by
    /// the rollback of a failed add (edge#247), which `remove_input` still
    /// refuses: the members are the ones the flow had, the plan and the
    /// merger's channel are kept, and the input can be added again.
    #[tokio::test]
    async fn a_hitless_leg_hot_added_under_its_slot_is_rolled_back() {
        let (fm, _events) = make_fm_with_events();
        let port = 42220;
        let hitless = serde_json::json!({
            "type": "hitless", "primary": pid_source("b", 257), "backup": pid_source("c", 257)
        });
        let assembly = assembly_of("a", &[pid_source("a", 256), hitless]);
        let runtime = fm
            .create_flow(assembled_flow(port, &["a", "b"], "a", &assembly))
            .await
            .expect("a Hitless slot whose backup's input is not running");
        let checks = {
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                let members = async || {
                    let mut members = fm.running_input_ids("f1").await.expect("running");
                    members.sort();
                    members
                };
                let c = || {
                    input(serde_json::json!({
                        "id": "c", "name": "c", "type": "udp", "bind_addr": format!("127.0.0.1:{}", port + 2)
                    }))
                };
                let merged = runtime.hitless_bus_key(513);
                fm.add_input("f1", c()).await.expect("c joins");
                let code = |e: anyhow::Error| {
                    e.downcast_ref::<crate::engine::flow::InputMembershipError>().map(|m| m.code)
                };
                let refused = fm.remove_input("f1", "c").await.expect_err("a leg is not removed");
                assert_eq!(code(refused), Some("pid_bus_input_in_use"));
                assert_eq!(members().await, ["a", "b", "c"]);

                fm.roll_back_added_input("f1", "c").await.expect("rolled back");
                assert_eq!(members().await, ["a", "b"]);
                assert_eq!(runtime.current_assembly.lock().await.as_ref(), Some(&assembly), "the plan it had");
                assert!(fm.node_es_bus().keys().contains(&merged), "and its merger's channel");
                let gone = fm.roll_back_added_input("f1", "c").await.expect_err("nothing to roll back");
                assert_eq!(code(gone), Some("input_not_member"));

                fm.add_input("f1", c()).await.expect("c joins again");
                assert_eq!(members().await, ["a", "b", "c"]);
            }
        };
        then_stop(&fm, checks).await;
    }

    /// What still does not start: two encoders in one program, or a Switch
    /// slot beside one that stays behind on a Take. The event names the two
    /// inputs, and the Take.
    #[tokio::test]
    async fn a_program_of_two_clocks_does_not_start() {
        let (fm, mut events) = make_fm_with_events();
        let pinned = assembly_of("a", &[pid_source("a", 256), pid_source("b", 257)]);
        let beside = assembly_of("a", &[switch_source(&["a", "b"], 256), pid_source("a", 257)]);
        for (assembly, slot_input, reference_input, take) in
            [(pinned, "b", "a", None), (beside, "a", "b", Some("b"))]
        {
            let err = match fm.create_flow(assembled_flow(42104, &["a", "b"], "a", &assembly)).await {
                Ok(_) => {
                    let _ = fm.destroy_flow("f1").await;
                    panic!("two clocks in one program start");
                }
                Err(e) => e.to_string(),
            };
            let raised = mismatches(&mut events);
            let [(details, message)] = raised.as_slice() else { panic!("{raised:?}") };
            assert_eq!(err, *message, "the refusal is the event's text");
            assert!(message.starts_with("flow 'f1': program 1 slot 0x0201"), "{message}");
            assert_eq!(details["slot_out_pid"], 513);
            assert_eq!(details["slot_input_id"], slot_input);
            assert_eq!(details["slot_clock"], format!("source_pcr:input={slot_input}"));
            assert_eq!(details["reference_out_pid"], 512);
            assert_eq!(details["reference_input_id"], reference_input);
            assert_eq!(details["reference_clock"], format!("source_pcr:input={reference_input}"));
            assert_eq!(details["take_input_id"], serde_json::json!(take));
        }
    }

    /// The same of a plan swapped in, on a running flow: a split program is
    /// refused and the running plan plays on, and a switched one goes on air
    /// where the Take left the program.
    #[tokio::test]
    async fn a_plan_swap_is_judged_like_a_start() {
        let (fm, mut events) = make_fm_with_events();
        let legs = ["a", "b"];
        let pair = vec![switch_source(&legs, 256), switch_source(&legs, 257)];
        let runtime = fm
            .create_flow(assembled_flow(42107, &legs, "a", &assembly_of("a", &pair)))
            .await
            .expect("create_flow");
        let checks = {
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                plays(&runtime, &["a"]).await;
                fm.switch_active_input("f1", "b", None).await.expect("a Take");
                plays(&runtime, &["b"]).await;

                let mut beside = pair.clone();
                beside.push(pid_source("a", 258));
                let err = runtime
                    .replace_assembly(assembly_of("a", &beside), None)
                    .await
                    .expect_err("a slot left on a");
                let raised = mismatches(&mut events);
                let [(details, message)] = raised.as_slice() else { panic!("{raised:?}") };
                assert_eq!(err.to_string(), *message);
                assert!(message.starts_with("flow 'f1': replace_assembly rejected — program 1"));
                assert_eq!(details["slot_out_pid"], 514);
                assert_eq!(details["take_input_id"], "b");
                plays(&runtime, &["b"]).await;

                let mut third = pair.clone();
                third.push(switch_source(&legs, 258));
                runtime.replace_assembly(assembly_of("a", &third), None).await.expect("a switched slot");
                plays(&runtime, &["b"]).await;
                fm.switch_active_input("f1", "a", None).await.expect("a Take back");
                plays(&runtime, &["a"]).await;

                // As at a start, the PCR source is a leg of its slot, on air
                // or not, or the first slot's that reads its input.
                let reversed = |pid: u16| switch_source(&["b", "a"], pid);
                for (slots, pcr_out_pid) in [
                    ([reversed(257), reversed(256)], 513),
                    ([reversed(260), reversed(261)], 512),
                ] {
                    runtime
                        .replace_assembly(assembly_of("b", &slots), None)
                        .await
                        .expect("a PCR source on a leg that is not on air");
                    let mut out = runtime.broadcast_tx.subscribe();
                    awaits_pmt_pcr_pid(&mut out, pcr_out_pid).await;
                }
                assert!(mismatches(&mut events).is_empty());
            }
        };
        then_stop(&fm, checks).await;
    }

    /// A packet on `pid`, opening a PES stamped `pts` (90 kHz), or with a PCR
    /// of that and nothing else.
    fn es_packet(pid: u16, stamp: u64, pcr: bool) -> crate::engine::ts_es_bus::EsPacket {
        let mut p = [0xFFu8; 188];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8 | if pcr { 0 } else { 0x40 };
        p[2] = pid as u8;
        if pcr {
            p[3] = 0x20;
            p[4] = 183;
            p[5] = 0x10;
            let base = stamp << 7;
            p[6..10].copy_from_slice(&((base >> 8) as u32).to_be_bytes());
            p[10] = (base as u8) | 0x7E;
            p[11] = 0;
        } else {
            p[3] = 0x10;
            p[4..9].copy_from_slice(&[0, 0, 1, 0xE0, 0]);
            p[9..13].copy_from_slice(&[0, 0x80, 0x80, 5]);
            p[13] = 0x21 | ((stamp >> 29) & 0x0E) as u8;
            p[14] = (stamp >> 22) as u8;
            p[15] = 0x01 | ((stamp >> 14) & 0xFE) as u8;
            p[16] = (stamp >> 7) as u8;
            p[17] = 0x01 | ((stamp << 1) & 0xFE) as u8;
        }
        crate::engine::ts_es_bus::EsPacket {
            source_pid: pid,
            stream_type: 27,
            payload: bytes::Bytes::copy_from_slice(&p),
            is_pusi: !pcr,
            has_pcr: pcr,
            pcr: pcr.then_some(stamp * 300),
            recv_time_us: 0,
            upstream_seq: None,
        }
    }

    /// What goes out on `pids` in `wait`: the PID, and the PCR (27 MHz) or the
    /// PTS (90 kHz).
    async fn es_out(
        out: &mut broadcast::Receiver<RtpPacket>,
        pids: &[u16],
        wait: std::time::Duration,
    ) -> Vec<(u16, Option<u64>, Option<u64>)> {
        use crate::engine::ts_parse::{extract_pcr, extract_pes_pts, ts_pid};
        let end = tokio::time::Instant::now() + wait;
        let mut seen = Vec::new();
        while let Ok(Ok(bundle)) = tokio::time::timeout_at(end, out.recv()).await {
            let es = bundle.data.chunks_exact(188).filter(|p| pids.contains(&ts_pid(p)));
            seen.extend(es.map(|p| (ts_pid(p), extract_pcr(p), extract_pes_pts(p))));
        }
        seen
    }

    /// A swap between two encoders, or to another flow's input, is a cut that
    /// waits for the new one's PCR: what goes out of it ahead of that was
    /// stamped on the old one's clock by the output's clock rewriter, off by
    /// the difference of the two. An input that sends its PCR on another PID
    /// is not waited for longer than 2 s, and the event says so.
    #[tokio::test]
    async fn a_plan_swap_between_two_encoders_waits_for_the_new_ones_pcr() {
        use std::time::Duration;
        let (fm, mut events) = make_fm_with_events();
        let on = |id: &str| assembly_of(id, &[pid_source(id, 256), pid_source(id, 257)]);
        let runtime = fm
            .create_flow(assembled_flow(42120, &["a", "b"], "a", &on("a")))
            .await
            .expect("create_flow");
        let checks = {
            let (bus, runtime) = (fm.node_es_bus(), runtime.clone());
            let mut out = runtime.broadcast_tx.subscribe();
            async move {
                let send = |id: &str, pid: u16, stamp: u64, pcr: bool| {
                    let _ = bus.sender_for(id, pid, 27).send(es_packet(pid, stamp, pcr));
                };
                // A PES's distance from the PCR ahead of it, in milliseconds.
                let distance = |seen: &[(u16, Option<u64>, Option<u64>)]| -> Vec<i64> {
                    let mut pcr = None;
                    seen.iter()
                        .filter_map(|(_, p, pts)| {
                            pcr = p.or(pcr);
                            Some((*pts.as_ref()? as i64 - (pcr? / 300) as i64) / 90)
                        })
                        .collect()
                };
                let pids = [512, 513];
                let wait = Duration::from_millis(200);
                plays(&runtime, &["a"]).await;
                tokio::time::sleep(wait).await;
                send("a", 256, 9_000_000, true);
                send("a", 257, 9_000_000, false);
                tokio::time::sleep(wait).await;
                send("a", 256, 9_003_600, false);
                assert!(!distance(&es_out(&mut out, &pids, wait).await).is_empty(), "a plays");

                // Two encoders, and one that only another flow has.
                for (id, epoch) in [("b", 900_000_000), ("elsewhere", 1_800_000_000), ("a", 9_100_000)] {
                    runtime.replace_assembly(on(id), None).await.expect("swap");
                    send(id, 256, epoch, false);
                    send(id, 257, epoch, true);
                    send(id, 257, epoch, false);
                    assert_eq!(es_out(&mut out, &pids, wait).await, [], "{id}: held for its PCR");
                    send(id, 256, epoch, true);
                    tokio::time::sleep(wait).await;
                    send(id, 256, epoch + 3_600, false);
                    send(id, 257, epoch + 3_600, false);
                    let seen = es_out(&mut out, &pids, Duration::from_millis(500)).await;
                    assert!(seen.first().is_some_and(|s| s.1.is_some()), "{id}: the PCR first: {seen:?}");
                    assert_eq!(distance(&seen), [40, 40], "{id}: {seen:?}");
                }
                // One whose PCR is on neither PID: the PMT names a PID without.
                let mut separate = on("b");
                separate.pcr_source.as_mut().unwrap().pid = 510;
                runtime.replace_assembly(separate, None).await.expect("swap");
                let since = std::time::Instant::now();
                for pts in 0.. {
                    send("b", 257, 900_000_000 + 9_000 * pts, false);
                    if !es_out(&mut out, &pids, Duration::from_millis(100)).await.is_empty() {
                        break;
                    }
                    assert!(since.elapsed() < Duration::from_secs(10), "it goes out without");
                }
                assert!(since.elapsed() >= Duration::from_secs(2), "{:?}", since.elapsed());
                send("b", 257, 990_000_000, false);
                assert_eq!(es_out(&mut out, &pids, wait).await.len(), 1, "and from there on");
                let said: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                    .filter_map(|e| e.details)
                    .filter(|d| d["error_code"] == "pid_bus_swap_no_pcr")
                    .map(|d| (d["out_pid"].clone(), d["input_id"].clone(), d["source_pid"].clone()))
                    .collect();
                assert_eq!(said, [(512.into(), "b".into(), 256.into())]);
            }
        };
        then_stop(&fm, checks).await;
    }

    /// A source that has its PCR on a PID of its own, end to end: what reaches
    /// a UDP input — its PAT, a PMT naming PCR PID 0x1FE, the PCR there, the ES
    /// on 256 and 257 — goes out of the assembled flow with the PCR on out_pid
    /// 512, the PMT's PCR_PID (edge#233: none went out at all, and the PMT
    /// named a PCR_PID without one). A swap that takes the plan off the input
    /// lets go of its PCR PID.
    #[tokio::test]
    async fn an_assembled_program_carries_a_pcr_on_a_pid_of_its_own() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_section, pmt_section};
        use std::time::Duration;
        let fm = make_fm();
        let on = |id: &str| assembly_of(id, &[pid_source(id, 256), pid_source(id, 257)]);
        let port = 42140;
        let runtime = fm
            .create_flow(assembled_flow(port, &["a", "b"], "a", &on("a")))
            .await
            .expect("create_flow");
        let checks = {
            let (bus, runtime) = (fm.node_es_bus(), runtime.clone());
            let mut out = runtime.broadcast_tx.subscribe();
            async move {
                let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("a sender");
                let pat = pat_section(&[(1, 0x1000)], 0);
                let pmt = pmt_section(1, 0, 0x1FE, &[], &[(0x1B, 256, &[]), (0x0F, 257, &[])]);
                let psi = packetize_sections(0, &[&pat], 0).into_iter().chain(packetize_sections(0x1000, &[&pmt], 0));
                let psi: Vec<u8> = psi.flatten().collect();
                let mut seen = Vec::new();
                for i in 0..100u64 {
                    let stamp = 900_000_000 + 3_600 * i;
                    let mut datagram = psi.clone();
                    for (pid, pcr) in [(0x1FE, true), (256, false), (257, false)] {
                        datagram.extend_from_slice(&es_packet(pid, stamp, pcr).payload);
                    }
                    let _ = sock.send_to(&datagram, ("127.0.0.1", port));
                    seen.extend(es_out(&mut out, &[512, 513], Duration::from_millis(40)).await);
                    if seen.iter().filter(|s| s.0 == 512 && s.1.is_some()).count() >= 5 {
                        break;
                    }
                }
                let pcrs = seen.iter().filter(|s| s.0 == 512 && s.1.is_some()).count();
                assert!(pcrs >= 5, "the source's PCR on the PCR_PID: {seen:?}");
                assert!(seen.iter().any(|s| s.0 == 513 && s.2.is_some()), "and the ES: {seen:?}");
                assert_eq!(pmt_pcr_pid(&mut out).await, 512);
                assert_eq!(bus.sender_for("a", 0x1FE, 0).receiver_count(), 1);

                runtime.replace_assembly(on("b"), None).await.expect("swap off the input");
                for _ in 0..300 {
                    if bus.sender_for("a", 0x1FE, 0).receiver_count() == 0 {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("the PCR PID is still read");
            }
        };
        then_stop(&fm, checks).await;
    }

    /// An input an input-host flow owns, read by an assembled flow: the host,
    /// a passthrough flow, runs no demuxer, so the assembled flow holds the
    /// input's — at its start, and at a plan swap that brings the input,
    /// before the plan reaches the assembler — and lets it go when a swap
    /// takes the plan off the input, and at its stop (edge#232: a swap held
    /// none, and its slots on the input stayed dark). A Hitless slot's hosted
    /// legs are held alike: the slot's own source is its merger's bus key.
    /// What a swap puts on air is what the flow takes when an input's flow
    /// starts it: an input it swapped onto whose flow was not running, and
    /// no longer one it swapped off.
    #[tokio::test]
    async fn a_plan_on_a_hosted_input_holds_its_demuxer() {
        use std::time::Duration;
        let fm = make_fm();
        let (port, host_port) = (42130, 42132);
        let udp = |id: &str, port: u16| {
            input(serde_json::json!({
                "id": id, "name": id, "active": id != "b", "type": "udp",
                "passthrough_clock": true, "bind_addr": format!("127.0.0.1:{port}")
            }))
        };
        let pid = |input_id: &str, pid: u16| {
            serde_json::json!({ "type": "pid", "input_id": input_id, "source_pid": pid })
        };
        let hitless: crate::config::models::FlowAssembly = serde_json::from_value(serde_json::json!({
            "kind": "spts",
            "pcr_source": { "input_id": "a", "pid": 256 },
            "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                { "source": pid("a", 256), "out_pid": 512, "stream_type": 27 },
                { "source": { "type": "hitless", "primary": pid("h", 257), "backup": pid("h2", 257) },
                  "out_pid": 513, "stream_type": 27 }
            ]}]
        }))
        .expect("assembly fixture");
        let cfg = crate::config::models::AppConfig {
            inputs: vec![
                udp("a", port),
                udp("b", port + 1),
                udp("h", host_port),
                udp("h2", host_port + 1),
                udp("h3", host_port + 2),
            ],
            flows: vec![
                serde_json::from_value(serde_json::json!({
                    "id": "f1", "name": "f1", "input_ids": ["a", "b"], "output_ids": [],
                    "assembly": hitless
                }))
                .expect("flow fixture"),
                serde_json::from_value(serde_json::json!({
                    "id": "host", "name": "host", "input_ids": ["h"], "output_ids": []
                }))
                .expect("host fixture"),
                serde_json::from_value(serde_json::json!({
                    "id": "host3", "name": "host3", "input_ids": ["h3"], "output_ids": []
                }))
                .expect("host fixture"),
            ],
            ..Default::default()
        };
        let host = cfg.resolve_flow(&cfg.flows[1]).expect("resolve");
        let host3 = cfg.resolve_flow(&cfg.flows[2]).expect("resolve");
        fm.create_flow(host.clone()).await.expect("host");
        let runtime = fm.create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve")).await;
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                let runtime = runtime.expect("create_flow");
                let holders = |id: &str| fm.demuxers.get(id).map(|slot| slot.refcount.load(Ordering::Acquire));
                plays(&runtime, &["a"]).await;
                assert_eq!(holders("h"), Some(1), "the hosted primary's demuxer, held at the start");
                assert_eq!(holders("h2"), None, "a hosted input not running has none to hold");

                let on = |id: &str| assembly_of(id, &[pid_source(id, 256), pid_source(id, 257)]);
                runtime.replace_assembly(on("a"), None).await.expect("swap off the host");
                assert_eq!(holders("h"), None, "let go once no plan reads it");

                let mut out = runtime.broadcast_tx.subscribe();
                runtime.replace_assembly(on("h"), None).await.expect("swap onto the host");
                assert_eq!(holders("h"), Some(1), "held for the swap's plan");
                let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("a sender");
                let send = |pid: u16, stamp: u64, pcr: bool| {
                    let _ = sock.send_to(&es_packet(pid, stamp, pcr).payload, ("127.0.0.1", host_port));
                };
                let mut seen = Vec::new();
                for i in 0..50 {
                    let stamp = 900_000_000 + 3_600 * i;
                    send(256, stamp, true);
                    send(256, stamp, false);
                    send(257, stamp, false);
                    seen.extend(es_out(&mut out, &[512, 513], Duration::from_millis(100)).await);
                    if seen.iter().any(|s| s.0 == 513) {
                        break;
                    }
                }
                assert!(seen.iter().any(|s| s.0 == 512 && s.1.is_some()), "the host's PCR: {seen:?}");
                assert!(seen.iter().any(|s| s.0 == 513 && s.2.is_some()), "the host's ES: {seen:?}");
                // A swap that keeps reading it keeps the one it holds.
                runtime.replace_assembly(on("h"), None).await.expect("a no-op swap");
                assert_eq!(holders("h"), Some(1));

                // A swap onto an input no plan before read, whose flow is not
                // running, holds none, and takes its demuxer when that flow
                // starts it: its slots go on air with no other swap.
                runtime.replace_assembly(on("h3"), None).await.expect("swap onto h3");
                assert_eq!(holders("h"), None, "let go once no plan reads it");
                assert_eq!(holders("h3"), None, "h3's flow not running, none to hold");
                fm.create_flow(host3).await.expect("h3's flow starts");
                let mut out = runtime.broadcast_tx.subscribe();
                let mut stamp = 900_000_000;
                assert!(hosted_plays(&mut out, host_port + 2, 257, &mut stamp).await, "h3's ES");
                assert_eq!(holders("h3"), Some(1), "held once h3's flow started it");

                // An input swapped off is not taken when its flow starts it
                // again: here as its coming up would take it, which runs too.
                fm.destroy_flow("host").await.expect("the host stops");
                fm.create_flow(host).await.expect("the host starts again");
                runtime.take_foreign_demuxers(None).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert_eq!(holders("h"), None, "no plan reads it");
                assert_eq!(holders("h3"), Some(1));
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        let held = ["h", "h3"].iter().any(|id| fm.demuxers.contains_key(*id));
        let _ = fm.destroy_flow("host").await;
        let _ = fm.destroy_flow("host3").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
        assert!(!held, "the stop lets them go");
    }

    /// An assembled flow on an input-host flow's input, and the host: the
    /// assembled flow `f1` (own inputs a and b on `port`, the host's h on
    /// `host_port`), its plan `on_h(257)`, and the host flow.
    fn on_a_hosted_input(
        port: u16,
        host_port: u16,
    ) -> (crate::config::models::ResolvedFlow, crate::config::models::ResolvedFlow) {
        let udp = |id: &str, port: u16| {
            input(serde_json::json!({
                "id": id, "name": id, "active": id != "b", "type": "udp",
                "passthrough_clock": true, "bind_addr": format!("127.0.0.1:{port}")
            }))
        };
        let cfg = crate::config::models::AppConfig {
            inputs: vec![udp("a", port), udp("b", port + 1), udp("h", host_port)],
            flows: vec![
                serde_json::from_value(serde_json::json!({
                    "id": "f1", "name": "f1", "input_ids": ["a", "b"], "output_ids": [],
                    "assembly": on_h(257)
                }))
                .expect("flow fixture"),
                serde_json::from_value(serde_json::json!({
                    "id": "host", "name": "host", "input_ids": ["h"], "output_ids": []
                }))
                .expect("host fixture"),
            ],
            ..Default::default()
        };
        let assembled = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
        (assembled, cfg.resolve_flow(&cfg.flows[1]).expect("resolve"))
    }

    /// A plan on the host's input h: its PCR on PID 256, its second slot
    /// (out_pid 513) on PID `pid`.
    fn on_h(pid: u16) -> crate::config::models::FlowAssembly {
        assembly_of("h", &[pid_source("h", 256), pid_source("h", pid)])
    }

    /// Send the host's ES to `host_port` until a PES of PID `pid` goes out of
    /// `out` on 513; whether one did within about 1.5 s.
    async fn hosted_plays(
        out: &mut broadcast::Receiver<RtpPacket>,
        host_port: u16,
        pid: u16,
        stamp: &mut u64,
    ) -> bool {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("a sender");
        let mut seen = Vec::new();
        for _ in 0..30 {
            *stamp += 3_600;
            for (pid, pcr) in [(256, true), (256, false), (pid, false)] {
                let _ = sock.send_to(&es_packet(pid, *stamp, pcr).payload, ("127.0.0.1", host_port));
            }
            seen.extend(es_out(out, &[513], std::time::Duration::from_millis(50)).await);
            if seen.iter().any(|s| s.2.is_some()) {
                return true;
            }
        }
        false
    }

    /// The holders of input `id`'s demuxer, and whether it is live.
    fn demuxer_of(fm: &FlowManager, id: &str) -> Option<(usize, bool)> {
        fm.demuxers
            .get(id)
            .map(|slot| (slot.refcount.load(Ordering::Acquire), !slot.cancel.is_cancelled()))
    }

    /// Stop `f1`, then the host, whether `checks` passed or not, and say
    /// whether `f1`'s stop let go of the host's demuxer.
    async fn then_stop_both(fm: &Arc<FlowManager>, checks: tokio::task::JoinHandle<()>) {
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        let released = !fm.demuxers.contains_key("h");
        let _ = fm.destroy_flow("host").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
        assert!(released, "the stop lets it go");
    }

    /// An assembled flow started before the input-host flow whose input its
    /// plan reads — a host started later by `start_flow`, `create_flow` or
    /// `update_flow`, or enabled by a later whole-config push; up to 0.119.0
    /// also a boot, which started the flows in `config.json` order — takes
    /// the input's demuxer when the host starts, and its slots on the input
    /// go on air with no plan swap. Up to 0.119.0 they stayed dark until its
    /// next swap or its restart.
    #[tokio::test]
    async fn an_assembled_flow_started_before_its_host_plays_it_once_the_host_starts() {
        let fm = make_fm();
        let host_port = 42162;
        let (assembled, host) = on_a_hosted_input(42160, host_port);
        let runtime = fm.create_flow(assembled).await.expect("create_flow");
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                let mut out = runtime.broadcast_tx.subscribe();
                let mut stamp = 900_000_000;
                assert_eq!(demuxer_of(&fm, "h"), None, "no host, nothing to hold");
                assert!(!hosted_plays(&mut out, host_port, 257, &mut stamp).await, "nothing yet");

                fm.create_flow(host).await.expect("the host starts");
                assert!(hosted_plays(&mut out, host_port, 257, &mut stamp).await, "the host's ES");
                assert_eq!(demuxer_of(&fm, "h"), Some((1, true)), "held once");
            }
        });
        then_stop_both(&fm, checks).await;
    }

    /// An assembled flow started before its input-host flow is handed the
    /// host input's PSI catalogue when the host starts it, as a plan swap
    /// would hand it over: a source whose PMT names a PCR PID of its own
    /// goes out with its PCR on the program's PCR_PID (out_pid 512). Without
    /// it the assembler, its plan handed no catalogue for the input, took the
    /// PCR to be on the slot's own PID, which carries none, and the program
    /// went out with no PCR.
    #[tokio::test]
    async fn an_assembled_flow_started_before_its_host_reads_the_hosts_pmt() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_section, pmt_section};
        use std::time::Duration;
        let fm = make_fm();
        let host_port = 42166;
        let (assembled, host) = on_a_hosted_input(42164, host_port);
        let runtime = fm.create_flow(assembled).await.expect("create_flow");
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                let mut out = runtime.broadcast_tx.subscribe();
                fm.create_flow(host).await.expect("the host starts");
                let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("a sender");
                let pat = pat_section(&[(1, 0x1000)], 0);
                let pmt = pmt_section(1, 0, 0x1FE, &[], &[(0x1B, 256, &[]), (0x1B, 257, &[])]);
                let psi = packetize_sections(0, &[&pat], 0).into_iter().chain(packetize_sections(0x1000, &[&pmt], 0));
                let psi: Vec<u8> = psi.flatten().collect();
                let mut seen = Vec::new();
                for i in 0..100u64 {
                    let stamp = 900_000_000 + 3_600 * i;
                    let mut datagram = psi.clone();
                    for (pid, pcr) in [(0x1FE, true), (256, false), (257, false)] {
                        datagram.extend_from_slice(&es_packet(pid, stamp, pcr).payload);
                    }
                    let _ = sock.send_to(&datagram, ("127.0.0.1", host_port));
                    seen.extend(es_out(&mut out, &[512, 513], Duration::from_millis(40)).await);
                    if seen.iter().filter(|s| s.0 == 512 && s.1.is_some()).count() >= 5 {
                        break;
                    }
                }
                assert!(seen.iter().any(|s| s.0 == 513 && s.2.is_some()), "the host's ES: {seen:?}");
                let pcrs = seen.iter().filter(|s| s.0 == 512 && s.1.is_some()).count();
                assert!(pcrs >= 5, "the host's PCR on the PCR_PID: {seen:?}");
            }
        });
        then_stop_both(&fm, checks).await;
    }

    /// The demuxer an assembled flow holds for an input-host flow's input ends
    /// when the host restarts: its input's publisher is a new one. The
    /// assembled flow takes the input's demuxer again as the host starts it,
    /// and its slots come back with no plan swap; a swap that still reads the
    /// input then keeps the one it holds. Up to 0.118.0 the slots stayed dark
    /// until a swap off the input and back, or a restart; up to 0.119.0 until
    /// a swap still on it.
    #[tokio::test]
    async fn a_host_restart_brings_the_slots_on_its_input_back_with_no_swap() {
        let fm = make_fm();
        let host_port = 42152;
        let (assembled, host) = on_a_hosted_input(42150, host_port);
        fm.create_flow(host.clone()).await.expect("host");
        let runtime = fm.create_flow(assembled).await.expect("create_flow");
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                let mut out = runtime.broadcast_tx.subscribe();
                let mut stamp = 900_000_000;
                assert!(
                    hosted_plays(&mut out, host_port, 257, &mut stamp).await,
                    "the host's ES, through the demuxer held at the start"
                );

                fm.destroy_flow("host").await.expect("the host stops");
                fm.create_flow(host.clone()).await.expect("the host starts again");
                assert!(hosted_plays(&mut out, host_port, 257, &mut stamp).await, "the host's ES again");
                assert_eq!(demuxer_of(&fm, "h"), Some((1, true)), "held once");

                // And again: a second restart is no different from the first.
                fm.destroy_flow("host").await.expect("the host stops");
                fm.create_flow(host).await.expect("the host starts again");
                assert!(hosted_plays(&mut out, host_port, 257, &mut stamp).await, "and again");

                runtime.replace_assembly(on_h(258), None).await.expect("a swap still on the host");
                assert_eq!(demuxer_of(&fm, "h"), Some((1, true)), "the one it holds");
                assert!(hosted_plays(&mut out, host_port, 258, &mut stamp).await, "the swap's plan");
            }
        });
        then_stop_both(&fm, checks).await;
    }

    /// An input's coming up passes over the flow that started it: a hot add
    /// of an input the flow's plan already names records it among the flow's
    /// inputs only after it has started, so asked in between, the flow took
    /// it for another flow's and held its demuxer a second time. Here the
    /// input `h` is up as `f1`'s hot add has it then, not yet among `f1`'s.
    #[tokio::test]
    async fn an_input_coming_up_is_not_taken_by_its_own_flow_as_another_flows() {
        use std::time::Duration;
        let fm = make_fm();
        let (assembled, _) = on_a_hosted_input(42180, 42182);
        let runtime = fm.create_flow(assembled).await.expect("create_flow");
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                let (h, _) = broadcast::channel(16);
                fm.register_input_publisher("h", h);
                fm.input_publisher_started("h", "f1");
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(demuxer_of(&fm, "h"), None, "f1 takes none of its own input");
                // As it takes one of another flow's.
                fm.input_publisher_started("h", "host");
                for _ in 0..100 {
                    if demuxer_of(&fm, "h").is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(demuxer_of(&fm, "h"), Some((1, true)), "held for another flow's");
                drop(runtime);
            }
        });
        then_stop_both(&fm, checks).await;
    }

    /// An input of another flow that comes up while an assembled flow starts,
    /// after the start has held what was up and before the flow is among the
    /// running flows, which its coming up asks, is taken as the flow joins
    /// them. Here `f1` waits on the Essence slot of its own input `a` while
    /// the host starts `h`; `a`'s PMT then lets it finish starting.
    #[tokio::test]
    async fn an_input_coming_up_while_an_assembled_flow_starts_is_taken_once_it_runs() {
        use crate::engine::ts_test_fixtures::{packetize_sections, pat_section, pmt_section};
        use std::time::Duration;
        let fm = make_fm();
        let (port, host_port) = (42190, 42192);
        let udp = |id: &str, port: u16| {
            input(serde_json::json!({
                "id": id, "name": id, "active": true, "type": "udp",
                "passthrough_clock": true, "bind_addr": format!("127.0.0.1:{port}")
            }))
        };
        let cfg = crate::config::models::AppConfig {
            inputs: vec![udp("a", port), udp("h", host_port)],
            flows: vec![
                serde_json::from_value(serde_json::json!({
                    "id": "f1", "name": "f1", "input_ids": ["a"], "output_ids": [],
                    "assembly": {
                        "kind": "spts",
                        "pcr_source": { "input_id": "h", "pid": 256 },
                        "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                            { "source": pid_source("h", 256), "out_pid": 512, "stream_type": 27 },
                            { "source": pid_source("h", 257), "out_pid": 513, "stream_type": 27 },
                            { "source": { "type": "essence", "input_id": "a", "kind": "video" },
                              "out_pid": 514, "stream_type": 27 }
                        ]}]
                    }
                }))
                .expect("flow fixture"),
                serde_json::from_value(serde_json::json!({
                    "id": "host", "name": "host", "input_ids": ["h"], "output_ids": []
                }))
                .expect("host fixture"),
            ],
            ..Default::default()
        };
        let assembled = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
        let host = cfg.resolve_flow(&cfg.flows[1]).expect("resolve");
        let start = tokio::spawn({
            let fm = fm.clone();
            async move { fm.create_flow(assembled).await }
        });
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                // `a` up: the start has passed its hold of other flows' inputs,
                // which takes nothing of `h`, and waits on the Essence slot.
                for _ in 0..200 {
                    if fm.input_publishers.contains_key("a") {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(fm.input_publishers.contains_key("a"), "f1's inputs start");
                assert!(!start.is_finished(), "still resolving the Essence slot");
                fm.create_flow(host).await.expect("the host starts");
                // Its coming up has asked the running flows, f1 not among them.
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert!(!fm.flows.contains_key("f1"), "f1 still starting");
                assert_eq!(demuxer_of(&fm, "h"), None, "held by none yet");

                let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("a sender");
                let pat = pat_section(&[(1, 0x1000)], 0);
                let pmt = pmt_section(1, 0, 256, &[], &[(0x1B, 256, &[])]);
                let psi = packetize_sections(0, &[&pat], 0).into_iter().chain(packetize_sections(0x1000, &[&pmt], 0));
                let psi: Vec<u8> = psi.flatten().collect();
                for _ in 0..100 {
                    if start.is_finished() {
                        break;
                    }
                    let _ = sock.send_to(&psi, ("127.0.0.1", port));
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let runtime = start.await.expect("join").expect("f1 starts");
                assert_eq!(demuxer_of(&fm, "h"), Some((1, true)), "taken as f1 joins the running flows");
                let mut out = runtime.broadcast_tx.subscribe();
                let mut stamp = 900_000_000;
                assert!(hosted_plays(&mut out, host_port, 257, &mut stamp).await, "the host's ES");
            }
        });
        then_stop_both(&fm, checks).await;
    }

    /// What a Take put a program on it stays on when a swap moves the program
    /// in the plan, or drops one ahead of it, and so does a Hitless slot's
    /// merger on its backup.
    #[tokio::test]
    async fn a_plan_swap_leaves_a_program_it_moves() {
        use std::time::Duration;
        let fm = make_fm();
        let program = |number: u16, pcr: &str, sources: &[serde_json::Value]| {
            let streams: Vec<_> = sources
                .iter()
                .enumerate()
                .map(|(i, source)| {
                    serde_json::json!({
                        "source": source, "out_pid": 512 + 16 * number as usize + i, "stream_type": 27
                    })
                })
                .collect();
            serde_json::json!({
                "program_number": number, "pmt_pid": 4096 + number,
                "pcr_source": { "input_id": pcr, "pid": 256 }, "streams": streams
            })
        };
        let mpts = |programs: &[&serde_json::Value]| -> crate::config::models::FlowAssembly {
            serde_json::from_value(serde_json::json!({ "kind": "mpts", "programs": programs }))
                .expect("assembly fixture")
        };
        let first = program(1, "c", &[pid_source("c", 256)]);
        let switched = program(2, "a", &[switch_source(&["a", "b"], 256)]);
        let merged = program(3, "c", &[
            pid_source("c", 256),
            serde_json::json!({
                "type": "hitless", "stall_ms": 50,
                "primary": pid_source("x", 257), "backup": pid_source("y", 257)
            }),
        ]);
        let runtime = fm
            .create_flow(assembled_flow(42123, &["a", "b", "c"], "a", &mpts(&[&first, &switched, &merged])))
            .await
            .expect("create_flow");
        let checks = {
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                let bus = fm.node_es_bus();
                plays(&runtime, &["a", "c"]).await;
                fm.switch_active_input("f1", "b", None).await.expect("a Take");
                plays(&runtime, &["b", "c"]).await;
                let backup = || runtime.stats.on_air.contains("y") && !runtime.stats.on_air.contains("x");
                bus.sender_for("x", 257, 27).send(es_packet(257, 9_000, false)).expect("read");
                tokio::time::sleep(Duration::from_millis(120)).await;
                bus.sender_for("y", 257, 27).send(es_packet(257, 9_000, false)).expect("read");
                let mut waited = 0;
                while !backup() {
                    waited += 1;
                    assert!(waited < 100, "the merger is on its backup");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                for programs in [
                    &[&merged, &switched, &first][..],
                    &[&switched, &merged],
                    &[&merged, &switched],
                ] {
                    runtime.replace_assembly(mpts(programs), None).await.expect("swap");
                    plays(&runtime, &["b", "c"]).await;
                    assert!(backup(), "the merger is the one it was");
                }
                // Renumbered too.
                let mut seventh = switched.clone();
                seventh["program_number"] = 7.into();
                runtime.replace_assembly(mpts(&[&seventh, &merged]), None).await.expect("swap");
                plays(&runtime, &["b", "c"]).await;
            }
        };
        then_stop(&fm, checks).await;
    }

    /// The assembler is told the flow's clocks, at start and on a swap: a
    /// PES-aligned Take between two WebRTC inputs, on the host's one clock,
    /// is spliced (degraded here for want of a PES to align to), and between
    /// two UDP inputs it is a cut.
    #[tokio::test]
    async fn an_assembler_is_told_the_flows_clocks() {
        let legs = ["a", "b"];
        let aligned = |pid: u16| {
            let mut source = switch_source(&legs, pid);
            source["splice_mode"] = "pes_aligned".into();
            source
        };
        let assembly = assembly_of("a", &[aligned(256), aligned(257)]);
        for (webrtc, reason) in [(true, "no_aligned_pes_reference"), (false, "independent_clocks")] {
            let (fm, mut events) = make_fm_with_events();
            let mut resolved = assembled_flow(42110, &legs, "a", &assembly);
            for def in resolved.inputs.iter_mut().filter(|_| webrtc) {
                *def = input(serde_json::json!({
                    "id": def.id, "name": def.id, "active": def.active, "type": "webrtc"
                }));
            }
            let runtime = fm.create_flow(resolved).await.expect("create_flow");
            let checks = {
                let (fm, runtime, assembly) = (fm.clone(), runtime.clone(), assembly.clone());
                async move {
                    for swapped in [false, true] {
                        if swapped {
                            runtime.replace_assembly(assembly.clone(), None).await.expect("swap");
                        }
                        for take in ["b", "a"] {
                            fm.switch_active_input("f1", take, None).await.expect("a Take");
                            plays(&runtime, &[take]).await;
                        }
                        let reasons: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                            .filter_map(|e| e.details)
                            .filter(|d| d["error_code"] == "pes_splice_degraded")
                            .map(|d| d["reason"].clone())
                            .collect();
                        assert_eq!(reasons, vec![reason; 4], "swapped: {swapped}");
                    }
                }
            };
            then_stop(&fm, checks).await;
        }
    }

    /// An input the assembly has a Switch leg on before its flow has the
    /// input: no Take could reach it, and its clock was not judged. Joining,
    /// it is, and one whose Take would split the program does not join.
    #[tokio::test]
    async fn an_input_whose_take_would_split_a_program_does_not_join() {
        let c = |port: u16| {
            input(serde_json::json!({
                "id": "c", "name": "c", "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
            }))
        };
        let beside = assembly_of("a", &[switch_source(&["a", "c"], 256), pid_source("a", 257)]);
        let as_one = assembly_of("a", &[switch_source(&["a", "c"], 256), switch_source(&["a", "c"], 257)]);
        let fixed = assembly_of("a", &[pid_source("a", 256), pid_source("c", 257)]);
        for (assembly, joins) in [(beside, false), (as_one, true), (fixed, true)] {
            let (fm, mut events) = make_fm_with_events();
            fm.create_flow(assembled_flow(42113, &["a"], "a", &assembly))
                .await
                .expect("another flow's input is not judged");
            let checks = {
                let fm = fm.clone();
                async move {
                    let added = fm.add_input("f1", c(42116)).await;
                    let mut members = fm.running_input_ids("f1").await.expect("running");
                    members.sort();
                    let raised = mismatches(&mut events);
                    if joins {
                        added.expect("joins");
                        assert_eq!(members, ["a", "c"]);
                        assert!(raised.is_empty());
                        return;
                    }
                    let err = added.err().expect("does not join");
                    let refusal = err
                        .downcast_ref::<crate::engine::flow::InputMembershipError>()
                        .expect("a membership refusal");
                    assert_eq!(refusal.code, "pid_bus_master_clock_mismatch");
                    let [(details, message)] = raised.as_slice() else { panic!("{raised:?}") };
                    assert_eq!(refusal.message, *message);
                    assert!(message.starts_with("flow 'f1': input 'c' cannot join it — program 1"));
                    assert_eq!(details["take_input_id"], "c");
                    assert_eq!(members, ["a"]);
                }
            };
            then_stop(&fm, checks).await;
        }
    }

    /// An input that joins a flow whose assembly has a Switch leg on it is on
    /// the clocks the assembler was told at the start: a PES-aligned Take
    /// between two WebRTC inputs, on the host's one clock, stays a splice
    /// (degraded here for want of a PES to align to).
    #[tokio::test]
    async fn an_input_that_joins_brings_its_clock() {
        let legs = ["a", "c"];
        let aligned = |pid: u16| {
            let mut source = switch_source(&legs, pid);
            source["splice_mode"] = "pes_aligned".into();
            source
        };
        let webrtc = |id: &str| {
            input(serde_json::json!({ "id": id, "name": id, "active": id == "a", "type": "webrtc" }))
        };
        let (fm, mut events) = make_fm_with_events();
        let mut resolved =
            assembled_flow(42117, &["a"], "a", &assembly_of("a", &[aligned(256), aligned(257)]));
        resolved.inputs = vec![webrtc("a")];
        let runtime = fm.create_flow(resolved).await.expect("create_flow");
        let checks = {
            let fm = fm.clone();
            async move {
                fm.add_input("f1", webrtc("c")).await.expect("joins");
                for take in ["c", "a"] {
                    fm.switch_active_input("f1", take, None).await.expect("a Take");
                    plays(&runtime, &[take]).await;
                }
                let reasons: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                    .filter_map(|e| e.details)
                    .filter(|d| d["error_code"] == "pes_splice_degraded")
                    .map(|d| d["reason"].clone())
                    .collect();
                assert_eq!(reasons, ["no_aligned_pes_reference"; 4]);
            }
        };
        then_stop(&fm, checks).await;
    }

    /// A plan swap its flow's assembler does not confirm still stands: the
    /// mergers run the new plan and the stalled assembler holds it, to put on
    /// air when it resumes, so it is the flow's plan and saved as such. Left
    /// on the old plan, a re-send of the old plan — what an operator told the
    /// swap failed sends — was answered as a no-op, and the new plan went on
    /// air while `config.json` and `GetConfig` named the old.
    #[tokio::test]
    async fn a_plan_swap_its_assembler_has_not_confirmed_stands() {
        use crate::engine::flow::SwapOutcome;
        use crate::engine::ts_assembler::PlanCommand;
        use std::time::Duration;
        let fm = make_fm();
        let assembly = |marker: bool| -> crate::config::models::FlowAssembly {
            let mut streams = vec![serde_json::json!({
                "source": { "type": "pid", "input_id": "in-c", "source_pid": 256 },
                "out_pid": 256, "stream_type": 27
            })];
            if marker {
                streams.push(serde_json::json!({
                    "source": { "type": "pid", "input_id": "in-c", "source_pid": 258 },
                    "out_pid": 258, "stream_type": 15
                }));
            }
            serde_json::from_value(serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": "in-c", "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": streams }]
            }))
            .expect("assembly fixture")
        };
        let flow = serde_json::json!({
            "id": "f1", "name": "f1", "input_ids": ["in-c"], "output_ids": [],
            "assembly": assembly(false)
        });
        let cfg = crate::config::models::AppConfig {
            inputs: vec![input(serde_json::json!({
                "id": "in-c", "name": "in-c", "type": "udp", "bind_addr": "127.0.0.1:41938"
            }))],
            flows: vec![serde_json::from_value(flow).expect("flow fixture")],
            ..Default::default()
        };
        let runtime = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        // A failed assertion must not leave the flow running: its input
        // thread would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let runtime = runtime.clone();
            async move {
                let slots_on_air = |n: u32| {
                    let health = runtime.stats.assembly_health.read().unwrap();
                    health.as_ref().is_some_and(|h| h.total_slots == n)
                };
                async fn wait_until(what: &str, ok: impl Fn() -> bool) {
                    for _ in 0..300 {
                        if ok() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    panic!("timed out waiting until {what}");
                }
                wait_until("the plan is on air", || slots_on_air(1)).await;

                // The assembler stalls, and a swap to the marker plan goes
                // through unconfirmed: it is recorded, and saved.
                let (release, stalled) = tokio::sync::oneshot::channel();
                let assembler = runtime.pid_bus_assembler_handle.as_ref().expect("an assembler");
                assembler
                    .plan_tx
                    .send(PlanCommand::Stall { release: stalled })
                    .await
                    .expect("the assembler runs");
                let mut swap = runtime.begin_assembly_swap().await;
                let outcome = swap
                    .replace(assembly(true), Default::default(), None)
                    .await
                    .expect("the swap goes through");
                let SwapOutcome::Unconfirmed(err) = outcome else {
                    panic!("a stalled assembler confirms nothing");
                };
                let code = err.downcast_ref::<crate::engine::flow::AssemblySwapError>().map(|e| e.code);
                assert_eq!(code, Some("pid_bus_assembly_unconfirmed"));
                let mut config = cfg.clone();
                swap.record(&mut config, assembly(true)).expect("the run swapped runs");
                assert_eq!(config.flows[0].assembly, Some(assembly(true)), "the plan is saved");
                drop(swap);
                let swap = runtime.begin_assembly_swap().await;
                assert!(swap.runs(&assembly(true)).await, "the flow's plan is the swapped one");
                assert!(!swap.runs(&assembly(false)).await, "so the old one is a swap, not a no-op");
                drop(swap);

                // Resumed, the assembler puts the swapped plan on air, and a
                // swap back puts the old one on again.
                drop(release);
                wait_until("the swapped plan is on air", || slots_on_air(2)).await;
                runtime.replace_assembly(assembly(false), None).await.expect("a swap back");
                wait_until("the old plan is back on air", || slots_on_air(1)).await;
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// A plan swap's seq-aware Hitless merger is told how far its legs lag
    /// from the holds the swap's caller read in the node config, which holds
    /// an input-host flow's inputs too: two RTP legs de-jittered 100 ms and
    /// 2 s, owned by host flows, lag 1.9 s. Read from the slot's flow, which
    /// holds only its own inputs, they held nothing, and the merger kept the
    /// 1 s stale time a 1.9 s lag steps back past.
    #[tokio::test]
    async fn a_plan_swaps_merger_is_told_how_far_its_hosted_legs_lag() {
        use std::time::Duration;
        let fm = make_fm();
        let assembly = |hitless: bool| -> crate::config::models::FlowAssembly {
            let pid = |input_id: &str, pid: u16| {
                serde_json::json!({ "type": "pid", "input_id": input_id, "source_pid": pid })
            };
            let mut streams = vec![serde_json::json!({
                "source": pid("in-c", 256), "out_pid": 256, "stream_type": 27
            })];
            if hitless {
                streams.push(serde_json::json!({
                    "source": {
                        "type": "hitless", "mode": "seq_aware",
                        "primary": pid("rtp-100", 257), "backup": pid("rtp-2000", 257)
                    },
                    "out_pid": 257, "stream_type": 15
                }));
            }
            serde_json::from_value(serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": "in-c", "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": streams }]
            }))
            .expect("assembly fixture")
        };
        let flow = |id: &str, input_id: &str, assembly: Option<_>| {
            serde_json::from_value::<crate::config::models::FlowConfig>(serde_json::json!({
                "id": id, "name": id, "input_ids": [input_id], "output_ids": [],
                "assembly": assembly
            }))
            .expect("flow fixture")
        };
        let rtp = |id: &str, port: u16, dejitter_ms: u32| {
            input(serde_json::json!({
                "id": id, "name": id, "type": "rtp", "passthrough_clock": true,
                "bind_addr": format!("127.0.0.1:{port}"), "ingress_dejitter_ms": dejitter_ms
            }))
        };
        let cfg = crate::config::models::AppConfig {
            inputs: vec![
                input(serde_json::json!({
                    "id": "in-c", "name": "in-c", "type": "udp", "bind_addr": "127.0.0.1:41939"
                })),
                rtp("rtp-100", 41940, 100),
                rtp("rtp-2000", 41941, 2000),
            ],
            flows: vec![
                flow("f1", "in-c", Some(assembly(false))),
                flow("host-p", "rtp-100", None),
                flow("host-b", "rtp-2000", None),
            ],
            ..Default::default()
        };
        let runtime = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        // A failed assertion must not leave the flow running: its input
        // thread would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let runtime = runtime.clone();
            async move {
                let wanted = assembly(true);
                let leg_holds = crate::engine::ts_es_hitless::LegHolds::of(&wanted, &cfg);
                let mut swap = runtime.begin_assembly_swap().await;
                let on_air = swap.replace(wanted, leg_holds, None).await.expect("swap");
                assert!(matches!(on_air, crate::engine::flow::SwapOutcome::OnAir));
                assert_eq!(swap.leg_lag(257), Some(Duration::from_millis(1_900)));
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// A seq-aware merger's legs lag by the holds their inputs run with. A
    /// plan swap that leaves the slot alone keeps its merger on those, whatever
    /// the config now says the inputs would hold: here the config was edited
    /// under a running host input, as a node de-jitter default pushed since
    /// it started is, and the swap used to read 300 ms for that leg, call the
    /// slot changed and restart its merger on air with a 1.7 s lag. And a
    /// host flow started again on an edit re-sizes the slot's running merger
    /// with no swap at all, where it used to wait for the slot's flow's next
    /// start or swap.
    #[tokio::test]
    async fn a_seq_aware_merger_follows_the_holds_its_legs_run_with() {
        use std::time::Duration;
        let fm = make_fm();
        let assembly = |marker: bool| -> crate::config::models::FlowAssembly {
            let pid = |input_id: &str, pid: u16| {
                serde_json::json!({ "type": "pid", "input_id": input_id, "source_pid": pid })
            };
            let mut streams = vec![
                serde_json::json!({ "source": pid("in-c", 256), "out_pid": 256, "stream_type": 27 }),
                serde_json::json!({
                    "source": {
                        "type": "hitless", "mode": "seq_aware",
                        "primary": pid("rtp-p", 257), "backup": pid("rtp-b", 257)
                    },
                    "out_pid": 257, "stream_type": 15
                }),
            ];
            if marker {
                streams.push(
                    serde_json::json!({ "source": pid("in-c", 258), "out_pid": 258, "stream_type": 15 }),
                );
            }
            serde_json::from_value(serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": "in-c", "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": streams }]
            }))
            .expect("assembly fixture")
        };
        let flow = |id: &str, input_id: &str, assembly: Option<_>| {
            serde_json::from_value::<crate::config::models::FlowConfig>(serde_json::json!({
                "id": id, "name": id, "input_ids": [input_id], "output_ids": [],
                "assembly": assembly
            }))
            .expect("flow fixture")
        };
        let rtp = |id: &str, port: u16, dejitter_ms: u32| {
            input(serde_json::json!({
                "id": id, "name": id, "type": "rtp", "passthrough_clock": true,
                "bind_addr": format!("127.0.0.1:{port}"), "ingress_dejitter_ms": dejitter_ms
            }))
        };
        let mut cfg = crate::config::models::AppConfig {
            inputs: vec![
                input(serde_json::json!({
                    "id": "in-c", "name": "in-c", "type": "udp", "bind_addr": "127.0.0.1:41942"
                })),
                rtp("rtp-p", 41943, 100),
                rtp("rtp-b", 41944, 2000),
            ],
            flows: vec![
                flow("f1", "in-c", Some(assembly(false))),
                flow("host-p", "rtp-p", None),
                flow("host-b", "rtp-b", None),
            ],
            ..Default::default()
        };
        for host in [1, 2] {
            fm.create_flow(cfg.resolve_flow(&cfg.flows[host]).expect("resolve"))
                .await
                .expect("host flow");
        }
        let runtime = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        // A failed assertion must not leave the flows running: their input
        // threads would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let (fm, runtime) = (fm.clone(), runtime.clone());
            async move {
                let lag = || async {
                    runtime.begin_assembly_swap().await.leg_lag(257).expect("the slot")
                };
                assert_eq!(lag().await, Duration::from_millis(1_900), "as the hosts run");

                // The config now says rtp-p would hold 300 ms; it runs on 100.
                cfg.inputs[1] = rtp("rtp-p", 41943, 300);
                let wanted = assembly(true);
                let leg_holds = crate::engine::ts_es_hitless::LegHolds::of(&wanted, &cfg);
                let mut swap = runtime.begin_assembly_swap().await;
                let on_air = swap.replace(wanted, leg_holds, None).await.expect("swap");
                assert!(matches!(on_air, crate::engine::flow::SwapOutcome::OnAir));
                assert_eq!(
                    swap.leg_lag(257),
                    Some(Duration::from_millis(1_900)),
                    "the kept merger, on what runs"
                );
                drop(swap);

                // host-p is started again on its edit, now 600 ms.
                fm.destroy_flow("host-p").await.expect("stop host-p");
                cfg.inputs[1] = rtp("rtp-p", 41943, 600);
                fm.create_flow(cfg.resolve_flow(&cfg.flows[1]).expect("resolve"))
                    .await
                    .expect("host-p again");
                assert_eq!(lag().await, Duration::from_millis(1_400), "no swap needed");
            }
        });
        let outcome = checks.await;
        for flow in ["f1", "host-p", "host-b"] {
            let _ = fm.destroy_flow(flow).await;
        }
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// The ES bus is node-wide, so a Hitless slot's bus key names its flow:
    /// two assembled flows with a Hitless slot at the same position (program
    /// 0, slot 0) each play only their own merger's packets. Keyed on the
    /// slot alone, both mergers published onto one key and both assemblers
    /// played both flows' packets.
    #[tokio::test]
    async fn two_flows_hitless_slots_at_one_position_do_not_cross_feed() {
        use crate::engine::ts_es_bus::EsPacket;
        use std::time::Duration;
        let fm = make_fm();
        let udp = |id: &str, port: u16| {
            input(serde_json::json!({
                "id": id, "name": id, "type": "udp",
                "bind_addr": format!("127.0.0.1:{port}")
            }))
        };
        // Slot 0 is the Hitless slot over `{flow}-a` / `{flow}-b`; slot 1
        // carries PCR from `{flow}-c`.
        let flow = |id: &str| {
            let pid = |input: &str, pid: u16| {
                serde_json::json!({
                    "type": "pid", "input_id": format!("{id}-{input}"), "source_pid": pid
                })
            };
            serde_json::from_value::<crate::config::models::FlowConfig>(serde_json::json!({
                "id": id, "name": id,
                "input_ids": [format!("{id}-a"), format!("{id}-b"), format!("{id}-c")],
                "output_ids": [],
                "assembly": {
                    "kind": "spts",
                    "pcr_source": { "input_id": format!("{id}-c"), "pid": 256 },
                    "programs": [{
                        "program_number": 1,
                        "pmt_pid": 4096,
                        "streams": [
                            {
                                "source": {
                                    "type": "hitless",
                                    "primary": pid("a", 257), "backup": pid("b", 257)
                                },
                                "out_pid": 257, "stream_type": 15
                            },
                            { "source": pid("c", 256), "out_pid": 256, "stream_type": 27 }
                        ]
                    }]
                }
            }))
            .expect("flow fixture")
        };
        let cfg = crate::config::models::AppConfig {
            inputs: vec![
                udp("f1-a", 41971),
                udp("f1-b", 41972),
                udp("f1-c", 41973),
                udp("f2-a", 41974),
                udp("f2-b", 41975),
                udp("f2-c", 41976),
            ],
            flows: vec![flow("f1"), flow("f2")],
            ..Default::default()
        };
        let mut runtimes = Vec::new();
        for flow in &cfg.flows {
            match fm.create_flow(cfg.resolve_flow(flow).expect("resolve")).await {
                Ok(runtime) => runtimes.push(runtime),
                Err(e) => {
                    let _ = fm.destroy_flow("f1").await;
                    panic!("create_flow: {e}");
                }
            }
        }

        // A failed assertion must not leave the flows running: their input
        // threads would hold the test runtime's shutdown forever.
        let checks = tokio::spawn({
            let bus = fm.node_es_bus();
            let outputs: Vec<_> = runtimes.iter().map(|r| r.broadcast_tx.subscribe()).collect();
            async move {
                let packet = |marker: u8| {
                    let mut payload = vec![marker; 188];
                    payload[..4].copy_from_slice(&[0x47, 0x01, 0x01, 0x10]);
                    EsPacket {
                        source_pid: 257,
                        stream_type: 0x0F,
                        payload: bytes::Bytes::from(payload),
                        is_pusi: false,
                        has_pcr: false,
                        pcr: None,
                        recv_time_us: 0,
                        upstream_seq: None,
                    }
                };
                let primaries = [
                    (bus.sender_for("f1-a", 257, 0x0F), 0xA1u8),
                    (bus.sender_for("f2-a", 257, 0x0F), 0xA2u8),
                ];
                // Until both mergers subscribe, a send finds no receiver.
                for _ in 0..300 {
                    if primaries.iter().all(|(tx, _)| tx.receiver_count() > 0) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                for _ in 0..20 {
                    for (tx, marker) in &primaries {
                        tx.send(packet(*marker)).expect("the merger subscribes");
                    }
                }
                // The assembler goes on emitting PSI, so each output is read
                // for a while rather than until it falls quiet.
                let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
                for (mut rx, own) in outputs.into_iter().zip([0xA1u8, 0xA2]) {
                    let mut markers = std::collections::BTreeMap::<u8, usize>::new();
                    loop {
                        match tokio::time::timeout_at(deadline, rx.recv()).await {
                            Ok(Ok(bundle)) => {
                                for ts in bundle.data.chunks_exact(188) {
                                    let pid = (u16::from(ts[1] & 0x1F) << 8) | u16::from(ts[2]);
                                    // Payload packets only: the assembler's
                                    // rewriter marks its first packet on a PID
                                    // with a DI, on an adaptation-field-only
                                    // packet ahead of one that has no room.
                                    if pid == 257 && ts[3] & 0x10 != 0 {
                                        *markers.entry(ts[187]).or_default() += 1;
                                    }
                                }
                            }
                            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                                panic!("output {own:#04X} lagged by {n} bundles")
                            }
                            Ok(Err(_)) | Err(_) => break,
                        }
                    }
                    assert_eq!(
                        markers,
                        std::collections::BTreeMap::from([(own, 20)]),
                        "flow {own:#04X}'s Hitless slot plays its own packets, once each"
                    );
                }
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        let _ = fm.destroy_flow("f2").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// The assembler publishes what an assembled flow plays from only once
    /// it starts, after the Essence slots resolve, while the inputs are
    /// already up and polled. In that window the slot's source is on air
    /// and the flow's active input, which no slot plays, is not.
    #[tokio::test]
    async fn an_assembled_flow_is_on_air_from_its_plan_before_the_assembler_starts() {
        let fm = make_fm();
        let srt = |id: &str, port: u16, active: bool| {
            input(serde_json::json!({
                "id": id, "name": id, "type": "srt", "active": active,
                "mode": "listener", "local_addr": format!("127.0.0.1:{port}")
            }))
        };
        let cfg = crate::config::models::AppConfig {
            inputs: vec![srt("spare", 41961, true), srt("cam", 41962, false)],
            flows: vec![serde_json::from_value(serde_json::json!({
                "id": "f1", "name": "f1", "input_ids": ["spare", "cam"], "output_ids": [],
                "assembly": {
                    "kind": "spts",
                    "pcr_source": { "input_id": "cam", "pid": 256 },
                    "programs": [{
                        "program_number": 1,
                        "pmt_pid": 4096,
                        "streams": [{
                            "source": { "type": "essence", "input_id": "cam", "kind": "video" },
                            "out_pid": 257,
                            "stream_type": 27
                        }]
                    }]
                }
            }))
            .expect("flow fixture")],
            ..Default::default()
        };
        let resolved = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
        let start = tokio::spawn({
            let fm = fm.clone();
            async move { fm.create_flow(resolved).await.map(|_| ()) }
        });
        let mut handles = None;
        for _ in 0..200 {
            handles = fm.stats().flow_stats.get("f1").and_then(|flow| {
                let srt = |id: &str| flow.srt_input_stats.get(id).map(|e| e.value().clone());
                Some((flow.value().clone(), srt("spare")?, srt("cam")?))
            });
            if handles.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (flow, spare, cam) = handles.expect("both SRT inputs register their telemetry");
        cam.count_recv_drops(40);
        spare.count_recv_drops(9);
        assert!(!start.is_finished(), "still resolving the Essence slot");
        assert_eq!(flow.snapshot().input.packets_lost, 40);
        // `cam` never sends a catalogue, so the start gives up.
        assert!(start.await.expect("join").is_err());
    }

    /// A flow on its own UDP input that takes its full 1 s allowance to stop:
    /// it holds a task, as a cross-flow demuxer shim does, that does not end
    /// when the flow is cancelled — standing in for a recorder whose closes
    /// outlast its allowance on a stalled disk.
    async fn start_a_flow_slow_to_stop(fm: &Arc<FlowManager>, id: &str, port: u16) {
        let cfg = crate::config::models::AppConfig {
            inputs: vec![input(serde_json::json!({
                "id": format!("{id}-in"), "name": id, "active": true,
                "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
            }))],
            flows: vec![serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "input_ids": [format!("{id}-in")], "output_ids": []
            }))
            .expect("flow fixture")],
            ..Default::default()
        };
        let runtime = fm
            .create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        runtime.foreign_demuxers.lock().await.held.insert(
            "slow".to_string(),
            crate::engine::flow::ForeignDemuxer {
                release: CancellationToken::new(),
                shim: tokio::spawn(tokio::time::sleep(std::time::Duration::from_secs(60))),
                stopped: CancellationToken::new(),
            },
        );
    }

    /// Every flow is stopped at once: a node whose flows each wait on the way
    /// out waits as long as the slowest, not the sum — which, at 10 s for each
    /// recorder on a stalled disk, ran past systemd's stop timeout.
    #[tokio::test]
    async fn every_flow_stops_at_once() {
        let fm = make_fm();
        for (i, port) in [42371u16, 42372, 42373].into_iter().enumerate() {
            start_a_flow_slow_to_stop(&fm, &format!("slow-{i}"), port).await;
        }
        let started = std::time::Instant::now();
        fm.stop_all().await;
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_millis(2_500),
            "three flows each 1 s from stopping took {took:?}"
        );
        assert!(fm.flows.is_empty());
    }

    /// A process shutdown gives its flows no longer than its budget, so what
    /// follows them still runs before the service manager's kill.
    #[tokio::test]
    async fn a_shutdown_waits_on_its_flows_no_longer_than_its_budget() {
        let fm = make_fm();
        start_a_flow_slow_to_stop(&fm, "slow", 42374).await;
        let started = std::time::Instant::now();
        assert!(!fm.stop_all_within(std::time::Duration::from_millis(200)).await);
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_millis(900), "the 200 ms budget took {took:?}");
    }
}
