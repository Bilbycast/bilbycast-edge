# Events and Alarms

bilbycast-edge generates operational events and forwards them to bilbycast-manager via WebSocket. Events provide real-time visibility into connection state changes, failures, and significant operational conditions that go beyond periodic stats and health messages.

## Event Protocol

Events are sent as WebSocket messages with type `"event"`:

```json
{
  "type": "event",
  "timestamp": "2026-04-02T12:00:00Z",
  "payload": {
    "severity": "warning",
    "category": "srt",
    "message": "SRT input disconnected, reconnecting",
    "flow_id": "flow-1",
    "details": { ... }
  }
}
```

### Severity Levels

| Severity | Meaning | Action |
|----------|---------|--------|
| `critical` | Service-impacting failure | Operator should investigate immediately |
| `warning` | Degradation or potential issue | Operator should investigate when possible |
| `info` | Notable state change | No action required, operational awareness |

### Event Fields

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `severity` | string | yes | `"info"`, `"warning"`, or `"critical"` |
| `category` | string | yes | Event category (see tables below) |
| `message` | string | yes | Human-readable description |
| `flow_id` | string | no | Associated flow or tunnel ID |
| `input_id` | string | no | Associated input ID |
| `output_id` | string | no | Associated output ID |
| `details` | object | no | Structured context (error codes, peer addresses, etc.) |

Input- and output-scoped events (`emit_input` / `emit_output` /
`emit_input_with_details` / `emit_output_with_details`, and bind failures
raised with `BindScope::input`) set only `input_id` or `output_id` and leave
`flow_id` **unset**, so an alarm rule keyed solely on `flow_id` will not
attribute them.

### Deduplication

Events are emitted on state transitions, not periodically. For example, an SRT disconnect event fires once when the connection drops, not repeatedly while disconnected. The corresponding reconnection event fires when the connection is restored.

For protocols with automatic reconnection loops (RTSP, SRT caller), disconnect events fire **once per connection cycle** — if the remote is unreachable and retries continue, subsequent retry failures are silent until a connection succeeds and then drops again.

An RTSP input whose sessions play but deliver no media — ended each time by its receive watchdog — raises one Warning `rtsp_no_media` for the whole episode and one Info `rtsp_media_restored` when a session delivers a frame again, rather than a connected / disconnected pair per attempt (see RTSP below).

SRT caller-mode inputs additionally latch a Critical `SRT input connection failed` after **5 consecutive failed connect attempts** (`CONNECT_FAILED_THRESHOLD`) — including on the very first connect cycle, so a peer that has *never* connected is no longer event-silent. The event fires once per connect cycle and re-arms on a successful connect (which also emits the usual Info `SRT input connected`). While the threshold is exceeded, the input's stats state reports `connect_failed` instead of `waiting`.

On a SMPTE 2022-7 input each caller leg latches its own event, once per acquisition of that leg (leg 2's caller attempts were silent until edge#182). It is a **Warning** while the other leg is connected, since the input is then on air, and a Critical otherwise, with `leg` and `other_leg` (`connected` / `down`) in its details. Only leg 1's attempts drive the `connect_failed` state, as before.

SRT caller-mode outputs raise `srt_output_peer_unreachable` (under SRT Output below) at the 5th consecutive failed attempt and every 20th after it, and read `connect_failed` past the threshold while they send nothing. On a SMPTE 2022-7 output each caller leg raises its own, naming the leg, counting from 1 again on every acquisition of that leg: a **Warning** while the other leg is attached, a Critical otherwise. Only leg 1's attempts drive the output's `connect_failed` state, and only while leg 2 is not attached: an output leg 2 carries is in service, and reads `idle` rather than `connect_failed` when its flow has nothing to send. Until 2026-10 a 2022-7 output's legs reported no failed attempt: a caller leg said only, once, that its first acquisition had not connected within 15 s, and nothing at all after a loss however long its peer stayed away.

A bonded caller output (an SRT output with a `bonding` block) counts its failed group connects the same way and reads `connect_failed` past the threshold, but raises `srt_bond_connect_failed` (under SRT Output below) instead: at the 5th consecutive failed attempt, then at most once every 10 minutes while the failures last, by time rather than by attempt count since its retries back off only to 5 s. A group connect fails only when no member can be opened, so this is a local fault, not an unreachable peer. Up to v0.118.0 such an output raised nothing and read `waiting` (edge#215).

### Buffering

Events are queued in a **bounded** in-memory channel — 4096 entries
(`EVENT_CHANNEL_CAPACITY` in [`src/manager/events.rs`](../src/manager/events.rs)).
The receiver is drained only while the manager WebSocket session is up, so
while the edge is disconnected (e.g., during reconnection) events accumulate
and the first 4096 of them flush on the next successful auth. Past that the
queue is full and `EventSender::send` tail-drops: the **newest** event is
discarded and the queued backlog is kept, so a long outage or an error storm
loses the *end* of the record, not the beginning. No manager-visible event is
raised about the loss — the only trace is a node-local `tracing::warn!`
sampled to at most once per second, carrying the interval and cumulative drop
counts. The structured-JSON log shipper is fanned out to **before** the
`try_send`, so a SIEM/NMS pickup still captures events the manager channel
drops.

---

## Event Reference

### Configuration (`config`)

| Severity | Message | Trigger |
|----------|---------|---------|
| Warning | `<VAR> is deprecated and will be removed…` | Raised once at startup, per variable, when the host's environment still sets a variable that has moved into `config.json`. The variable is **still honoured** this release (it sits below the config field), so nothing about the node's behaviour changes — this is telling the operator where the knob now lives. |
| Warning | `<VAR> has been removed and does nothing…` | Raised once at startup, per variable, when the host still sets a variable that is read by nothing. Its intent is **not** being applied. Silence here would be worse than the warning: the unit file states one thing and the node does another, and nobody finds out until a stream misbehaves. |
| Warning | `<VAR> is set to …, which could not be read as a value for it…` | Raised once at startup when a still-honoured variable holds a value that will not parse. The value is **discarded**, not honoured, and the layer below answers. Distinct from the plain deprecation on purpose — telling an operator their variable "is still honoured" while dropping the value it carries is the same lie as a unit file nothing applies. |
| Warning | `tuning.probe_session_limits / tuning.probe_4k changed…` | Raised on an `update_config` that changes either probe switch. Carries `error_code: "tuning_requires_restart"` and `details.fields`. The hardware session-capacity probe runs once at node start, so the push is persisted and echoed but takes effect at the next restart; the two **ingress** knobs in the same block are re-installed immediately and need no restart. |
| Warning | `<input\|output> '<id>': <field> <n> has no <codec> encoder mode, so its audio was dropped; set to <m>…` | Raised by every route that takes a whole config — the load, `POST /api/v1/config/reload`, `PUT /api/v1/config` and the WS `update_config` — for each AAC channel count the AAC encoder has no mode for and an earlier release accepted: `audio_encode.channels: 7` with `aac_lc`, or a `transcode` block's `channels` beside an AAC `audio_encode` of 7 or 9-16 (`aac_lc` / `he_aac_v1`) or other than 2 (`he_aac_v2`). Input- or output-scoped. The count is **repaired** — 7 to 6, 9-16 to 8, HE-AAC v2 to 2 — rather than the config refused (at load that was a node that would not start), and the load and the reload write the repair back to `config.json`. Such an entity carried no audio before; it does now. An edit naming the input or output is still refused. Carries `error_code: "aac_channels_repaired"` and `details.field` / `.codec` / `.was` / `.now`. |
| Warning | `input '<id>': timeout_secs <n> is outside 1-300, so set to 300, the most time the bound allows…` | Raised by every route that takes a whole config — the load, `POST /api/v1/config/reload`, `PUT /api/v1/config` and the WS `update_config` — for each RTSP input whose `timeout_secs` is outside 1–300. Earlier releases read the field nowhere, so any value sat in configs harmlessly; it now bounds the session setup and, once a session plays, the wait for each video or audio frame. The value is **repaired** to 300 rather than the config refused (at load that was a node that would not start): above 300 is brought down to it, and 0, which bounded nothing, is given the most time the bound allows, not the least — repaired to 1, an input that played on a camera slow to answer would stop connecting. The load and the reload write the repair back to `config.json`. An edit naming the input is still refused. Input-scoped. Carries `error_code: "rtsp_timeout_repaired"` and `details.field` / `.was` / `.now`. |
| Warning | `input '<id>': rtsp_url …. It is kept, and the input reports it and does not connect; an edit of the input is refused until it is changed.` | Raised by the same four routes for each RTSP input whose `rtsp_url` an edit naming the input refuses: `rtsps://` (`error_code: "rtsps_unsupported"`) or a URL the URL parser cannot read (`"rtsp_url_unparseable"`). Nothing is repaired: no rewrite keeps what the URL means (`rtsps://` made `rtsp://` drops its TLS), so the input is kept as configured and reported each time a whole config holding it is taken. Neither connects: the input raises one Critical `rtsp` event at each start and does not retry. A URL the parser reads but whose password it may misread is not reported here; the input warns of it as it starts (`rtsp` `rtsp_userinfo_misread`). The message never quotes the URL. Input-scoped; `details` carries only the `error_code`. |
| Warning | `BILBYCAST_BOND_RT_{TABLE,PRIO}_BASE is set to "…", which is not a whole number as written. It has been DISCARDED and the default base … is in use…` | Raised once at startup, per variable, when a gateway-routing range base holds something that is not a whole number as written (`0xBD00`, `7000x`, or a number with spaces around it such as `" 7000"` — nothing is trimmed). The default base is used, as every release did, so behaviour is unchanged; the event is new. Carries `error_code: "bond_rt_base_unparseable"` and `details.env_var` / `.value` / `.status` (`"unparseable"`) / `.default` / `.accepted` (the bounds). An empty or blank value is unset and raises nothing. Not `deprecated_env_var`: these variables are host-level and stay, and that event tells the operator to remove the variable, which for a moved base would put the reserved range back where it was moved from. Source: `engine::bond_routing::Bases::report`, called from `main.rs`. |
| Critical | `bond gateway routing is disabled for this process: BILBYCAST_BOND_RT_…_BASE=… is refused: … Use a base from … to …` | Raised once at startup when either range base is a whole number outside its bounds (tables 256–4294967040; priorities 1–744 or 1001–32510), past `u32` included. Gateway routing is off until the value is fixed and the edge restarted: no orphan sweep, and every gateway leg fails to program with the same text — see [bonding-gateway-routing.md](bonding-gateway-routing.md) §4. One event names every refused variable. Carries `error_code: "bond_rt_base_refused"`, `details.status` (`"refused"`) and `details.refused[]` of `{ env_var, value, accepted }`. |

The first three carry `error_code: "deprecated_env_var"` plus structured
`details.env_var`, `details.replacement`, `details.status`
(`"deprecated"` / `"removed"` / `"unparseable"`) and `details.value`, so the
Events page can show what to set instead and what the current value was. The
events are raised before the manager WebSocket connects and flush from the
queue on the first successful auth. Source of truth for the two lists:
[`src/config/env_compat.rs`](../src/config/env_compat.rs).

Currently reported as **deprecated** (five entries, `DEPRECATED`):
`BILBYCAST_INGRESS_RESIDENCE_MS` → `tuning.ingress_residence_ms` (or the
per-input field), `BILBYCAST_PROBE_SESSION_LIMITS` →
`tuning.probe_session_limits`, `BILBYCAST_PROBE_4K` → `tuning.probe_4k`,
`BILBYCAST_MEDIA_PLAYER_CONTROLLER` → `tuning.media_player_controller` (or the
per-input `operator_control`), and `BILBYCAST_MEDIA_PLAYER_PCR_DEADLINES` →
`tuning.media_player_pcr_deadlines` (or the per-input `pcr_deadlines`). As
**removed** (eight entries, `REMOVED`): `BILBYCAST_ENABLE_SO_TXTIME`
(collapsed onto `BILBYCAST_ENABLE_TXTIME`), `BILBYCAST_EGRESS_PACING` /
`_BUFFER_MS` / `_RESIDENCE_MS` (per-output config fields since 2026-06),
`BILBYCAST_BOND_FWMARK_BASE` (never read by anything),
`BILBYCAST_TESTBED_TRACE_EVENTS` (the trace has its own tracing target, so
`RUST_LOG=info,bilbycast_edge::testbed_events=debug` selects it),
`BILBYCAST_MEDIA_PLAYER_INCREMENTAL_MP4` (→ nothing: the bounded incremental
MP4 reader is unconditional in release builds, and the whole-file demux this
selected survives under `cfg(debug_assertions)` only, because its
resident-memory cost is the OOM the bounded reader fixed), and
`BILBYCAST_INGRESS_BUFFER_MS`.

`BILBYCAST_INGRESS_BUFFER_MS` is not a relocation. It is reported as removed
because it never had any effect in **any** release — the node-wide setpoint it carried was
consulted only after the per-input setpoint had already answered, so no value
it held could change behaviour. `tuning.ingress_dejitter_ms` is the field that
works; reviving the variable as a fallback would have started adding ingress
latency to every UDP/RTP input on a host whose unit file still pins it.

### Flow Lifecycle (`flow`)

| Severity | Message | Trigger |
|----------|---------|---------|
| info | Flow '{id}' started | Flow successfully created and running |
| info | Flow '{id}' stopped | Flow stopped by command or config change |
| critical | Flow '{id}' failed to start: {error} | Flow startup error (input bind, output bind, validation) |
| critical | Flow input lost: {error} | Input task exited unexpectedly |
| info | Output '{id}' added to flow '{flow_id}' | Output assigned and started on a running flow |
| info | Output '{id}' attached to flow '{flow_id}', not started: it is passive | A hot route reached an output with `active: false`: it has no task, and `activate_output` or `POST /api/v1/outputs/{output_id}/active` starts it |
| info | Output '{id}' removed from flow '{flow_id}' | Output unassigned and stopped on a running flow |
| warning | Output '{id}' failed to start on flow '{flow_id}': {error} | Output startup failure within a running flow |
| info | Input '{id}' created | Independent input created via CRUD command. `input_id` set on event |
| info | Input '{id}' updated | Independent input updated via CRUD command. `input_id` set on event. On the `update_input` WS command an edit to an input whose flow is running restarts that flow, and this event fires only once the flow is running on the edit — see the two rows below, and `input_resource_critical` under [System Resources](#system-resources-system_resources), for when it is not |
| info | Input '{id}' deleted | Independent input deleted via CRUD command. `input_id` set on event |
| info | Output '{id}' created | Independent output created via CRUD command. `output_id` set on event |
| info | Output '{id}' updated | Independent output updated via CRUD command. `output_id` set on event |
| info | Output '{id}' deleted | Independent output deleted via CRUD command. `output_id` set on event |
| info | Flow '{flow_id}': active input switched to '{input_id}' | Input switched via API or manager command. `input_id` set on event. Details: `{ previous_input_id }`. The TS continuity fixer lets the new input's CCs pass through (a clean-break CC jump at the cut), injects the new input's cached PAT/PMT (version-bumped to force re-parse), forwards all packets immediately, and — if the new input has ingress `video_encode` — asks the re-encoder to emit an IDR on its first post-switch frame. Visible switch latency at the receiver is one to two frames for both passthrough and ingress-transcoded inputs. Fully format-agnostic — inputs can use different codecs, containers, and transports (e.g., H.264, H.265, JPEG XS, uncompressed ST 2110, any audio). For non-TS transports the fixer leaves the payload unchanged except for one bit: the first 188-byte stride after the switch that happens to start 0x47 and parse as a PCR has its discontinuity-indicator bit set. |
| info | Flow '{flow_id}': output '{output_id}' set active/passive | Output toggled by `activate_output` or `POST /api/v1/outputs/{output_id}/active`, the only two routes that change `active` on an existing output. Raised for the running flow that lists the output, with the definition as it stands in the config at that moment; with no running flow listing it, only the flag changes and no event is raised. `output_id` set on event. Details: `{ active: bool }`. A press landing during a whole-config push is kept in the config, but the runtime may disagree until the next push or press reconciles it (`configuration-guide.md`, Output Types). |
| warning | Flow '{flow_id}': output '{output_id}' could not be set active/passive: {error} | The running flow could not follow the press, in practice a start the engine refused: this build does not carry the output type, or an MXL host's libmxl probe failed. The flag goes back to what it was, because the same refusal at the flow's next start would take the whole flow off air; the command answers `error_code: output_activate_failed`, and the REST route HTTP 500. A socket failure does not raise this: an output opens its socket on its own task, after the ack, which answers success (`configuration-guide.md`, Output Types). `output_id` set on event. Details: `{ error_code: "output_activate_failed", active: bool, error }`. |
| info | Input '{id}' added to flow '{flow_id}' | Input hot-attached to a running flow via the `add_input` WS command (or the `update_flow` / `update_config` diff). An `add_input` of an input the node already has saves the definition it was sent, which is the one that runs (its `active` flag kept); one another enabled or running flow holds is refused before anything is spawned or saved (`command_ack.error_code: validation_error`, "already assigned to another flow"), as a whole config refuses one input in two flows — and so is a `create_flow`, `update_flow`, `start_flow` or `restart_flow` that would leave a flow that runs holding such an input (`create_flow` starts the flow whatever its `enabled` says, so a disabled one counts as running). New input joins as warm-passive — `activate_input` flips it active seamlessly via the existing switch path. Sibling inputs + every output keep running. |
| info | Input '{id}' removed from flow '{flow_id}' | Input hot-detached from a running flow via the `remove_input` WS command (or the `update_flow` / `update_config` diff). The fixer's per-input PSI cache is evicted so a later re-add under the same id doesn't carry stale PAT/PMT. Cross-flow subscribers see `RecvError::Closed` cleanly. |
| warning | Input '{id}' failed to add to flow '{flow_id}': {error} | The running flow refused a hot add. The ack of an `add_input` carries `input_already_member`, `hitless_leg_change_requires_restart` or `pid_bus_master_clock_mismatch` (raised beside its Critical) when that is why. An `add_input` refused for any other reason does not raise it. The config checks refuse a bad definition or an input another flow holds (`validation_error`), a reserved id (`input_id_reserved`), a taken port (`port_conflict`) and an input a `seq_aware` Hitless leg cannot merge on (`hitless_seq_aware_leg_unsequenced`); a flow that is not running is refused with no code. None of these raises an event. While flow starts are gated the refusal is `input_resource_critical`, with its own event (see [System Resources](#system-resources-system_resources)). A listener input's bind failure inside the 600 ms window after the add raises its own `port_conflict` / `bind_failed` event, with that code on the ack. A refused `remove_input` raises no event: `input_not_member`, `active_input_in_use` and `pid_bus_input_in_use` are on its ack only. |
| warning | Master clock source input '{id}' is being removed from flow '{flow_id}' | **R5**. A hot `remove_input` takes out the input an assembled flow's `pcr_source` named when the flow started, and which the running assembly no longer references, an `update_flow_assembly` having moved it. One it still references is refused instead (`pid_bus_input_in_use`). The flow's clock does not change, whatever the message says of the PLL: that move is refused while the master clock runs the source-PCR PLL (`pid_bus_pcr_source_change_requires_restart`), so the flow is not on this input's PCR. Details: `{ error_code: "master_clock_input_removed", input_id, flow_id }`. |
| warning | Output '{output_id}' detached from flow '{flow_id}' in the config only — {reason} | The runtime removal behind a detach failed in a way that means nothing of the output can be running, so the two planes were reconciled by hand: the output left `config.json` without the engine ever stopping a task for it. Raised by the `remove_output` WS command and by `DELETE /api/v1/flows/{flow_id}/outputs/{output_id}` — both route through one classifier, so both behave identically. `reason` is either `the flow is running and had no task for it (a passive output, or one already gone)` (only `OutputConfig::active()` outputs are spawned, so a passive one never had a handle) or `the flow is not running` (a disabled flow, or one no longer in the config). Details: `{ error_code: "output_detached_without_runtime_removal", flow_id, output_id, reason, runtime_error }`. **No event, and no detach, when the flow is merely between lives** — a flow mid-teardown or mid-bring-up is refused instead (`command_ack.error_code: "flow_not_running"` on the WS path, HTTP 409 on REST), because a rebuild resolves from a snapshot that still lists the output and would bring it straight back up. |
| critical | Flow '{id}' was stopped to apply a configuration change and could not be restarted: {error} | An `update_config` push could not be reconciled surgically — an input the engine refused to surrender, or an output reconcile that found no runtime to diff against — so the flow was escalated to a destroy + rebuild, and `create_flow` then failed. **The push still persists and still acks success**, so this event is the only record that the flow is off air. |
| critical | Flow '{id}' is still running the inputs and outputs the pushed configuration replaced, and that configuration could not be resolved to restart it: {error} | Same escalation as the row above, but the rebuild was refused at `resolve_flow` before anything was torn down. Deliberate ordering: a config push touches every flow and cannot abort on one of them, so a rebuild that was never going to resolve leaves the flow running on its previous configuration rather than taking it off air to find that out. The runtime and `config.json` now disagree until the next successful push. |
| warning | Input '{input_id}' update refused: flow '{flow_id}' could not be restarted with it and is running on the previous definition: {error} | The `update_input` WS command (or `PUT /api/v1/inputs/{input_id}`, which runs the same rebuild) edited an input whose flow is running, and the flow did not come back up on the edit — `create_flow` failed, or **the edited input itself** raised `port_conflict` / `bind_failed` inside the 600 ms bind window `create_flow` / `update_flow` also hold a flow to. A bind failure another member of the flow raises there is not the edit's: it is a fault the flow already had (a standby whose port something else holds fails on every start), so the edit applies and the flow runs with it, as it did before. The input's previous definition was put back and the flow restarted on it; the edit is **not** persisted. (If the edited flow could not even be resolved it is never stopped, and the same refusal is raised.) The command fails with `command_ack.error_code: "input_update_flow_restart_failed"` (HTTP 409 on REST), never a success ack. Flow-scoped. Details: `{ error_code: "input_update_flow_restart_failed", flow_id, input_id, error, cause_error_code }` — `cause_error_code` is the restart failure's own code (`port_conflict`, `bind_failed`) or `null`. |
| critical | Flow '{flow_id}' is down: it could not be restarted with the edited input '{input_id}' ({error}) nor with that input's previous definition ({rollback_error}) | As above, but the flow could not be started on the previous definition either — for example flow starts became gated (`resource_limits.critical_action: "gate_flows"`, a metric gone critical) while the edit was being tried. A gate already shut when the edit arrives never gets this far: the flow is not stopped and the edit is refused with `input_resource_critical` (see [System Resources](#system-resources-system_resources)). The restart on the previous definition is deliberately **not** held to the bind window: it puts back the flow the edit found running, so a fault that flow already had (an output's start-time Critical, say) recurs and reports through its own event, as at any start, instead of taking the flow down. The flow is **not running**; the configuration keeps the previous definition, the one it last ran on. The command fails with `command_ack.error_code: "input_update_rollback_failed"` (HTTP 500 on REST). Details: `{ error_code: "input_update_rollback_failed", flow_id, input_id, error, cause_error_code, rollback_error }`. |
| warning | Output '{id}': at this bitrate the delay buffer's 64 MiB holds {held_ms} ms of its {delay_ms} ms delay, so packets are dropped before they are due and the output sends nothing while the rate stays this high; shorten the delay | A UDP, RTP, SRT or RIST output's `delay` buffer passed its 64 MiB bound (each packet charged its payload and its slot) and dropped its oldest packets — the ones due next — each counted into the output's `packets_dropped`. Raised at the first drop of an overflow episode; the episode lasts until 60 s of the stream pass with nothing dropped, and the next drop after that raises it again. A single-leg SRT output builds its buffer anew for each connection, so a peer that reconnects during an overflow raises it again on each connection. A delay the bound cannot hold at the stream's rate drops every packet before it is due, so the output sends nothing while it lasts: shorten the delay. No recovery event. Until edge#235 the bound was a packet count (a 10 s delay overflowed above about 25 Mbit/s) and its drops were counted nowhere. See [Output delay](configuration-guide.md#output-delay). Output-scoped (`output_id` set on the event). Details: `{ error_code: "output_delay_overflow", output_id, delay_ms, held_ms, max_bytes, dropped_packets }` — `held_ms` is the stream time the full buffer spans, `dropped_packets` what the push that began the episode dropped. |
| warning | Flow '{id}' gained/lost a bonded input; N running UDP/RTP output(s) with unset egress_pacing keep their spawn-time '{mode}' pacing | A hot `add_input` / `remove_input` (or the `update_flow` input-set delta) flipped whether the flow's input set contains a `bonded` input, while UDP/RTP outputs whose `egress_pacing` is unset (auto) are running. Auto-resolution (`pcr` iff the flow has a bonded input) is evaluated once at output spawn and the surgical input hot-swap paths deliberately don't restart outputs, so the running pacing is stale until the operator restarts the listed outputs (or the flow). What runs right now is on `OutputStats.egress_pacing_effective`. Details: `{ error_code: "egress_pacing_auto_stale", flow_id, output_ids, running_mode, resolved_mode_now }`. |
| warning | Edge-added A/V skew {n} ms on flow '{id}' exceeds the EBU R37 ±40 ms limit … | The exact lip-sync error introduced by this edge's PTS-touching stages (`FlowStats.av_skew`) exceeded ±40 ms for two consecutive 5 s polls. Details: `{ error_code: "av_skew_exceeded", skew_ms, worst_abs_ms, lipsync_trim_ms, threshold_ms }`. The configured lipsync trim counts toward the skew (a ±100 ms deliberate trim WILL alarm — by design, the operator asked for an offset that large). |
| info | Edge-added A/V skew on flow '{id}' recovered to {n} ms | Skew back under 30 ms (hysteresis). Details: `{ error_code: "av_skew_recovered", skew_ms }`. |
| warning | Edge-added A/V skew {n} ms on output '{id}' (flow '{flow}') exceeds the EBU R37 ±40 ms limit … | The same, for an output that re-encodes audio and/or video: its own transcode stages report on `OutputStats.av_skew`, which the flow-level check never read — so an output whose audio was 64 ms off raised nothing. **Output-scoped** (`output_id` set on the event), latched per output so one output's alarm never masks another's recovery. Details: `{ error_code: "av_skew_exceeded", output_id, flow_id, skew_ms, worst_abs_ms, threshold_ms }`. |
| info | Edge-added A/V skew on output '{id}' (flow '{flow}') recovered to {n} ms | Details: `{ error_code: "av_skew_recovered", output_id, flow_id, skew_ms }`. |
| warning | A/V mux interleave p95 {n} ms on flow '{id}': the audio and video next to each other in the stream are that far apart in PTS … | Windowed p95 of `OutputStats.av_interleave` exceeded 1200 ms for two consecutive polls. Consumer players with ~1 s default caching (VLC) will starve their audio queue on this stream. It does not measure lip sync: a deep mux plays in sync, and a source whose own tracks are mis-timed against each other reads the same (releases up to 0.117.0 said "not a lip-sync fault"). Details: `{ error_code: "av_interleave_deep", window_p95_abs_ms, threshold_ms }`. |
| info | A/V mux interleave on flow '{id}' recovered to p95 {n} ms | Windowed p95 back under 900 ms. Details: `{ error_code: "av_interleave_recovered", window_p95_abs_ms }`. |
| warning | Output '{id}' (flow '{flow}'): PCR send jitter (pcr_trust p99) is above the 30 ms gate-4 tier-2 limit … | A UDP or RTP output that **re-encodes video** (its TS video replacer was built) and runs **`forward`** egress pacing — auto-resolved or explicit — has a `pcr_trust` p99 above 30 ms (gate 4's operational tier 2; this sampler cannot express the ETR 290 PCR_AC bound) on two consecutive 5 s polls. Auto leaves such an output on `forward` unless the flow has a bonded input, so its packets leave as the transcode chain emits them. Judged only once the 4096-sample reservoir has rotated its first 1024 samples out (a few minutes after the output starts, at 25 PCR/s), so an encoder's open never raises it. One constant message, so the manager coalesces repeats: it names `egress_pacing: "pcr"` as the fix and its cost — about 50 ms of added latency, rising to the longest transcode stall it absorbs, the encoder's open on the restart that applies it included (most of a second on some hardware encoders); past about 1 s the egress residence cap sheds packets instead (`egress_shed`) — and says a lighter encode keeps that latency down. `estimated_added_latency_ms` is the larger of 50 ms and the worst sample: a floor, which leaves out that restart's encoder open. Advisory: the edge changes no pacing, and an explicit `forward` warns too — acknowledge it if the latency matters more. See [Outputs that re-encode video](configuration-guide.md#outputs-that-re-encode-video). Output-scoped (`output_id` set on the event). Details: `{ error_code: "egress_pcr_accuracy_exceeded", output_id, flow_id, egress_pacing_effective, wire_pacing_tier, p99_us, p95_us, max_us, samples, threshold_us: 30000, recover_below_us: 20000, suggested_egress_pacing: "pcr", estimated_added_latency_ms, transcode_pcr: { offset_ms, late_frames, offset_raises } or null }` — on a coalesced repeat the manager keeps the first row's details; the edge log line carries the latest numbers. |
| info | Output '{id}' (flow '{flow}'): PCR send jitter (pcr_trust p99) is back under 20 ms / … no longer a forward-paced video re-encode, so its PCR send jitter warning is cleared … | Clears the warning above. `reason: "within_limit"` — p99 back under 20 ms (readings of 20–30 ms hold the warning). `reason: "no_longer_applies"` — the output restarted (an edit removes and re-adds it under its id) on `pcr` or `servo`, without its video re-encode (judged once it is sending, since its transcode chain is built before its first datagram), or as an output type that is not UDP/RTP; the message then says to watch p99, latency and `egress_shed` on a `pcr` output, since `pcr` pacing can add latency over time that p99 does not show. Not raised when the flow itself restarts or the output moves to another flow: the warning's state belongs to the flow's watch, which starts empty, so a warning still open then is not cleared by an event. Details: `{ error_code: "egress_pcr_accuracy_recovered", output_id, flow_id, reason, egress_pacing_effective, p99_us, samples }` (`p99_us` / `samples` null when the restarted output has sent no PCR yet). |

**Source**: `src/engine/manager.rs`, `src/manager/client.rs`. Hot-swap engine paths: `FlowRuntime::{add_input, remove_input}` (`src/engine/flow.rs`). A/V quality watcher: `src/engine/av_quality_watch.rs`. Output delay overflow: `src/engine/delay_buffer.rs`.

> Note: the R5 `master_clock_input_removed` event above rides the **`flow`**
> category. The PLL fallback / recovery events below use a separate
> **`master_clock`** category.

### Flow groups (`flow_group`)

Start / stop of a whole flow group, distinct from the per-member `flow`
lifecycle events each member also emits. All three are message-only — no
`details`, therefore no `error_code`.

| Severity | Message | Trigger |
|----------|---------|---------|
| critical | Flow group '{group_id}' start rolled back: member '{id}' failed: {error} | One member failed to start, so every member already started was destroyed again. The group-start command then fails. |
| info | Flow group '{group_id}' started ({n} members) | Every member came up. |
| info | Flow group '{group_id}' stopped ({n} members; {m} failures) | Group stop finished. Best-effort: an individual member's stop failure is counted here and logged, it does not abort the remaining stops. |

**Source**: `src/engine/manager.rs` (`start_flow_group`, `stop_flow_group`).

---

### SDI (`sdi`, `sdi-decklink` feature)

Native SDI (Blackmagic DeckLink) capture and playout. Every event carries an
`error_code`; match alarm rules on that, never on message text.

Both halves carry structured `details` and emit on the **`sdi`** category:
playout (`engine::output_sdi`) via `emit_output_with_details`, capture
(`engine::sdi_io`) via its local `emit_sdi` helper (which additionally scopes
the event to both `flow_id` and `input_id`, so the UI can hang the alarm on the
input's row). The manager keys alarm rules on **both** `category` and
`error_code`, so a single category-scoped `sdi` rule catches capture and
playout alike; a rule keyed only on `error_code` works regardless.

The governing design intent: **signal loss never stops the transport stream**.
The card substitutes bars/black, and the edge keeps encoding them deliberately
so downstream sockets and decoder state stay warm. The operator gets an alarm
instead of a silently healthy-looking stream — which is the entire reason this
path talks to the Blackmagic SDK rather than FFmpeg's `decklink` avdevice, where
that bit is unavailable.

#### Capture (`engine::sdi_io`, category `sdi`, structured `details`)

| Severity | error_code | Trigger / behaviour |
|----------|------------|---------------------|
| warning | `sdi_signal_lost` | Card reports `bmdFrameHasNoInputSource` — cable pulled, source down, or a forced `format` mismatching the source. **Nothing restarts**; the card's bars/black keep being encoded. Emitted on the *transition* (and on a first frame that is already unlocked), not per frame. Queryable state lives on `InputStats.sdi_stats.signal_present` — a manager connecting after the loss still sees it |
| info | `sdi_signal_restored` | Signal came back. Transition-triggered |
| info | `sdi_capture_opened` | Capture (re)opened. One per capture session, including re-opens. `details = { error_code, width, height, frame_rate_num, frame_rate_den, session }` |
| warning | `sdi_capture_open_failed` | Device open failed. Retried every 500 ms until it returns; **one event per session, not one per retry** — an unplugged device must not flood the bus. `details = { error_code, error, session }` |
| warning | `sdi_raster_changed` | Source raster changed. The session re-opens with `auto` re-detection; the muxer + PTS/audio clocks persist across the re-open, so receivers see a clean continuation rather than a stream reset |
| warning | `sdi_capture_lost` | Device errored or vanished. Supervision loop re-opens with a 500 ms backoff |
| info | `sdi_pipeline_started` | Capture→encode pipeline came up for a session. `details = { error_code, session, … }` |
| info | `sdi_audio_started` | Embedded audio negotiated. `details = { error_code, codec, channels, sample_rate, bitrate_kbps }` |
| info | `sdi_scte35_emitted` | An SCTE-104 VANC trigger was decoded and translated into an SCTE-35 section on the egress PID. Only with `scte35_extraction: true`, and only for `splice_insert`-family opcodes. `details = { error_code, session, splice_event_id, opcode }` |
| info | `sdi_captions_detected` | CEA-608 or CEA-708 caption data appeared in VANC. Only with `captions_extraction: true`. Fires on the absent→present transition, **once per caption type per capture session** — a re-open re-arms it. Presence is *detected*, not decoded; queryable state lives on `InputStats.sdi_stats.captions_cea608_present` / `captions_cea708_present`. `details = { error_code, session, caption_type, cc_count }` |
| warning | `sdi_audio_codec_unsupported` | `audio_encode.codec` is outside the AAC family (the only family an SDI input can mux). **Degrades to video-only** — the flow lives. `details = { error_code, codec }` |
| warning | `sdi_audio_encoder_init_failed` | Audio encoder would not start. **Degrades to video-only** — deliberately not fatal; losing sound beats losing the feed. `details = { error_code, error }` |
| critical | `sdi_encode_failed` | Video encoder would not open (bad params, no GPU session). **Fatal for the input** — re-opening the device would just spin on a config problem |
| critical | `sdi_encode_config_failed` | Encoder config could not be built. Fatal, same reasoning. Also logged locally, because a standalone edge with no manager attached would otherwise fail silently. `details = { error_code, error }` |
| critical | `sdi_pixfmt_unsupported` | `pixel_format: v210` reached the runtime. Fatal. Defensive — config validation rejects this at load. `details = { error_code, pixel_format }` |
| critical | `sdi_encode_chroma_unsupported` | Encoder chroma / bit-depth the UYVY422 unpacker cannot produce. Fatal. Defensive — validation rejects this at load. `details = { error_code, chroma, bit_depth }` |
| critical | `sdi_no_media_codecs` | Build lacks the `media-codecs` feature; the input cannot encode anything |

#### Playout (`engine::output_sdi`, category `sdi`, structured `details`)

| Severity | error_code | Trigger / behaviour |
|----------|------------|---------------------|
| info | `sdi_playout_opened` | Playout opened. `details = { error_code, device, mode, width, height, frame_rate_num, frame_rate_den }` |
| info | `sdi_scte104_queued` | An inbound SCTE-35 section was decoded and re-encoded as SCTE-104 VANC, queued to ride the next scheduled frames. Only with `scte35_injection: true`. The cue is repeated across three frames for wire reliability, and only frames actually written to the card spend a repeat — so a frame dropped against the playout grid never silently consumes one. `details = { error_code, device, splice_event_id, opcode }` |
| warning | `sdi_playout_open_failed` | Device open failed; retrying on a 500 ms backoff. One event per session, not per retry. `details = { error_code, device, mode, error }` |
| critical | `sdi_playout_mode_unsupported` | The card refused this mode/device combination. **Fatal** — a retry can never fix a config problem. `details = { error_code, device, mode, error }` |
| warning | `sdi_playout_raster_mismatch` | Decoded video's raster ≠ the configured `mode`. Frames are **dropped rather than displayed garbled**. Throttled to 1 per 5 s. `details = { error_code, decoded_width, decoded_height, mode_width, mode_height, mode }` |
| warning | `sdi_playout_chroma_unsupported` | Decoded chroma is not 8-bit 4:2:0/4:2:2, so it cannot be packed to UYVY422. Frames drop rather than show corrupted colour. Throttled. `details = { error_code, pixel_format }` |
| warning | `sdi_playout_decode_failed` | Video decoder would not open. Throttled. `details = { error_code, codec, error }` |
| warning | `sdi_playout_card_not_draining` | 25 consecutive frames refused by the card (`Busy`) — playback is running but nothing is being presented, so **every frame is now being dropped**. Usual cause is lost reference/genlock. Escalated from a counter to an alarm precisely because at this point the drop counter alone understates a total outage. Throttled. `details = { error_code, device, consecutive_busy }` |
| warning | `sdi_playout_audio_stalled` | An audio block's schedule position fell before the playout epoch — the source stepped its PTS behind the first video frame — so **audio has stopped scheduling and the output is silent**. Distinct from the startup case: blocks dropped before the first successful audio write are expected (video pre-roll has already begun playback, and dropping past audio is what preserves lip-sync) and deliberately do **not** alarm |
| warning | `sdi_playout_lost` | Scheduled write failed. The device is re-opened with backoff; the card's cumulative late/dropped counters restart, so the edge rebases them |
| critical | `sdi_no_media_codecs` | Build lacks `media-codecs`; the output cannot decode anything. `details = { error_code }` |

#### Flow bring-up gates (`engine::flow`, category `flow`)

| Severity | error_code | Trigger |
|----------|------------|---------|
| critical | `sdi_decklink_unavailable` | An `sdi` input was configured but the boot probe found no DeckLink device — the input refuses to start rather than retry forever |
| critical | `sdi_feature_disabled` | An `sdi` input in a build compiled without the `sdi-decklink` Cargo feature |
| critical | `sdi_playout_unavailable` | An `sdi` output in a build compiled without the `sdi-decklink` Cargo feature. Surfaces as a flow-start error |

Throttled playout warnings share one 5 s window per cause, so a persistently
wrong-raster source alarms once per 5 s rather than at frame rate.

Config schema: [`configuration-guide.md`](configuration-guide.md#sdi-input-blackmagic-decklink).
Telemetry: [`metrics.md`](metrics.md#sdi-telemetry-sdi_stats--sdi_devices).
Full subsystem reference (hardware gotchas, verification): [`sdi.md`](sdi.md).

---

### Master Clock (`master_clock`)

PLL lock-state transitions for flows whose master clock runs the source-PCR
PLL (`master_clock.kind = source_pcr_pll` / `contribution`, or the `auto`
cascade's PLL rung). Emitted by the per-flow fallback watcher in
`src/engine/master_clock.rs`.

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| warning | PCR PLL did not lock within {n}s on flow '{id}' (reason: {reason}); falling back to wallclock | The PLL failed to lock within the grace window (`pll_lock_timeout_s`, default 30 s). The master clock drops to the wallclock rung; output PCR is bounded but no longer tracks the source. | `{ error_code: "master_clock_pll_fallback", input_id, samples_received, samples_needed: 100, p99_jitter_us, lock_threshold_us: 100, fallback_reason, waited_s }`. `fallback_reason` is `"no_pcr_observed"` (no PCR samples), `"insufficient_samples"` (< 100 samples), or `"jitter_too_high"` (samples seen but p99 jitter above the lock threshold). |
| info | PCR PLL re-acquired lock on flow '{id}' (input '{id}'); leaving wallclock fallback | The PLL converged again after a prior fallback. The master clock self-heals back to the PLL rung; the grace window is reset. | `{ error_code: "master_clock_pll_recovered", input_id, samples_received, p99_jitter_us }`. |

**Source**: `src/engine/master_clock.rs` (`fire_fallback`, the recovery branch). Telemetry counterpart on `FlowStats.master_clock` (`fallback_active` / `fallback_reason`) — see [`metrics.md`](metrics.md#master-clock-telemetry-flowstatsmaster_clock) and [`clocking.md`](clocking.md#telemetry).

> The egress / ingress de-jitter residence-cap shed surfaces as **stats**
> (`OutputStats.egress_shed`, `InputStats.ingress_dejitter_shed`), **not** as
> dedicated events — see [`metrics.md`](metrics.md#wire-pacing-and-egress-de-jitter-telemetry-outputstats).

---

### Source clock discontinuities (`flow`)

The PCR-ingress sampler that feeds the master-clock PLL also watches the
**source** timing for discontinuities and raises a Warning `flow` event on
each. These describe the incoming stream (a stream-source change, a looping
file wrapping, a splicer stepping the clock), not a fault in the edge — a
single discontinuity is expected on input switches and loop points. Each is
debounced so a churning source doesn't flood the feed.

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| warning | source PCR discontinuity on flow '{id}' (input '{id}'): {n} ms jump | A PCR jumped by > 500 ms in either direction from the previous PCR **on the same PID** — an MPTS carries one clock per program, and judging every PCR against the previous one of any program flagged the inter-program skew on ~91 % of a media-player MPTS's PCRs. The flow's continuity fixer then sets DI on that PID's next PCR and leaves CC as the source sent it — unless the jumped PCR carries DI already (the muxer-mode rewriter's on a jump, the fixer's on a switch's first PCR, the source's own), when the event is raised and counted but no second DI is armed (until 2026-10 one was, a PCR late). Not raised on a flow whose inputs carry no TS, which runs no watcher (until 2026-10 PCM or ANC bytes that read as PCRs could raise it). | `{ error_code: "source_pcr_discontinuity", input_id, pcr_pid, prev_pcr_27mhz, new_pcr_27mhz, gap_ms }` — `pcr_pid` is new; `gap_ms` is signed and modular (a backward step used to read about −16 500 000 ms) |
| warning | source PTS discontinuity on flow '{id}' (input '{id}', PID 0x{pid}): {n} ms jump | A per-PID PES PTS made a backward jump. No DI is armed for it (a PES timestamp is not the time base; a jump that moves the PCR raises the PCR row, which does). | `{ error_code: "source_pts_discontinuity", input_id, pid, prev_pts_90khz, new_pts_90khz, gap_ms }` |
| warning | source DTS discontinuity on flow '{id}' (input '{id}', PID 0x{pid}): {n} ms jump | A per-PID PES DTS made a backward jump (video reorder streams). No DI is armed for it, as for PTS. | `{ error_code: "source_dts_discontinuity", input_id, pid, prev_dts_90khz, new_dts_90khz, gap_ms }` |

**Source**: `src/engine/pcr_ingress_sampler.rs`.

---

### Bandwidth (`bandwidth`)

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| warning | Flow '{id}' bandwidth exceeded limit ({current} Mbps > {limit} Mbps) | Input bitrate exceeds configured `bandwidth_limit.max_bitrate_mbps` for the grace period (alarm action) | `{ current_mbps, limit_mbps, action: "alarm" }` |
| critical | Flow '{id}' blocked: bandwidth exceeded limit ({current} Mbps > {limit} Mbps) | Input bitrate exceeds configured limit for the grace period (block action) — packets dropped until bandwidth normalizes | `{ current_mbps, limit_mbps, action: "block" }` |
| info | Flow '{id}' bandwidth returned to normal, unblocked | Bitrate returned within limits after being blocked — flow resumes | `{ current_mbps, limit_mbps }` |
| info | Flow '{id}' bandwidth returned to normal ({current} Mbps <= {limit} Mbps) | Bitrate returned within limits after alarm | `{ current_mbps, limit_mbps }` |

**Source**: `src/engine/bandwidth_monitor.rs`

---

### SRT (`srt`)

#### SRT Input

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | SRT input connected (mode=listener) | Listener accepted a caller connection | `{ mode, local_addr, stream_id }` |
| info | SRT input connected (mode={mode}) | Caller connected to remote | `{ mode, local_addr, remote_addr, stream_id }` |
| info | SRT input connected (mode={Mode}, redundant leg {n}) | A leg of a SMPTE 2022-7 input attached — on every attach of either leg, its first and each re-acquisition after a loss. `{Mode}` is that leg's configured mode (`Listener` / `Caller` / `Rendezvous`). Until edge#182 only leg 1 raised it, once per connect cycle and with `mode=listener` hard-coded whatever its mode | `{ mode, leg, local_addr, remote_addr, stream_id }` |
| warning | SRT input 2022-7 leg {n} did not connect within 15s; still trying | A **listener** leg of a SMPTE 2022-7 input has had no caller 15 s into its first acquisition, once per leg. The leg keeps waiting and the other leg carries meanwhile; a caller leg reports through the connect-failure latch instead. Replaces the never-catalogued `SRT input 2022-7 leg 2 did not connect within 15s; running single-leg` (details `{ mode, leg, reason, budget_ms }`), which leg 2 raised in either mode before it gave up until both legs had been lost | `{ mode, leg, local_addr, after_ms, other_leg }` — `other_leg` `connected` / `down` |
| warning | SRT input disconnected, reconnecting | Peer disconnected, reconnection in progress | `{ mode, local_addr }` or `{ mode, remote_addr }` |
| warning | SRT input 2022-7 leg {n} stale connection detected | A **listener** leg of a SMPTE 2022-7 SRT input has delivered nothing 3 s plus its TSBPD delay (the larger of its configured receive latency and the one the handshake negotiated) after the other leg first delivered since this leg was accepted, the other leg still attached and having delivered within the last second. Both legs carry one stream, so the other leg delivering says the source is not silent, and the leg is taken for a stale accept: a caller that gave the connection up while it waited in the listener's queue (srt-transport queues up to 16 while the leg is attached), its own new connection queued behind it. The leg is dropped and re-accepted at once, with no `Redundant leg {n} lost`, while the other leg carries on in the same merger. Never raised while the other leg is down or silent, when a silent source and a stale accept look the same: such an accept still breaks on the peer idle timeout (`peer_idle_timeout_secs`, 30 s by default) and raises `Redundant leg {n} lost`. A caller leg is never judged. A connection libsrt has already given up when the leg accepts it (its caller closed it, or went silent past the idle timeout, while it was queued) is closed and the next accepted with no event at all. Until 2026-10 a stale accept held the leg until the idle timeout, and a given-up one was attached, announced and lost at once | `{ leg, mode, local_addr, waited_ms, other_leg }` — `other_leg` is always `connected`; `waited_ms` counts from the other leg's first delivery |
| warning | SRT input '{id}' payload format changed from {from} to {to} | A settled single-socket input (listener, caller or bonded — not a 2022-7 pair, which settles afresh only after both legs are lost) received 50 datagrams in a row clearly in the other framing — an RTP version 2 header over whole TS packets, or whole TS packets alone that are not all NULL — and re-settled on it: its sender changed framing, or the datagram the input first settled on misled it (raw PSI ahead of RTP from a bilbycast sender older than 2026-10). Datagrams in the other framing before the run completes are dropped; the sequence gap check starts afresh. A datagram in the settled framing restarts the count; NULL packets alone and chunks cut off a byte stream leave it where it is. Until 2026-10 the first settle held for the input's life and such a sender was dropped for good | `{ error_code: "srt_payload_format_changed", input_id, from, to, datagrams }` — `from` / `to` `rtp_ts` / `raw_ts`, `datagrams` the run (50) |
| critical | SRT input connection failed: {error} | Listener accept failed; or caller mode — 5 consecutive connect attempts failed (latched: fires once per connect cycle, re-arms on a successful connect; the input's stats state flips to `connect_failed`). On a SMPTE 2022-7 input: a caller leg latches its own, a **Warning** while the other leg is connected (see the latch paragraph above); a listener leg whose listener has closed for good — its accept channel gone, which the wrapper does only on the listener's own close — raises the Critical once and is not retried, while the other leg carries on; the input stops only once both legs have failed so | `{ mode, local_addr/remote_addr, stream_id, error }` + `{ input_id, consecutive_failures }` in caller mode; on a 2022-7 leg also `{ leg, other_leg }` |

#### SRT Output

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | SRT output '{id}' connected | Peer connected (listener) or caller connected. `output_id` set on event. On a SMPTE 2022-7 output this is leg 1, with `leg: 1` in its details, raised on every attach of leg 1 — its first and each re-acquisition after a loss | `{ mode, local_addr, remote_addr, stream_id }`; on a 2022-7 output `{ mode, leg, local_addr }` |
| info | SRT output '{id}' 2022-7 leg 2 connected | Leg 2 (the `redundancy` leg) of a SMPTE 2022-7 output connected, on every attach of leg 2. Its own message, not leg 1's: the manager folds an event into an unacknowledged row with the same message and does not compare details, so leg 1's text would hide it as a count on leg 1's row. `output_id` set on event | `{ mode, leg, local_addr }` |
| warning | SRT output '{id}' 2022-7 leg {n} did not connect within 15s; still trying | Either leg of a SMPTE 2022-7 output, in either mode, has not accepted a caller or reached its peer 15 s into its first acquisition, once per leg. The leg never gives up: it keeps accepting or dialling, the other leg carries meanwhile, and it attaches whenever its peer comes. A re-acquisition after a loss raises no such Warning, as the leg-lost event has already said the leg is down. Replaces `SRT output '{id}' 2022-7 leg 2 did not connect within 15s; running single-leg` (details `{ mode, leg, reason, budget_ms }`): until edge#182 leg 1 was accepted or dialled first with no timeout, and leg 2 got one 15 s attempt per connect cycle. `output_id` set on event | `{ mode, leg, after_ms, other_leg }` — `other_leg` `carrying` / `down` |
| warning | SRT output '{id}' disconnected | Peer disconnected or connection lost. On a SMPTE 2022-7 output (`redundant: true`), the moment a loss leaves neither leg attached; each leg is already being re-acquired on its own, and the output, still subscribed, discards what it receives without counting it as drops. `output_id` set on event | `{ mode, local_addr/remote_addr }`; on a 2022-7 output `{ mode, redundant }` |
| warning | SRT output '{id}' stale connection detected | A listener-mode output, after accepting a caller, sends what the flow publishes and judges the connection by the ACKs; none within 3 s of the first datagram it sent reads as a stale connection (a caller that timed out its handshake and retried), which is closed and re-accepted. Not raised when it had nothing to send within 3 s of the accept — an input still silent, whose keepalives an SRT output holds back until its media has gone out raw TS — since no ACK could come; such a connection is kept, and a stale one breaks on the peer idle timeout (`peer_idle_timeout_secs`, 30 s by default) and raises `disconnected` instead. An output whose stream is not what the flow publishes as it came — one that transcodes, runs SMPTE 302M, filters a program, rewrites PIDs or delays its stream — sends the caller nothing ahead of that stream and judges the connection by the ACKs to its own first datagrams instead, with the same 3 s from the first one sent. Before 2026-10 the keepalives were sent and ACKed, so a silent input's stale connection was caught within 3 s. A SMPTE 2022-7 output's listener leg raises the row below instead. `output_id` set on event | |
| warning | SRT output '{id}' 2022-7 leg {n} stale connection detected | A **listener** leg of a SMPTE 2022-7 output judges each caller it attaches as the single-leg output judges one it cannot probe: by the ACKs to the leg's own first datagrams, none within 3 s of the first it sent reading as stale. The leg is dropped and re-accepted at once — neither the leg-lost Warning nor `disconnected` is raised for it — while the other leg carries on. Nothing sent, nothing judged, as above. A leg re-accepts after every loss, and its listener keeps accepting callers while the leg is attached (srt-transport queues up to 16), so a re-arm can take a connection whose caller gave up long before; one libsrt has already given up by then (its caller silent past the idle timeout) is closed and the next accepted with no event at all. Until 2026-10 a leg attached such a connection unjudged and sent into it until the peer idle timeout (30 s by default), then raised the leg-lost Warning; one libsrt had given up was attached, announced, and lost at its first send. The message is fixed per leg. `output_id` set on event | `{ mode, leg, other_leg }` — `other_leg` `carrying` / `down` (the other leg attached or not) |
| critical | SRT output '{id}' connection failed: {error} | Caller can't reach remote, or bind fails. `output_id` set on event | `{ mode, remote_addr, stream_id, error }` |
| critical | SRT output '{id}' cannot reach its peer — {n} consecutive connection attempts failed, still retrying | Caller-mode output, `error_code: srt_output_peer_unreachable`. Fires once as the count crosses `CONNECT_FAILED_THRESHOLD` (5), then every 20th attempt (~10 min at the retry loop's 30 s cap). The output's stats `state` also flips to `connect_failed` (manager renders it red as "CONNECT FAILED"), re-arming on a successful connect — the output twin of the SRT-input row above. **Why:** the connect retry runs forever and was silent, so a peer that rebooted left the feed permanently dead reporting `idle`, which the manager also uses for a stopped flow (issue #100). Until 2026-10 the message carried a run of 26 spaces after the dash | `{ error_code, output_id, remote_addr, attempts, error }` |
| warning / critical | SRT output '{id}' 2022-7 leg {n} cannot reach its peer — {n} consecutive connection attempts failed, still retrying | The same for a **caller** (or rendezvous) leg of a SMPTE 2022-7 output, same `error_code` and cadence, counted afresh on every acquisition of the leg — its first, and each re-dial after a loss. A **Warning** while the other leg is attached, since the output is then on air, and a Critical otherwise. Leg 1's count is the output's while leg 2 is not attached, so it alone drives `connect_failed` (shown only while nothing is sent), and an output leg 2 carries never reads `connect_failed`; leg 2's drives nothing. The leg keeps dialling. Until 2026-10 the legs raised none: the 15 s `did not connect` Warning of a leg's first acquisition was all, and a lost leg whose peer never came back said nothing after its leg-lost event | `{ error_code, output_id, remote_addr, attempts, error, leg, mode, other_leg }` — `other_leg` `carrying` / `down` |
| critical | SRT bonded output '{id}' cannot open any bonding member — {n} consecutive connection attempts failed, still retrying | Caller-mode output with a `bonding` block, `error_code: srt_bond_connect_failed`. Its group connect fails only when no member can be started: every member's `interface_binding` NIC gone since the output started, or libsrt opening none of the members' sources (a `local_addr` this host does not have, a fixed source port already in use). A peer that does not answer is not this event — the connect returns once the members are started, and the group then fails whole (`SRT bonded output '{id}' disconnected`, see the bonding paragraphs below). Fires as the count reaches `CONNECT_FAILED_THRESHOLD` (5, about 4 s in), then at most once every 10 minutes while the failures last — by time, since the group connect backs off only to 5 s, where every 20th attempt would repeat it every ~100 s — and afresh at the threshold of every later connect. The output's stats `state` reads `connect_failed` from the 5th failed attempt until a connect succeeds. Not `srt_output_peer_unreachable`, which says the peer is not answering: here no peer was dialled. Up to v0.118.0 the output raised nothing for this, logged each failure and read `waiting` (or `idle`, had it sent before) (edge#215). `output_id` set on event | `{ error_code, output_id, mode: "caller-bonded", bonding_mode, attempts, error, members: [{ index, addr, source }] }` — `error` as the connect worded it (*could not open or bind a socket on source … — is each address assigned to this host?*, or *no bonding member could be prepared: …* naming each missing NIC), `members` each member's source as resolved when the event fires |

#### SRT socket-group bonding members

Native libsrt bonding (`bonding` block on an SRT input or output — not the `bonded` input/output type, whose events are under [Bonding](#bonding-bond)). Input events carry `flow_id` and `input_id`, output events `output_id`; every one has `{ mode: "caller-bonded" | "listener-bonded", bonding_mode }` in its details. The whole-group events above (`SRT bonded input disconnected, reconnecting`, `SRT bonded output '{id}' disconnected`) still cover losing **every** member.

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| warning | SRT bonded {input\|output} '{id}': running on N of M bonding members (redundancy reduced) — member {i} down, re-adding | **Caller:** the group has run below its configured member count for `max(connect timeout + 2 s, 5 s)` while at least one member is still Idle or Running. The edge keeps re-adding the down members (1 s backoff doubling to 30 s). **Listener:** an accepted bonded session has run below the most live members it has had for as long; only the remote caller can re-add. Never while no member is live. Once per episode on either side. A caller's episode survives a whole-group reconnect, so one in between does not repeat it; a listener tracks each accepted session on its own, so a session that drops and is re-accepted starts afresh, and a warning raised before the drop gets no restored | `{ error_code: "srt_bond_member_down", configured, connected, down: [{ index, addr, source, down_secs, last_error }] }` (caller; `source` is the address the member last tried to connect from, or `unbound`, and `last_error` the reason — e.g. *the handshake did not complete from source …*, a missing NIC, *could not open or bind a socket on source … — is that address assigned to this host?*, or a re-add libsrt refused) or `{ error_code, configured: <peak>, connected, missing: [peer] }` (listener) |
| info | SRT bonded {input\|output} '{id}': all M bonding members connected again / back to N bonding members | Every configured member (caller) or the session's peak member count (listener) is live again after an `srt_bond_member_down` | `{ error_code: "srt_bond_member_restored", configured, connected }` |
| warning | SRT bonded {input\|output} '{id}': bonding member {i} ({addr}) connects without its configured source — {reason} | A caller member's configured source cannot be applied, so it connects unbound: a `local_addr` of the other address family than the peer, or an `interface_binding` NIC with no usable IPv4 address (or only IPv4 against an IPv6 peer). Once per member for the life of the input/output | `{ error_code: "srt_bond_source_not_applied", index, addr, local_addr, interface, reason }` |

The bonded caller input's `SRT input connection failed` (above) also carries `members: [{ index, addr, source }]` — each member's source as that connect cycle resolved it. That event covers a connect that fails outright, which a bond does only when **no** member can be opened: every member's NIC missing, or every member's `local_addr` one this host does not have (the error then reads *could not open or bind a socket on source … — is that address assigned to this host?*). The bonded caller **output** raises `srt_bond_connect_failed` (under SRT Output above) for the same case, with `members` as resolved when it fires; up to v0.118.0 its connect errors reached only the log.

A bond whose members open but never complete a handshake — every member pinned to a source the kernel routes out of the wrong interface, say — is different: libsrt reports the connect as made once the members are spawned, so `SRT bonded input connected (caller)` fires, and the group then fails whole after the connect timeout, over and over. Neither `SRT input connection failed` nor the output's `srt_bond_connect_failed` (each connect "succeeds", resetting its count) nor `srt_bond_member_down` (no member is ever live) fires for it. The whole-group Warning does: on a caller group, `SRT bonded input disconnected, reconnecting` and `SRT bonded output '{id}' disconnected` carry `members: [{ index, addr, source, was_live, last_error }]` — each member's last source, whether it was ever Idle or Running in that group, and for one that was not, `last_error` *the handshake did not complete from source … (no answer, or the peer rejected it)*. The group listing carries no reject reason, so a peer refusing every member — a passphrase or stream id it does not accept — reads the same as an unreachable path, on every reconnect.

One member state raises nothing here by design. libsrt can leave a caller member listed Pending after its handshake has finished — a race inside libsrt's own group connect, seen on loopback, LAN paths and loaded hosts — and it never sends on such a member. The SRT library wrapper (`srt-transport`) replaces it itself, connecting the same endpoint again, and logs it at warn (`srt-io: group … finished its handshake but libsrt left it pending …`). Usually that takes about a second: it closes the stranded member first while another member is up at the peer, or, when none is, closes it once the replacement is up. When none is up but another member is still handshaking — or is listed broken by libsrt and being replaced in turn — it waits for that to resolve first (up to about a second past that member's connect timeout), so the remote listener never lists more members than the bond has — an overlap beside a third live member would leave a bilbycast listener's `srt_bond_member_down` unresolved for the rest of the session. Either way it lands inside the window before `srt_bond_member_down` would fire here, so no event follows. Before the wrapper did this, such a member sat "handshaking" for good: `srt_bond_member_down` fired and never resolved, or, as a bonded output's only member, the output stalled with no event at all. If the replacement itself fails, the member is down like any other and the events above apply.

**Source**: `src/engine/input_srt.rs`, `src/engine/output_srt.rs`, `src/srt/bond_supervisor.rs`

---

### Bonding (`bond`)

Emitted by bonded inputs and outputs (`src/engine/input_bonded.rs`,
`src/engine/output_bonded.rs`) when the underlying
`bonding_transport::BondSocket` signals a path lifecycle transition
or a change in the aggregate bond health. Stats-level per-path
metrics (RTT, loss, throughput, alive/dead) continue to flow every
stats snapshot regardless — these events are transition-only alarms
meant to complement the live stats pane.

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | bonded {input\|output} path '{name}' (#{id}) alive (M/N paths up) | A previously-dead path saw a keepalive ack (sender) or an inbound datagram (receiver) | `{ path_id, path_name, scope, alive_count, total }` |
| warning | bonded {input\|output} path '{name}' (#{id}) dead: {reason} (M/N paths up) | No keepalive ack within `keepalive_miss_threshold × keepalive_interval` (sender) or no inbound packet within the same window (receiver) | `{ path_id, path_name, scope, reason, alive_count, total }` |
| warning | bonded {input\|output} degraded — 1/N paths up (redundancy lost) | Bond dropped from ≥ 2 alive paths to exactly one | `{ path_id, path_name, scope, alive_count, total }` |
| critical | bonded {input\|output} down — 0/N paths up (media plane offline) | Every path went dead | `{ path_id, path_name, scope, alive_count: 0, total }` |
| info | bonded {input\|output} recovered — M/N paths up | Bond returned to ≥ 2 alive paths after a Degraded or Down state | `{ path_id, path_name, scope, alive_count, total }` |
| warning | bonded {input\|output} bond sender restarted — reassembly re-anchored (epoch X → Y) | A *different* nonzero session epoch arrived on 2 consecutive control packets — the sender process restarted and the receiver dropped its reassembly anchor, pending NACKs, and FEC state. `old_epoch = 0` means no epoch had been adopted yet (first contact with an epoch-aware sender). Counted on `BondLegStats.session_resets` | `{ error_code: "bond_session_reset", old_epoch, new_epoch, path_id, path_name, scope }` |
| warning | bonded {input\|output} path '{name}' (#{id}) socket rebuilt: {reason} | The interface watcher re-created, re-pinned, and swapped a UDP leg's socket in place. `reason` is one of `interface_changed` (ifindex churn — USB dongle re-plug / NIC re-enumeration), `interface_restored` (pinned NIC or source address came back), `send_errors` (a run of consecutive ENODEV / EADDRNOTAVAIL / ENETUNREACH / EHOSTUNREACH on send). Gateway-mode legs additionally get their policy route re-programmed. Counted per path on `BondPathLegStats.rebuilds` | `{ error_code: "bond_path_rebuilt", reason, path_id, path_name, scope }` |
| warning | bonded {input\|output} path '{name}' (#{id}) interface lost — pinned NIC or source address disappeared | The pinned interface (or bound source address) vanished under a UDP leg. Emitted once per disappearance; a later `PathDead` (keepalive timeout) and an eventual `socket rebuilt: interface_restored` follow independently | `{ error_code: "bond_interface_lost", path_id, path_name, scope }` |
| warning | bonded output '{id}': payload N B exceeds the per-datagram budget M B and is not 188-byte-aligned TS | Oversized **TS** payloads are re-chunked at 188-byte packet boundaries to fit the configured `path_mtu` (default 1500) and never trigger this. The warning fires only for a payload that is **not 188-aligned** (non-TS essence) and therefore cannot be re-chunked — it is sent whole (never dropped) and will IP-fragment on a leg whose MTU it exceeds. Budget = `path_mtu` − IP/UDP (28 IPv4 / 48 for IPv6 literals or hostnames) − relay tunnel framing (16/44 B on relay legs) − RIST/RTP framing (12 B on RIST legs) − bond header (12 v1 / 16 v2) − AEAD envelope (29 B when `encryption_key` is set) − FEC repair headroom (when FEC is configured). Emitted **once per output**, with the running count on `BondLegStats.oversize_payloads` | `{ error_code: "bond_payload_exceeds_mtu", output_id, payload_bytes, budget_bytes }` |
| critical | bonded output '{id}': gateway route for path '{name}' (via {gw}) is gone and re-programming failed | **Category `media`**, though it is listed here with the rest of the bond's path telemetry. The 5 s route-integrity re-assert (`BondRouteManager::is_intact`) found the leg's policy route missing and `program()` failed, usually because the device is still absent (USB re-enumeration). The route goes missing when its private table is emptied (the kernel flushes it on link-down / device-destroy without any watcher-visible signal) or its `from <source>` rule is removed or altered (an `ip rule flush`, a network manager removing rules it did not create). Emitted once per failing streak; the re-assert keeps retrying every 5 s and logs a warn on the eventual repair. Until repaired the leg rides the main default route (cosmetic bond) | `{ error_code: "bond_gateway_route_lost", output_id, path_id, path_name, gateway }` |
| warning | bonded {input\|output} path '{name}' reconnecting: {reason} | The leg's link dropped or is failing to (re)establish and the transport is re-dialing in the background (QUIC self-redial). Carries the **specific** cause so the operator sees *why* a leg won't come up — beyond the generic keepalive-timeout `PathDead`. Emitted once per down-episode by the transport (not flap-deduped here) | `{ error_code: "bond_leg_reconnecting", reason }` |
| warning / info | bonded {input\|output} path '{name}' (#{id}) moved to {backup\|primary} relay {addr} | A relayed leg (`"type": "relay"`) with two relays moved the relay it sends on, with its far end: **Warning** to the backup, **Info** back to the primary. `reason` is `relay_silent` (its relay stopped answering), `peer_elsewhere` (the far end is heard on the other relay) or `failback` (both are heard on the primary again, for a minute). The leg's channels, and the bond, ride the move. Flow-scoped, with the bonded input or output. One event per move, a move to a relay that has not answered (with relays up to v0.20.0, the rotation off a silent one) raised once it answers, so rotating between two silent relays raises one; a leg raises no peer-gone or ready-again events, since the bond's path alive / dead events cover them. Before v0.118.0 a leg moved only when its relay stopped answering, or on any refused datagram, and said nothing | `{ error_code: "bond_leg_relay_moved", path_id, path_name, scope, tunnel_id, from_relay_addr, to_relay_addr, from_idx, to_idx, reason }` |
| info / warning | bonded output '{id}' leg '{name}' (#{id}) diagnosis: {headline} | Per-leg self-diagnosis of a degraded / dead leg. **Info** when the leg is healthy again, **Warning** otherwise. Carries a plain-English headline, a suggested fix, and the per-check detail (RTT / loss / egress-interface findings) | `{ error_code: "bond_leg_diagnosis", path_id, path_name, headline, suggested_fix, checks, chosen_egress_interface, flow_id }` |
| warning | bonded output '{id}' leg '{name}': bond protocol version mismatch — peer reports v{v}, this end equalization-stamps v2 | The peer bonded input reports bond-protocol v1 but this output equalization-stamps v2 — the peer can't parse the v2 header, so the leg stays on v1 (no equalization). Enable equalization (auto/on) on **both** ends to clear it | `{ error_code: "bond_protocol_version_mismatch", component, output_id, path_id, path_name, peer_version, local_version, flow_id }` |
| warning | ingress_dejitter_ms ignored on bonded input '{id}' (would shed bond bursts) | A per-input `ingress_dejitter_ms` was set on a **bonded** input — silently ignored because the rate-paced de-jitter servo would shed the bond's bursty delivery (15–30 % loss). Use `hold_ms` / `max_bonding_latency_ms` to control bond latency instead | `{ error_code: "bond_ingress_dejitter_ignored", input_id }` |

Further bond-related alarms are emitted **under a different category**
than `bond`, so a `category:bond` filter alone will not surface them — the
shared-leg capacity broker's three events ride category **`bonding`**, and the
two leg-encryption alarms ride category **`media`** (as does the gateway-route
loss above):

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| warning | shared uplink '{key}' can't honour its priority flows: {n} Mbps short of the reserved demand of its Critical/Normal flow(s) | **Category `bonding`.** The shared-leg capacity broker found a shared uplink carrying ≥ 2 bonded flows that can't meet the reserved demand of its Critical/Normal-tier flows (bonded-output priority tiers are critical / normal / best_effort, default best_effort) | `{ error_code: "bond_leg_oversubscribed", leg, capacity_bps, member_count, unmet_bps, guaranteed_unmet_bps, min_viable_bps }` |
| info | shared uplink '{key}' no longer over-subscribed | **Category `bonding`.** Recovery counterpart to `bond_leg_oversubscribed` | `{ error_code: "bond_leg_oversubscribed_cleared", leg }` |
| warning | bonded flow admitted onto over-subscribed shared uplink '{leg}' — combined min-viable rates exceed its capacity | **Category `bonding`.** Advisory-by-default P4 admission check: a flow landed on a shared uplink whose co-resident flows' combined min-viable rates exceed its capacity (refuses only under strict mode) | `{ error_code: "bond_leg_admission_pressure", leg }` |
| warning | bonded output '{id}': {n} leg(s) unencrypted ({u} UDP, {r} RIST) — set encryption_key, with UDP or QUIC legs, for confidentiality | **Category `media`.** Once at the bonded output's start, when it has no `encryption_key` and one or more UDP or RIST legs, which then carry media in the clear. Set a 64-hex-char key (same value on the bonded input) to ChaCha20-encrypt UDP legs; the key does not cover a RIST leg (a keyed bond with one is refused, `bond_rist_leg_unencrypted` below), so use UDP or QUIC legs in its place. QUIC legs are always TLS, and a relay leg always carries one encryption layer, so neither is counted. Releases up to 0.118.0 counted UDP legs only, and carried no `rist_legs` | `{ error_code: "bond_legs_unencrypted", component, output_id, udp_legs, rist_legs }` |
| critical | bonded {input\|output} '{id}' RIST path '{name}': the bond `encryption_key` does not encrypt RIST legs, so this leg would carry the bond's media in the clear. Use a UDP or QUIC leg in its place, or remove the key (bond_rist_leg_unencrypted); not started | **Category `media`.** A bonded input or output whose `encryption_key` is set and that has a RIST leg, at its own start: the key seals the UDP and relay legs only and does not cover a RIST leg. The input or output does not start (an input binds nothing); the rest of the flow runs. Every write route refuses such a bond with the same text — `POST` / `PUT /api/v1/inputs` and `/api/v1/outputs`, the WS `create_input` / `update_input` / `add_input` / `create_output` / `update_output` / `add_output`, and a whole config (`PUT /api/v1/config`, WS `update_config`) for the bonded inputs and outputs it adds or changes — so this fires for one a config already held, which still loads. Releases up to 0.118.0 started such a bond | `{ error_code: "bond_rist_leg_unencrypted", component: "bonded_input" \| "bonded_output", input_id \| output_id }` |

(`bond_leg_oversubscribed`, `bond_ingress_dejitter_ignored`,
`bond_legs_unencrypted` and `bond_rist_leg_unencrypted` are also described in prose in
[`docs/bonding.md`](bonding.md).)

**`reason`** (on path-dead events) is one of `keepalive_timeout`,
`receive_timeout`, `transport_error`. Per-path alive/dead events are
**flap-deduped with a 2 s grace window** — an alive↔dead transition
arriving within 2 s of the opposite transition for the same path is
suppressed so a flapping link doesn't flood the events feed (stats
still reflect reality via `PathStats.dead`). Bond-aggregate events
(`degraded` / `down` / `recovered` / `session reset`) always emit and
are not flap-deduped; rebuild / interface-lost events are rate-limited
inside the bonding library (1 s minimum rebuild interval with
exponential backoff up to 64 s while send-error rebuilds fail to clear
the error run, 2 s watcher cadence) rather than deduped here.
`send_errors` rebuilds on a path **already marked dead** are not
emitted at all — a persistently unreachable gateway would otherwise
produce one warning per backoff interval forever; the PathDead /
PathAlive transitions are the operator's signal there (stats still
count every rebuild via `BondPathLegStats.rebuilds`).

**Source**: `src/engine/input_bonded.rs`,
`src/engine/output_bonded.rs`, forwarder helper in
`src/manager/events.rs::run_bond_event_forwarder`; `bond_leg_relay_moved`
from the relay leg's supervisor in `src/tunnel/udp_relay_client.rs`. Liveness detection
and event generation live inside `bilbycast-bonding` at
`bonding-transport/src/health.rs` + `sender.rs` + `receiver.rs`.

---

### SMPTE 2022-7 Redundancy (`redundancy`)

| Severity | Message | Trigger |
|----------|---------|---------|
| warning | Redundant leg 1 lost | SRT redundant leg 1's socket broke. The leg is re-acquired about 1 s later (`LEG_REACQUIRE_DELAY`) — a listener leg re-accepts on its listener, a caller leg re-dials with back-off (capped at 30 s) — while leg 2 carries on in the same merger. Until edge#182 a lost leg was not redialled while the other was up. Details: `{ leg, mode, other_leg }`, `other_leg` `connected` / `down` read off the other leg's socket status, so a socket that broke a moment ago reads `down` |
| warning | Redundant leg 2 lost | The same for leg 2 |
| critical | Both redundant legs lost | A loss left neither leg of a SMPTE 2022-7 SRT input connected. Each leg is being re-acquired on its own, and the input starts its merger, failover and format detection afresh; with `redundancy.path_differential_ms` set, what the merger already holds still goes out at its own release time, ahead of anything the legs bring back, and the input's `buffered_hitless` stats are withdrawn until the legs bring RTP back. Should the first packet they bring back not be RTP (raw TS, which passes no hold), whatever is still held goes out at once, in sequence order, ahead of it: a burst of at most the hold less the time from the last packet before the loss to that one. When both legs break together it fires once, on the second loss, whose leg-lost event reads `other_leg: down`. A leg that connects and drops again while the other is down raises it on each flap (the manager folds the repeats into one row). Until edge#182 it also fired when a lone leg 1 was lost after leg 2 had blipped, as leg 2 was never redialled |
| warning | SRT redundancy on raw TS: running active-leg failover, not hitless dedup | An SRT redundant input carries **raw TS** (no shared cross-leg RTP sequence), so the merger can't do 2022-7 seq-aware dedup and falls back to active-leg failover. Configure the publisher to send RTP/TS (SMPTE ST 2022-2) for true hitless behaviour. Raised when the pair settles its payload format as raw TS — once per pair, on the first datagram either leg delivers that is not NULL packets alone (data that is neither RTP nor TS is taken for raw TS), afresh after both legs are lost. Until 2026-10 data that was neither RTP nor TS left the format unsettled and raised it on every datagram. A sender's idle keepalive (NULL packets alone) settles nothing; until 2026-10 one arriving first settled raw TS, raised this Warning on an RTP pair and published every RTP header inside the TS. When the input sets `redundancy.path_differential_ms`, which holds and orders RTP/TS only, the details carry it too and `fix_hint` says it does nothing on raw TS; the message is the same either way. Details: `{ error_code: "redundancy_failover_mode", format: "raw_ts", fix_hint, path_differential_ms? }` |
| warning | SMPTE 2022-7: leg SSRC mismatch — both legs must carry byte-identical RTP including SSRC | A 2022-7 dual-leg merge saw the two RTP legs go on carrying different SSRCs; hitless dedup needs byte-identical RTP (including SSRC) on both legs. Raised by a buffered merger (`redundancy.path_differential_ms` set) on an RTP input, or — since 2026-10 — on an SRT input pair whose legs carry RTP, once each time the merger's `buffered_hitless.ssrc_mismatch` count rises, within one hold of the packet that confirmed it. The count rises once per episode of the legs disagreeing for the merger's stale time — a second past `path_differential_ms` and, on an SRT pair, the legs' receive-latency difference — with both delivering (a packet within the last second each). A source that changes its SSRC changes it on both legs, whose copies of the change reach the merger apart by less than that, so it counts nothing; until 2026-10 it counted one at every change, as the count rose at the first packet that disagreed. A leg delivering nothing is no evidence, and an SRT pair forgets both legs' SSRCs when both are lost, so a sender restarting on a new SSRC counts none. Details: `{ error_code: "redundancy_ssrc_mismatch", mismatch_count }` |
| warning | SMPTE 2022-7: leg 1 dropped — surviving on the other leg | **RTP input** with `redundancy.path_differential_ms` (its buffered merger) only: leg 1 has delivered nothing for a second while leg 2 is up. The same text with `leg 2` for leg 2. Health is judged as the hold releases packets, so it is judged while either leg still delivers. Details: `{ error_code: "redundancy_leg_dropped", leg, prev_health, new_health, leg1_health, leg2_health }` — health `Unknown` (no packet yet), `Up` or `Down` |
| critical | SMPTE 2022-7: both legs lost (last transition: leg 1 → down) — input has no source | **RTP input** with a buffered merger: a leg judged down leaves neither leg up (the other `Down`, or `Unknown` — never delivered). The text names the leg whose transition it was. Health is judged only as the hold releases packets, and once neither leg delivers the last release comes `path_differential_ms` after the last packet, so this fires only when that is past the second a leg has to fall silent for — a hold over 1000 ms; with a shorter hold the legs keep their last health and it never fires. Details as `redundancy_leg_dropped`, `error_code: "redundancy_both_legs_down"` |
| info | SMPTE 2022-7: leg 1 recovered — both legs healthy | **RTP input** with a buffered merger: a leg judged down delivers again (`Down` to `Up`; a leg's first packet raises nothing). The same text with `leg 2`. The text says both legs are healthy whatever the other leg's state; read `leg1_health` / `leg2_health`. Details as `redundancy_leg_dropped`, `error_code: "redundancy_leg_recovered"` |
| warning | SRT output '{id}' 2022-7 leg {n} lost; reconnecting | A leg of a SMPTE 2022-7 **SRT output** failed a send (its peer closed or the connection broke), or — on a keepalive the output held back, all it has while its input is silent — libsrt has given its socket up. That leg's stats (`srt_stats` for leg 1, `srt_leg2_stats` for leg 2) disappear with it, and the leg is re-acquired on its own about 1 s later (`LEG_REACQUIRE_DELAY`; a caller leg then backs off up to 30 s) while the other leg carries on; its connected Info fires again when it attaches. When leg 1 is lost, leg 2 takes over counting `packets_sent` / `bytes_sent`, so the output still reads `active`; when leg 1 is back it counts again. **Output-scoped** (`output_id` set, no `flow_id`), and its code is distinct from the RTP input's flow-scoped `redundancy_leg_dropped`, so a Routine filtered on either fires on its own side only. The message is fixed per leg, so each leg's losses fold into one row; the other leg's state is in `details.other_leg`, decided from both legs' verdicts on the same payload: `carrying` (it took the payload, or shed it on a full queue; on a held-back keepalive, its socket is up) or `down` (its send task is gone, its socket given up, or no leg is attached there), so two legs lost on one payload both read `down`, followed by the `disconnected` row under SRT Output. Until edge#182 a lost leg stayed down until both legs had gone and the pair reconnected, leg 1 first, and `other_leg` could read `connecting` (leg 2 inside its 15 s connect budget), which is gone. Details: `{ error_code: "redundancy_output_leg_lost", leg, mode, other_leg }` |

**Source**: `src/engine/input_srt.rs` (`redundancy_failover_mode`,
and `redundancy_ssrc_mismatch` on a pair),
`src/engine/input_rtp.rs` (`redundancy_ssrc_mismatch`, `redundancy_leg_dropped`,
`redundancy_leg_recovered`, `redundancy_both_legs_down`),
`src/engine/output_srt.rs` (`redundancy_output_leg_lost`)

---

### RTMP (`rtmp`)

#### RTMP Input (server)

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | RTMP publisher connected | An H.264 sequence header with its SPS and PPS, from the publish on air or, with none on air, from the first one heard. Every header acted on raises one: a publisher that repeats its header raises it again, and a publish that takes over raises it for the header it has sent. An audio-only publish raises none | |
| warning | RTMP publisher disconnected | The publish on air ended (it stopped, its connection closed, or it sent nothing for 300 s), or, with none on air, the first one heard did, whatever it had sent: a message the input does not carry counts. Not raised for a publish a newer one has taken over from, a publish that sent nothing, or a connection that never published | |
| critical | RTMP server error: {error} | The listener could not bind `listen_addr`, for any reason but the address being in use, which raises `port_conflict` instead. A failed accept is only logged | `{ error }` |

#### RTMP Output (push to Twitch / YouTube / any RTMP ingest)

The output task publishes to a remote RTMP server and reconnects with
exponential backoff (1, 2, 4, 8, 16 s, capped at `max(reconnect_delay_secs, 30 s)`),
forever unless `max_reconnect_attempts` is set.
Each event fires **once per distinct cause** — a backoff loop against an
unreachable server or a bad stream key raises **one** alarm, not one per retry —
and the dedup latch clears (with a `rtmp_output_connected` recovery event) on the
next successful connect. `output_id` (and `flow_id`) are set on every event; the
`stream_key` is never included. RTMP has no dedicated "expired key" code, so a
bad / expired / duplicate key is reported as a publish rejection.

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | RTMP output '{id}' connected to {url} | A connect succeeded after a prior failure (clears the alarm) | `{ error_code: "rtmp_output_connected", dest_url }` |
| warning | RTMP output '{id}' — could not reach the RTMP server (unreachable, refused, reset, or timed out) | TCP connect / handshake failed, or the server dropped the socket (the common way Twitch signals a bad key) | `{ error_code: "rtmp_connect_failed", dest_url, detail }` |
| warning | RTMP output '{id}' lost its connection to {url} | A previously-healthy publish dropped mid-stream | `{ error_code: "rtmp_connect_failed", dest_url, detail }` |
| critical | RTMP output '{id}' — the server rejected the publish ({code}) — the stream key is most likely wrong, expired, or already streaming elsewhere | Server returned an `onStatus` error (e.g. `NetStream.Publish.BadName`) or an `_error` to the `publish` command | `{ error_code: "rtmp_publish_rejected", dest_url, server_code, detail }` |
| critical | RTMP output '{id}' — the server rejected the connection ({code}) — check the destination URL and app path | Server returned `_error` to the `connect` command (wrong app / denied) | `{ error_code: "rtmp_connect_rejected", dest_url, detail }` |
| critical | RTMP output '{id}' gave up after {n} failed connection attempts to {url} | A connect and its `max_reconnect_attempts` retries failed in a row, and the output stops trying until it is restarted. `{n}` is the setting: one connect more has failed. With the field unset (the default) the output retries forever and this is never raised | `{ error_code: "rtmp_output_gave_up", dest_url, max_reconnect_attempts }` |
| warning | RTMP output '{id}': the source's {what} cannot be carried over RTMP (H.264 / HEVC and AAC only) without `{block}`; its {video / audio} is dropped | An MPEG-2 video source with no `video_encode`, or an MP2 / AC-3 / E-AC-3 / AAC-LATM source with no `audio_encode`. **Once per connection per essence.** Both used to be dropped without a word — an MPEG-2 + AC-3 source published an empty stream. Set the block named and the essence is re-encoded. Output-scoped (`output_id` on the event, the flow in `details.flow_id`), like the WebRTC and CMAF rows. `source_codec` is `"MPEG-2 video"` or `"{codec} audio (stream_type 0xNN)"` (`"AC-3 audio (stream_type 0x81)"`; edge 0.113.0+ — earlier `"audio (stream_type 0xNN)"`). A source no decoder here can read (AC-4) is dropped **without** this Warning from edge 0.113.0 — `audio_encode` could not help it (0.112.0 named it). | `{ error_code: "codec_needs_encode", essence, source_codec, needs, flow_id }` |
| warning | RTMP output '{id}': its audio track, PID 0x{pid}, is {codec} (stream_type 0x{nn}), which RTMP cannot carry or re-encode here ({what it carries}), and the program carries no audio track it can: the source's audio is not published | The audio track the output is on is in a codec RTMP can neither carry nor re-encode: AC-4 (no decoder exists), Opus-in-TS (no decode path on RTMP, whatever `audio_encode` says), or, on a build without `media-codecs`, anything but AAC. That happens only when the program has no audio stream RTMP can publish, pinned or not: unpinned the output takes the program's first audio stream it can publish, and a pin is taken, and falls back, only onto one it can (an AC-4 pin beside a track RTMP can publish falls back to that track with `audio_source_pid_not_found`); with none, the output is on the program's first audio stream. Releases up to 0.116.0 took the first audio stream whatever its codec and published no audio without a word (an MPTS whose first audio track is AC-4). **Once per episode**: not again while the output stays on that PID and codec, re-armed once it is on audio it can publish, and kept across reconnects. Output-scoped (`output_id` on the event, the flow in `details.flow_id`). `source_codec` is `"AC-4"`, `"Opus"`, `"MP2"`, `"AC-3"`, `"E-AC-3"` or `"AAC-LATM"`. No pin helps, since the program carries nothing else RTMP can publish. Under `silent_fallback` the output now lays silence meanwhile; an AC-4 track used to hold it off, so nothing went out. CMAF and WebRTC raise the same code in their own categories. | `{ error_code: "audio_codec_unpublishable", audio_pid, stream_type, source_codec, flow_id }` |
| warning | RTMP output '{id}': the source's AAC signals its channel layout in a program_config_element (channel_configuration 0) and no frame in {n} s has carried one; its audio is held back rather than published with a header no decoder can open | A PCE-signalled AAC source (channel configuration 0 — ISDB-T 1seg) whose layout no frame has carried for 5 s of its audio. The output holds that audio back, passed through or re-encoded: the FLV sequence header must carry the program_config_element (it is copied from the first frame that opens with one) and a re-encode's decoder needs it too. Such a source repeats its PCE far more often than this (NHK: about every half second), so the event means the source sends none — every audio tag would be undecodable. **Once per wait**, kept across reconnects, re-armed once a PCE arrives. Output-scoped (`output_id` on the event, the flow in `details.flow_id`). Before edge#210 the output published a two-byte header naming channel configuration 0 and no PCE — ffmpeg: "decode_pce: Input buffer exhausted before END element found" — and said nothing; with `audio_encode` it refused the source with a log line. CMAF and WebRTC raise the same code in their own categories. | `{ error_code: "aac_channel_layout_missing", held_secs, flow_id }` |

One further code rides the log rather than the WS event stream, in the same
shape as the encoder events below (structured `tracing::warn!` with an
`error_code` field, so alerting rules can match it):

| `error_code` | Severity | Trigger | Fields | What it tells the operator |
|---|---|---|---|---|
| `rtmp_bframes_unsupported` | warn | An RTMP output's `video_encode.bframes` is non-zero. The encoder is opened with `bframes = 0` regardless — one warn per encoder open. | `requested` | FLV tags carry DTS in the tag timestamp, and the re-encode path has none to give them: the encoder hands back no decode times, so its tag writers write composition time 0 (HEVC as Enhanced-RTMP `CodedFramesX`, which has no CTS field), and a reordering encoder would stamp display-order PTS as DTS and drive it backwards — which most ingests answer by dropping the publisher. (Passthrough of a B-frame source is unaffected: since edge#205 it carries the source's decode times and composition times.) Remove `bframes` from the RTMP output's `video_encode` to silence it; there is no configuration that makes B-frames work on this path. |

**Source**: `src/engine/input_rtmp.rs` (input), `src/engine/output_rtmp.rs` +
`src/engine/rtmp/client.rs` (output — `RtmpConnectError` carries the
publish-vs-connect rejection distinction through the `anyhow` chain)

---

### RTSP (`rtsp`)

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | RTSP connected to {url} | RTSP DESCRIBE/SETUP/PLAY succeeded — except inside a no-media episode (`rtsp_no_media` below) | `{ url }` |
| warning | RTSP input disconnected: {error}. Reconnecting in {n}s | Stream lost after a successful connection | `{ url, reconnect_delay_secs, error }` |
| warning | RTSP input '{input_id}': {url} answered PLAY but sent no video or audio frame within timeout_secs ({n}s). Reconnecting in {d}s; further attempts are not reported until a frame arrives — or, when the session had delivered frames, `RTSP input '{input_id}': no video or audio frame from {url} for timeout_secs ({n}s). …` | The receive watchdog ended a session that plays: no video or audio frame within the input's `timeout_secs` of PLAY, or of the session's last frame. Only a frame counts; RTCP sender reports do not. Typical causes: RTP that never arrives (`transport: "udp"` through NAT or a firewall), RTP whose payload type differs from the SDP's `rtpmap` with no `ssrc` in the SETUP reply (the RTSP client drops it), or a camera that stops sending and keeps the session open. Stands in for the session's `RTSP input disconnected` and opens a *no-media episode*: the sessions after it raise no `RTSP connected` and no disconnect event until one delivers a frame, so a camera that keeps answering PLAY and sending nothing is reported once, not every `timeout_secs` + `reconnect_delay_secs`. The input keeps retrying meanwhile, and the flow's health shows `no_data`. Flow- and input-scoped. New after edge 0.118.0, which had no receive watchdog: such a session showed `RTSP connected` and sat silent. | `{ error_code: "rtsp_no_media", url, transport, timeout_secs, reconnect_delay_secs, media_received }` — `media_received` is whether the session had delivered a frame before it went silent |
| info | RTSP input '{input_id}': media from {url} resumed after {s}s without video or audio | The first video or audio frame of a session after `rtsp_no_media`: closes the episode and stands in for that session's `RTSP connected`, so its loss raises `RTSP input disconnected` as usual. `silent_secs` runs from the last frame (or the PLAY) of the session that went silent. Flow- and input-scoped. | `{ error_code: "rtsp_media_restored", url, silent_secs }` |
| warning | RTSP input '{input_id}': rtsp_url has a ':' before its last '@' that the URL parser does not read as a username and password, … If that text holds a password, percent-encode a '#', '/', '?' or '@' in a username or password (%23, %2F, %3F, %40), or put them in the username and password fields | The input started with a `:` between its URL's `://` and last `@` and the URL parser reads no username or password there: `rtsp://admin:1234#5@cam/live`, which it reads as host `admin`, port 1234 and fragment `5@cam/live`. The same text can be a port ahead of an `@` in a path or query (`rtsp://cam:554/live?x@y`), which plays as meant, so no edit refuses it: the input connects to the host and port the parser reads, presents no credentials from the URL, and says so once per start (not per retry). Flow- and input-scoped; the message never quotes the URL. A URL with no `:` there (`rtsp://cam/live?x@y`), or whose userinfo the parser does read (`rtsp://user:pw@cam/stream@1`), raises nothing. | `{ error_code: "rtsp_userinfo_misread", url }` |
| critical | RTSP input '{input_id}' cannot connect: {reason}. It is not retried until its configuration changes | The input started with a URL it can never play: `rtsps://` (the RTSP client speaks no TLS) or one the URL parser cannot read. Raised once per start, flow- and input-scoped; the input then stops rather than retrying every `reconnect_delay_secs`, and a change to its configuration (which respawns it) or a flow restart judges it again. Only a whole config can hold such a URL — the edits that name an input refuse it (see the `config` Warnings `rtsps_unsupported` / `rtsp_url_unparseable`). | `{ error_code: "rtsps_unsupported" \| "rtsp_url_unparseable", url }` |

The disconnect event fires **once per connection cycle** — if the RTSP server is unreachable and the edge retries repeatedly, only the first failure emits an event. A new "connected" event followed by a new "disconnected" event will fire when the connection is established and then lost again.

A session the receive watchdog ends is the exception: it raises `rtsp_no_media` in place of the disconnect event, once per episode, and the next session to deliver a frame raises `rtsp_media_restored` in place of its connected event (rows above).

An attempt whose setup never completes — a refused connection, an error answer, or no answer to DESCRIBE, SETUP or PLAY within the input's `timeout_secs` — raises neither event on its own: it is logged at WARN (`RTSP connection lost: no answer to the connection or DESCRIBE within timeout_secs (10s). Reconnecting in 5s...`) and retried after `reconnect_delay_secs`. `{url}` and `details.url` are `rtsp_url` with everything between its `://` and its last `@` left out when a `:` lies there, found in the text rather than by parsing the URL, so a password with an unencoded `#`, `/` or `?` (`rtsp://admin:1234#5@cam/live`, which a URL parser reads as host `admin`, port 1234) is left out too. Only a `:` there can mean a password: with none (`rtsp://cam/live?x@y`, `rtsp://admin@cam/live`) the URL is shown as it is; with one, an `@` in a path or query hides the host ahead of it as well (`rtsp://user:pw@cam/stream@1` is shown as `rtsp://1`). The edge's own RTSP log lines show the URL the same way, and the `{error}` text of the WARN line and the disconnect event has that part taken out wherever it appears verbatim.

**Source**: `src/engine/input_rtsp.rs`

---

### HLS (`hls`)

| Severity | Message | Trigger |
|----------|---------|---------|
| warning | HLS segment upload failed: {error} | HTTP PUT fails for a segment |
| critical | HLS output failed: {error} | Output task exited with error |

**Source**: `src/engine/output_hls.rs`

---

### CMAF / CMAF-LL output (`cmaf`)

Lifecycle + origin-upload events for the CMAF / LL-CMAF output. **Most of
these carry no `details` at all** — those sites use `emit_flow`, whose body sets
`details: None` — so `details.error_code` is empty for them and an alarm rule
must match on category `cmaf` plus the message text until the emitters move to
`emit_flow_with_details`. The rows that name an `error_code` —
`codec_needs_encode`, `audio_codec_unpublishable`, `aac_channel_layout_missing`,
`aac_config_changed`, `cmaf_no_random_access`, `cmaf_random_access_found` and
the three clip-export rows at the bottom of the table — are the exception and do
carry it.

| Severity | Message | Trigger |
|----------|---------|---------|
| info | CMAF output '{id}' started (segment={n}s, manifests={list}) | Output task came up. |
| critical | CMAF output '{id}' error: {error} | The output task exited with an error. |
| critical | CMAF output '{id}': CENC init failed: {error} | The `encryption` block was configured but the CENC runtime would not initialise (bad `scheme`, `key` / `key_id` not 16 hex bytes, or a malformed `pssh_boxes` entry). Every one of those is already refused by `validate_cenc_block` in `src/config/validation.rs` at config load and on every manager push and REST write, so a config that reached the output cannot trip it — the row is a belt-and-braces guard on the same checks, not an operational failure mode. The output keeps running **unencrypted** — this event is the only signal. |
| warning | CMAF output '{id}': segment upload failed: {error} | HTTP PUT of a completed segment to the origin failed — including one that took longer than the segment ran and 30 s more, the deadline a finished segment's PUT has (32 s at a two-second segment; it was the client's 30 s whatever the segment's length, which a minute the open-segment cap closes needed twice its bitrate in uplink to meet). |
| warning | CMAF output '{id}': init upload failed: {error} | `init.mp4` PUT failed. **Latched** by `init_upload_failing` — one event per failing episode, not one per frame, because init is re-pushed continuously while the origin is unreachable. |
| warning | CMAF output '{id}': LL PUT failed: {error} | The low-latency chunked PUT returned an error on the segment's final response, or none came within 30 s of the segment's close (`no response within 30 s of the body's end`; the request is aborted). The request itself runs under a deadline of its own from the segment's open, 92 s (the longest a passthrough segment runs, and 30 s), where the client's 30 s cut every segment longer than that until edge#212. |
| warning | CMAF output '{id}': the origin closed an LL PUT (seg {n}) | The origin closed the low-latency chunked PUT before the segment's last chunk went. Latched with `LL PUT failed` (one event per failing episode); the next publish probes the origin again. |
| warning | CMAF output '{id}': LL chunk enqueue full (seg {n}) — aborting | The LL chunk queue to the origin filled. The in-flight segment is aborted and its samples discarded; the output waits for the next IDR to open a fresh one. |
| warning | CMAF output '{id}': LL mpd upload failed: {error} | Low-latency DASH manifest PUT failed. |
| warning | CMAF output '{id}': LL m3u8 upload failed: {error} | Low-latency HLS playlist PUT failed. |
| warning | CMAF output '{id}': m3u8 upload failed: {error} | Non-LL `manifest.m3u8` PUT failed. |
| warning | CMAF output '{id}': mpd upload failed: {error} | Non-LL `manifest.mpd` PUT failed. |
| warning | CMAF output '{id}': thumbnail capture failed ({error}); the scrub preview will be missing | The filmstrip/scrub thumbnail capture rejected the stream (e.g. no video). **Latched once per output** — a stream with no video yields nothing on every tick. |
| warning | CMAF output '{id}': the tracks changed across the restart — the DVR window is kept, and playback across the join is a discontinuity | The window restore read back rows published under a different init than this run builds (`#EXT-X-BILBYCAST-INIT` mismatch). This run publishes its init as a new generation (`init-{n}.mp4`) rather than over the object the restored rows decode against, so the history stays playable; the first own row carries `#EXT-X-DISCONTINUITY`. See `docs/cmaf.md`, Init generations. |
| warning | CMAF output '{id}': the source's {what} cannot be carried in CMAF (H.264 / HEVC and AAC only) without `{block}`; {nothing is published / its audio is dropped} | An MPEG-2 video source on an output with no `video_encode` ("nothing is published": the audio sheds for want of a video segment), or — edge 0.113.0+ — an MP2 / AC-3 / E-AC-3 / AAC-LATM audio source with no `audio_encode` (dropped silently before). **Once per output per essence.** Carries `error_code: "codec_needs_encode"`, `details.essence` (`video` / `audio`), `details.source_codec` (`"MPEG-2 video"`, `"AC-3 audio (stream_type 0x81)"`), `details.needs` (`video_encode` / `audio_encode`), `details.flow_id`. **Output-scoped** from edge 0.113.0 (`output_id` on the event, as RTMP); 0.112.0 raised it flow-scoped with `details.output_id` instead. Not raised for a source no decoder here can read (AC-4). With the block set the source is decoded and re-encoded. |
| warning | CMAF output '{id}': its audio track, PID 0x{pid}, is {codec} (stream_type 0x{nn}), which CMAF cannot carry or re-encode here ({what it carries}), and the program carries no audio track it can: the source's audio is not published | The audio track the output is on is AC-4 or Opus-in-TS (or, on a build without `media-codecs`, anything but AAC) — the RTMP row's conditions: pinned or not, it happens only when the program has no audio stream CMAF can publish, and the output is then on the program's first audio stream. Releases up to 0.116.0 took the first audio stream whatever its codec and published no audio without a word. **Once per episode** (re-armed once the output is on audio it can publish). Output-scoped, carrying `error_code: "audio_codec_unpublishable"`, `details.audio_pid`, `details.stream_type`, `details.source_codec`, `details.flow_id`. |
| warning | CMAF output '{id}': the source's AAC signals its channel layout in a program_config_element (channel_configuration 0) and no frame in {n} s has carried one; its audio is held back rather than published with a header no decoder can open | The RTMP row's conditions: a PCE-signalled AAC source (ISDB-T 1seg) with no frame carrying its PCE for 5 s of its audio. No audio track is built — its `esds` must carry the PCE — and a re-encode's decoder waits for it too. **Once per wait**, re-armed once a PCE arrives. Output-scoped, carrying `error_code: "aac_channel_layout_missing"`, `details.held_secs`, `details.flow_id`. Before edge#210 the track was built with the two-byte configuration (an init no player decodes), and a re-encode raised an `audio_encode` Warning on every frame. |
| warning | CMAF output '{id}': the source's AAC configuration changed ({from} -> {to}); the init still describes the first, so players may not decode the audio until the output is restarted | A passed-through AAC source's configuration (rate, channels, object type, layout; `AOT 2, 48000 Hz, 2 ch`) changed under a running output — a switch to another feed. The audio sample entry is committed with the track list at the first `init.mp4` and a new init generation opens only at a video IDR, so the frames keep going under the init that describes the first configuration, as they always did; a restart builds the track from the new one. **Once per change**, re-armed when the source comes back to the configuration the track describes. Output-scoped, carrying `error_code: "aac_config_changed"`, `details.from`, `details.to`, `details.flow_id`. Silent before edge#210. A re-encode (`audio_encode`) is not affected: its decoder is rebuilt for the new configuration and the track, the encoder's, stays valid. |
| warning | CMAF output '{id}': the source changed codec family to {codec}; restart the output to follow it | The video PID switched between H.264 and HEVC under a running output. The init's sample entry is committed with the track list and no playlist tag moves a browser between families, so the new samples are not published. **Once per output.** |
| warning | CMAF output '{id}': no segment can start after {n} s of video ({n} access units): {why}; nothing is published until a random-access point arrives — or, with the source's own segment open, CMAF output '{id}': the open segment has had no random-access point to close on for {n} s ({n} access units): {why}; it is closed at 60 s (or 48 MiB) and video is dropped from there until one arrives — or, with a segment open while a wait drops every access unit (the old source's after an input switch, or one a seam holds), CMAF output '{id}': the open segment cannot close after {n} s of video ({n} access units) with no random-access point: {why}; until one arrives the video is dropped: nothing is added to the open segment, and no part or segment is published until it is closed 60 s from its start — or, where that wait is a seam's alone, CMAF output '{id}': the open segment cannot close after {n} s of video ({n} access units) with no random-access point: {why}; the video is dropped, nothing added to the open segment and no part or segment published, until a random-access point past the media a seam left arrives — or an H.264 gradual-refresh recovery point past it, or the first picture past it once {n} s of the source's video has run since the seam — or until the segment is closed 60 s from its start | A passthrough output (no `video_encode`) has had video access units arriving for **max(10 s, 3 × `segment_duration_secs`)** without one the segmenter can start a segment on — an H.264 IDR, an H.264 intra picture carrying a recovery point with `recovery_frame_cnt` 0, or an HEVC IRAP. The wait runs from the last random-access point the segmenter took (one a seam's wait dropped, only because it did not yet lie past the media the seam left, ends a wait not yet reported as one taken does, but not a reported one: it starts no segment), or from the output's start, and counts the time over which access units arrived by the intake's arrival clock (read before any upload the access unit waits on), each step between two counted up to 1 s, so an input that stops sending for a while is not counted as video. A stream discontinuity (an input switch) starts it again when it began at a random-access point of the old source; one that did not, or that has been reported, carries on across a switch. `details.reason`: `no_parameter_sets` (no SPS / PPS the track can be built from, so not even `init.mp4` is published; or, after a stream discontinuity, the source's random-access points came without the parameter sets a decoder starts from, which have not all arrived since, so the wait for one drops them — the message counts them; it used to say the source had sent no IDR), `gradual_refresh_only` (the source's H.264 recovery points in the wait are all gradual decoding refresh — on P or B pictures, as an intra-refresh encoder sends them, or with a count above 0 — which no segment starts on), `no_random_access_point` (none of the above at all: intra pictures with no recovery point, P pictures only, or random-access points further apart than the threshold, which still publish segments as long as the GOP). `details.segment_open`: a segment is open that no random-access point has closed — the source's own after its last random-access point (an intra-refresh encoder caught at its one IDR), or one held while a wait drops every access unit (the old source's after an input switch, or one a seam holds) — rather than none having started. The source's own runs on, a low-latency output publishing its parts, until the **open-segment cap** closes and publishes it, at 60 s of it or 48 MiB, and the source's video is dropped from there until a random-access point opens the next segment, behind an `#EXT-X-DISCONTINUITY` (edge#212; the 60 s cap is past this threshold, 30 s at most, so this Warning comes first, but a source past about 13 Mbit/s — 40 Mbit/s at the 10 s threshold — reaches 48 MiB first: the segment is then closed and published, its video dropped until a random-access point, and the Warning that follows says no segment can start, with `segment_open` false — see `docs/cmaf.md`, A segment no random-access point closes). Before the cap it was held in memory, unpublished, for as long as the source ran, and a low-latency output listed its every part. While a wait drops every access unit — after an input switch, where since edge#212 nothing of the new source is published, nor added to the old source's segment, before its first random-access point (see `docs/cmaf.md`, After an input switch), or at a seam whose overlap reached media already released (`docs/cmaf.md`, Decode order) — the open segment grows no more and nothing is published, a low-latency output's parts included, and the message says so: the video is dropped. A seam's wait alone (not one an input switch or the cap armed) also ends on an H.264 gradual-refresh recovery point past the media the seam left, or on the first picture past it once the threshold's length of the source's video has run since the seam, and its message names those; it said "until one arrives", as of a switch's wait. The cap closes that segment 60 s from its start, its last picture held to there, and the random-access point that ends the wait then opens the next segment behind an `#EXT-X-DISCONTINUITY`; it used to stay open, unpublished, for as long as the wait ran. **Once per wait.** After a reported wait has ended, no other is reported until a discontinuity, or until the source has shown five minutes of video in waits that each ended within the threshold (a wait past it meanwhile, reported or not, starts the five minutes again), so a source whose random-access points are a little further apart than the threshold raises it once, while one that recovers and later loses random access (an encoder switched to periodic intra refresh under the same connection and PMT) raises it again. Output-scoped, carrying `error_code: "cmaf_no_random_access"`, `details.reason`, `details.segment_open`, `details.waited_secs`, `details.access_units`, `details.gradual_refresh_points`, `details.flow_id`. Up to edge#212 an H.264 source with no IDR published `init.mp4` and no segment, ever, without a word; one whose recovery points have a count of 0 (IDR-less DVB) now starts segments on them. See `docs/cmaf.md`, Random-access points. |
| info | CMAF output '{id}': a random-access point arrived after {n} s; segments start from it | The random-access point that ended a wait `cmaf_no_random_access` reported — one the segmenter took, not one a seam's wait dropped; raised only after that warning. Output-scoped, carrying `error_code: "cmaf_random_access_found"`, `details.waited_secs` (the wait's video time, counted as for the warning), `details.flow_id`. |
| warning | CMAF output '{id}': the source's parameter sets changed ({w}x{h} -> {w}x{h}, {n} SPS / {n} PPS); cutting the open segment and publishing a new init so what is written stays decodable | Log only (no event). At a random-access point (an IDR, an HEVC IRAP, or an H.264 recovery point of count 0), the parameter sets the source has sent by then include one the track does not hold — a new id, or an id whose bytes changed (an encoder swap upstream, a source switch, or an id the source first sent between random-access points, which the table keeps for the next one); an id merely left out is not a change. A new init generation opens; see `docs/cmaf.md`, Init generations. |
| warning | CMAF output: the open segment had no random-access point to close on and reached the cap (60 s or 48 MiB); it was closed and published, and the source's video is dropped until its next random-access point, which opens the next segment after the gap | Log only (no event; `cmaf_no_random_access` above has said why). A passthrough segment no random-access point closed reached the open-segment cap and was closed at the first picture presenting after every picture in it (or, finding none, 2 s or 8 MiB further on, at whatever picture is there), and published at its length. Every access unit from that picture on is dropped until a random-access point, which opens the next segment — its leading pictures dropped, its audio from its first picture on — behind an `#EXT-X-DISCONTINUITY`. A segment held open while a wait for a random-access point drops what comes (the old source's, after an input switch) is closed the same way 60 s from its start, at the first access unit dropped past that, its last picture held to there. At most once a minute per output; the line's `capped_segments` counts every one. A random-access point the next GOP, if it is like the last, would take past 48 MiB cuts the segment there, short of the target, so a source with random-access points reaches the byte cap only with a GOP bigger than that. See `docs/cmaf.md`, A segment no random-access point closes. |
| info | CMAF output: the source's video restarted below its old timeline; the open segment, if any, was closed where its pictures end, and the next segment opens on a random-access point of the new timeline, after a gap | Log only (no event). A video access unit stamped 3 s or more behind the last decode time the segmenter placed (edge#212). The open segment is closed where its own pictures end, its last running a frame, and published (a low-latency output finishes its PUT); the old timeline is forgotten, so the new one's frame and seams are judged on its own stamps. A restart on a random-access point opens the next segment there; on any other picture the source's video is dropped until one, and the segment it opens follows a gap, its row behind an `#EXT-X-DISCONTINUITY` (a second log line, `a random-access point arrived after the source's video restarted below its old timeline`, counts what was dropped). A restart before any segment opened closes nothing and leaves no gap. On a muxed output the closed segment carries its audio to its end; audio landing a second or more behind what is buffered then shows the audio restarted too, the old timeline's audio still buffered (late arrivals included) is dropped, and the segment after the restart carries the restarted audio from its first picture — audio that carries on instead is kept (restarted audio a mux sends ahead of the restart's picture, and on an `audio_encode` output a restart 3–4 s back, still lose their first moments). The output's timeline takes a video step back of more than its own 1 s window behind the pictures before it — those placed without a timestamp included — as a jump and carries on across it, so this comes only where the segmenter placed such pictures two seconds or more past where the timeline did (its frame forgotten at a stream discontinuity's end, or low-latency parts; see `docs/cmaf.md`, Decode order). At most once a minute per output; the line's `restarts` counts every one, `closed` says whether a segment was closed, `step_ms` how far back. Until edge#212 the restarted picture went into the open segment behind the last, closing it 0 s long, and the next segment's `tfdt` stepped back with no tag. See `docs/cmaf.md`, Decode order. |
| warning | CMAF output '{id}': shed {n} ms of buffered audio — the video track has closed no segment for longer than the open-segment cap (no video, or video dropped until a random-access point after the cap), so there is no fragment to carry it | Log only. A muxed output's audio waits for the video segment it goes into; past the open-segment cap and a segment more (64 s at a 2 s target) of it, none is coming, and it is shed. Until edge#212 this came at four segments (8 s at a 2 s target), which shed most of a long GOP's audio before its segment closed, and on video-only outputs (low latency, encryption), which buffer no audio since. |
| warning | CMAF output '{id}': LL seg {n} did not reach the origin and is not advertised | Log only. The low-latency segment's chunked PUT failed or carried nothing, so its row is withheld rather than advertising a hole. The `LL PUT failed` event above fires once per failure episode, not per segment. |
| warning | Clip export blocked on flow '{flow}': the origin's clip queue cannot be read, so no marked clip will be cut | `GET {origin}/clips` is failing for a reason that is not "this origin does not serve clips". **Latched** per failure spell. Carries `error_code: "clip_export_blocked"`, `details.origin`, `details.error`. It matters because an exporter locked out of its own queue can never mark a clip *failed* either — only the edge writes that terminal state — so the viewer's page reads "being cut" indefinitely for clips that are never coming. |
| warning | Clip export unsupported on flow '{flow}': the origin does not serve a clip queue, so no marked clip will be cut | `GET {origin}/clips` answered 400 / 404 / 405 six polls in a row — a relay that predates clip export, an S3-style store, a CDN ingest. Raised once; the poller then asks every five minutes instead of every five seconds, so a relay upgraded mid-session is picked up without a flow restart. Carries `error_code: "clip_export_unsupported"`, `details.origin`, `details.error`, `details.consecutive`. A 403 is deliberately **not** in that set: on the bilbycast relay it is a rejected bearer, which raises `clip_export_blocked` instead and keeps polling. |
| warning | Clip '{name}' on flow '{flow}' could not be cut: {error} | A clip was given up on, either because the failure was settled or after `MAX_ATTEMPTS`. Carries `error_code: "clip_export_failed"`, `details.clip`, `details.attempts`, `details.error`. The viewer learns this from the relay's record; this is the only place an *operator* does, because the manager has no clip surface. |

**Source**: `src/engine/cmaf/mod.rs`, `src/engine/cmaf/thumbnails.rs`,
`src/engine/cmaf/clips.rs`.

---

### WebRTC (`webrtc`)

| Severity | Message | Trigger |
|----------|---------|---------|
| info | WHIP publisher connected | ICE+DTLS complete on WHIP server input |
| info | WHIP publisher disconnected | Publisher left |
| info | WHEP connected | WHEP client input connected to remote |
| info | WHEP disconnected | WHEP client input disconnected. It pulls again after its backoff: 1 s after a session that lasted 10 s, doubling to 30 s across sessions that ended sooner and handshakes that failed. Until 2026-10 it pulled again at once, so a server that accepted each pull and closed it (DTLS `close_notify`) was POSTed to back to back, this event and `WHEP connected` raised each time |
| info | WHEP viewer connected | New WHEP viewer joined an output |
| info | WHEP viewer disconnected | WHEP viewer left an output: a `DELETE`, or its DTLS close (`close_notify`, which a browser's `pc.close()` sends) — at once — or, when it simply vanished (a closed tab, a lost network), once ICE had not heard from it for 15 s and a 15 s grace had run (about 30 s; ICE checks resuming within the grace keep it, and nothing is sent to it while ICE is down, though its audio and video go on being encoded so it is sent both on one clock if it comes back). Until 2026-10 one that left without a `DELETE` was kept, and sent the stream, until the flow stopped. Also raised for a viewer `DELETE`d during setup; one whose setup fails or runs out of time raises `webrtc_setup_timeout` instead |
| info | WHIP session established | WHIP client output completed ICE+DTLS to the remote endpoint |
| info | WHIP client disconnected | WHIP client output lost its established session: the endpoint closed it (DTLS `close_notify`), or the output's own ICE agent gave the endpoint up. That agent is a full one: it does so once its consent checks have gone unanswered, about 24 s after the last answered one (measured against a killed endpoint), and the session ends there, with no grace — an ICE-Lite endpoint (the relay, an edge's WHIP input) has pruned the pair by then and never re-creates it. The output publishes again after its backoff: 1 s after a session that lasted 10 s, doubling to 30 s across sessions that ended sooner. Until 2026-10 an endpoint's close went unnoticed, and nothing was published again until the flow restarted |
| warning | WHIP signaling failed: {error} | WHIP output SDP POST returned non-201 or the connect failed (e.g. TCP to the endpoint filtered); {error} carries the HTTP status + body from `whip_post`, or the connect error |
| warning | WHEP signaling failed: {error} | WHEP client input SDP POST returned non-201 or the connect failed; {error} carries the HTTP status + body, or the connect error |
| warning | WHEP server's answer accepted no H.264 video and no Opus audio, the only media this input takes / WHEP server's answer could not be applied: {error} | The WHEP client input's server answered its offer (H.264 video, and Opus audio unless `video_only`) with something it cannot use. `details.reason` says what: `no_h264_or_opus` — the answer accepted neither track (a server answering with codecs the offer did not carry, VP8 or G.711, say), so the input does not connect over it; `not_applied` — the answer does not parse, or the WebRTC stack refuses it (an answer refusing both m-lines on port 0, say), with the stack's error in `details.error` and the message; for an answer that does not parse they say only that it is not valid SDP, and the parser's own error, several lines naming a heap address of the edge process, goes to the edge's log. The pull's resource is released (`DELETE` to the answer's `Location`) and the input pulls again after its backoff (1 s, doubling to 30 s). **Once per episode**: not raised again for the same reason until a pull connects, though the input asks every backoff. Before these existed a pull whose answer accepted neither track connected and published nothing, its flow sending NULL keepalives for as long as the session lasted, and an answer the stack refused was a log line only; a str0m panic on the answer raises `webrtc_negotiation_panic` instead. An answer that accepts one of the two tracks is pulled from, and laid out from what the server sends (see [configuration-guide.md](configuration-guide.md#whep-input)). Flow-scoped. Details: `{ error_code: "whep_answer_unusable", reason, error }` (`error` set on `not_applied` only). |
| warning | WebRTC session failed: {error} | ICE failure, DTLS error, or session creation error |
| warning | WebRTC session creation failed: {error} | Output session could not be created |
| warning | WebRTC negotiation with {peer} failed: str0m panicked during {step}: {panic} | The str0m WebRTC stack panicked while negotiating one peer — `{peer}` is `WHEP viewer` (WHEP output), `WHIP publisher` (WHIP input), `WHIP endpoint` (WHIP output) or `WHEP server` (WHEP input); `{step}` is `SDP offer`, `SDP offer creation` or `SDP answer`. The panic is caught: only that peer fails (its WHIP / WHEP request gets an error — on the edge's own endpoints 400 with a text reason since 2026-10, a bare 500 before; a client mode backs off and retries), and the input or output keeps serving every other peer. Each one is a str0m defect worth reporting with the peer's SDP (for an `SDP offer` panic the edge logs the offer at `info` just before). Flow-scoped. A malformed SDP is the peer's error, not str0m's, and raises nothing (a log line only), as before. **Defence in depth since str0m 0.26**: no panic a peer's SDP reaches is known. The two that fired before are gone — two local entries claiming one remote payload type ("Pt locked multiple times") is now a str0m warning in the log, and an offer whose one RTX payload type repairs two H.264 ones is refused by str0m's SDP parser: the peer gets the 400 `WHEP offer refused: SDP parse error: the offer is not valid SDP` (a WHEP input's answer, `whep_answer_unusable`), and the edge's log has str0m's reason, `PT 103 has conflicting apt values 102 and 104 for mid: 0`. Neither raises this event. Details: `{ error_code: "webrtc_negotiation_panic", peer, step, panic }`. |
| warning | WebRTC output '{id}': the {peer} accepted no H.264 video{; it is sent audio only / , and no audio this output sends; refused / , and this output has no Opus to send it (no audio_encode, and the source's audio is not Opus); refused / , and this output has not yet read the source's PMT to know whether its audio is Opus (no audio_encode); refused / , and its video m-line leads the offer's BUNDLE group, which an answer may not reject; refused / ; retrying in {n} s} | A peer accepted no H.264 — the one video codec a WebRTC output sends — settled when the answer is made, never after it (since 2026-10). `{peer}` is `WHEP viewer` or `WHIP endpoint`; `details.outcome` says what became of it. **`audio_only`**: a WHEP viewer that offered Opus (a browser without H.264) is admitted and sent the audio alone — when the output has Opus to send (an `audio_encode`, or an Opus-in-TS source passed through) and the viewer's audio m-line leads its offer's BUNDLE group. **`refused`**: the WHEP viewer gets HTTP 400 and no session; `details.reason` says why — `nothing_to_send` (no Opus offered either, or a `video_only` output), `no_opus_to_send` (no `audio_encode`, and the source's audio is not Opus — such a viewer was admitted and sent nothing until the reason existed), `source_audio_unknown` (no `audio_encode`, and the output has not yet read the source's PMT — at output start, after a flow restart, while the source is not flowing — so it cannot tell whether the audio is Opus; the 400 says to retry, and the same offer is admitted once the PMT says Opus; such a viewer was refused `no_opus_to_send`, the Warning saying the source's audio was not Opus), or `video_is_bundle_tag` (its video m-line comes first, the offer's BUNDLE tag, which an answer may not reject — RFC 8843 §7.3.3; Chrome refuses such an answer, and browsers order video first, so a viewer got a 201 it could not apply). **`retrying`**: the WHIP endpoint's answer accepted no H.264, so the output deletes the session's resource (`DELETE` to the answer's `Location`) and publishes again after `details.retry_secs`, doubling from 1 s to 30 s. Until 2026-10 the viewer got a 201 and then nothing at all, and the WHIP output connected over the audio alone and started over at once, endlessly, never deleting the resource — neither raised anything. Once per viewer; once per WHIP attempt. **Output-scoped**, with the flow in `details.flow_id`. Details: `{ error_code: "webrtc_no_h264", peer, outcome, reason, retry_secs, flow_id }` (`reason` set on `refused` only). |
| warning | WHIP publisher did not connect within {n} s of its answer; waiting for the next publisher | A WHIP publisher whose offer the WHIP input answered did not complete ICE + DTLS within 15 s (`details.timeout_secs`) — no STUN check reached the input at all, or DTLS never finished. The input serves one publisher at a time, so it lets this one go and answers the next POST; until 2026-10 it waited on such a publisher for good, and every later publisher's POST hung unanswered until the flow restarted. Likely causes: UDP blocked between the publisher and the candidate the edge advertised (set `public_ip` / `bind_addr`, open the port), a DTLS handshake that stalls, or a publisher that abandoned the session. Flow-scoped. Details: `{ error_code: "webrtc_setup_timeout", peer, timeout_secs }`. |
| warning | WHEP viewer did not connect within {n} s of its answer; its session is closed / WHEP viewer did not connect: {ICE failed / its session failed} {n} s after its answer; its session is closed | A WHEP viewer whose offer the WHEP output answered did not complete ICE + DTLS — within 15–30 s: an offer POSTed and abandoned, UDP blocked between the viewer and the candidate the edge advertised, or an answer its browser could not apply. `details.reason` says how it ended: `deadline` — 30 s passed (`details.timeout_secs`), as for an offer with no candidate the output can pair with (mDNS only); `ice_failed` — ICE gave up on the candidates the offer carried (an IP host, srflx or relay one: any player with a STUN or TURN server), 15 s after its answer, when no check came; `session_failed` — the session failed otherwise before connecting. Its session — task and UDP socket — is closed; until 2026-10 it was held until the flow stopped, and until the `reason` existed a setup that ICE ended raised only an Info `WHEP viewer disconnected`. Other viewers are unaffected. Flow-scoped, with the output in `details.output_id`. Details: `{ error_code: "webrtc_setup_timeout", peer: "WHEP viewer", reason, timeout_secs, output_id }`. |
| warning | WebRTC output '{id}': the source's {what} cannot be carried over WebRTC ({H.264 / Opus} only) without {`video_encode` (or `webrtc_compatible`) / `audio_encode`}; its {video / audio} is dropped | Video: an MPEG-2 source — or, edge 0.113.0+, an HEVC one — on an output with no `video_encode` (`webrtc_compatible` supplies one). Audio, edge 0.113.0+: a source the Opus re-encode can decode — AAC-LC (ADTS), MP2, AC-3, E-AC-3, AAC-LATM — on a session that negotiated audio (not `video_only`) with no `audio_encode`. **Once per session per essence** (a WHEP viewer, or one WHIP connection). Carries `error_code: "codec_needs_encode"`, `details.essence`, `details.source_codec` (`"MPEG-2 video"`, `"HEVC video"`, `"AAC audio"`, `"AC-3 audio (stream_type 0x81)"`), `details.needs`, `details.flow_id`. **Output-scoped** from edge 0.113.0 (`output_id` on the event, as RTMP); 0.112.0 raised the MPEG-2 case flow-scoped with `details.output_id`. Never raised for Opus-in-TS — it passes through (since 2026-10; see `opus_layout_unsupported` below for the layouts that cannot) — nor for AC-4 or another codec no decoder here reads, which `audio_encode` could not help. With the block set the source is decoded and re-encoded. |
| warning | WebRTC output '{id}': the source's {layout} is a multistream Opus layout WebRTC does not carry (one mono or stereo Opus stream only); its audio is dropped | An Opus-in-TS source whose PMT signals a layout an RTP Opus track cannot carry: the Opus extension descriptor's `channel_config_code` is 0 (dual mono), 3–8 (that many channels) or another multistream code — anything but 1 or 2. Raised with or without `audio_encode`: the Opus decoder here takes a single stream (a multistream needs a channel mapping it is not given), so the re-encode cannot help either. A source that signals no layout is passed through as one stream. **Once per session** (a WHEP viewer, or one WHIP connection), output-scoped. Carries `error_code: "opus_layout_unsupported"`, `details.channel_config_code`, `details.flow_id`. `{layout}` reads `dual-mono Opus`, `6-channel Opus`, or `Opus with channel_config_code 0x82`. Edge builds before 2026-10 dropped every Opus-in-TS source instead, with a flow-scoped Warning `Opus-in-TS passthrough is not yet wired on WHEP output — dropping audio frames` raised once per process (not per output, and never on WHIP). |
| warning | WebRTC output '{id}': its audio track, PID 0x{pid}, is {codec} (stream_type 0x{nn}), which WebRTC cannot carry or re-encode here ({what it carries}), and the program carries no audio track it can: the source's audio is not published | The audio track the output is on is in a codec WebRTC can neither carry nor re-encode: AC-4, which nothing here decodes, or, on a build without `media-codecs`, anything but Opus and AAC (MP2 / AC-3 / E-AC-3 / AAC-LATM, which only libavcodec decodes). Pinned or not, that happens only when the program has no audio stream WebRTC can publish (Opus, passed through or re-encoded; AAC and, on a `media-codecs` build, MP2 / AC-3 / E-AC-3 / AAC-LATM, re-encoded through `audio_encode`), and the output is then on the program's first audio stream. Releases up to 0.116.0 took the first audio stream whatever its codec and published no audio without a word, and under `silent_fallback` the AC-4 frames held the silence off, so not even silence went out; it does now. **Once for the output** — not per WHEP viewer or WHIP connection — and once per episode. Not raised on a `video_only` output, which sends no audio anyway. Output-scoped, carrying `error_code: "audio_codec_unpublishable"`, `details.audio_pid`, `details.stream_type`, `details.source_codec`, `details.flow_id`. |
| warning | WebRTC output '{id}': the source's AAC signals its channel layout in a program_config_element (channel_configuration 0) and no frame in {n} s has carried one; its audio is held back rather than published with a header no decoder can open | The RTMP row's conditions, on an `audio_encode` Opus re-encode: a PCE-signalled AAC source (ISDB-T 1seg) with no frame carrying its PCE for 5 s of its audio, so no decoder can be built and its audio is held back. **Once for the output** — each WHEP viewer or WHIP connection counts its own wait, the output says it once — re-armed once a PCE arrives. Before edge#210 such a source was refused with a log line. Output-scoped, carrying `error_code: "aac_channel_layout_missing"`, `details.held_secs`, `details.flow_id`. |

**Source**: `src/engine/input_webrtc.rs`, `src/engine/output_webrtc.rs`

---

### Audio Encoder (`audio_encode`)

ffmpeg-sidecar audio encoder lifecycle for the Phase B compressed-audio
egress on RTMP, HLS, and WebRTC outputs. Emitted by the per-output
build helpers (`output_rtmp::build_encoder_state`,
`output_hls::hls_output_loop` startup gate,
`output_webrtc::build_webrtc_encoder_state`) and the long-running
encoder supervisor (`engine::audio_encode::supervisor_loop`).

| Severity | Message | Trigger |
|----------|---------|---------|
| info | audio encoder started: output '{id}' codec={codec} {N} kbps | First successful ffmpeg spawn for an RTMP/WebRTC output, or HLS startup with `audio_encode` set. Details payload: `{ output_id, codec, bitrate_kbps, sample_rate, channels }` |
| warning | audio encoder restarted: output '{id}' restart {N}/{max} | Supervisor restarted ffmpeg after a crash. Details payload: `{ output_id, restart_count, max_restarts }` |
| warning | HLS output '{id}': segment {n} remux failed: {error} | Per-segment ffmpeg fork failed on a single HLS segment. The next segment may succeed |
| critical | audio encoder failed: output '{id}' exhausted {N} restarts in {S} s | Supervisor gave up after MAX_RESTARTS in RESTART_WINDOW |
| critical | RTMP/HLS/WebRTC output '{id}': audio_encode requires ffmpeg in PATH but it is not installed | ffmpeg missing at lazy-build time |
| critical | output '{id}': audio_encode requires AAC-LC input ... got profile={p} | The source's ADTS profile is not AAC-LC (AAC-Main, SSR, LTP). An HE-AAC source carries the LC profile in ADTS, SBR / PS signalled implicitly, and is decoded, as are multichannel and PCE-signalled ones |
| warning | WebRTC output '{id}': audio_encode cannot decode the source: {what}; audio will be dropped | The WebRTC Opus re-encode refuses the AAC source: a reserved sampling-frequency index, or a configuration its decoder will not open. Log lines only before edge#210, as were a PCE-signalled source and one wider than stereo, which it now decodes (from the program_config_element; mixed down to stereo). RTMP no longer refuses a source wider than stereo either. Flow-scoped, no `details`. |
| critical | output '{id}': audio_encode is set but the flow input cannot carry TS audio (PCM-only source) | `compressed_audio_input` is false (e.g. ST 2110-30, `rtp_audio` input) |
| critical | output '{id}': audio_encode encoder spawn failed: {error} | `AudioEncoder::spawn` failed for any other reason (codec rejected by ffmpeg, etc.) |
| info | TS audio encoder started: output '{id}' | In-process TsAudioReplacer created for SRT/RIST/RTP/UDP outputs. `output_id` set on event. Details: `{ codec }` |
| critical | TS audio encoder failed: output '{id}': {error} | TsAudioReplacer construction rejected. `output_id` set on event. Details: `{ error }` |

**Source**: `src/engine/audio_encode.rs`, `src/engine/output_rtmp.rs`,
`src/engine/output_hls.rs`, `src/engine/output_webrtc.rs`,
`src/engine/output_srt.rs`, `src/engine/output_rist.rs`,
`src/engine/output_rtp.rs`, `src/engine/output_udp.rs`.

---

### PID bus / Flow Assembly (`flow`)

Critical events emitted by `build_assembly_plan()` at flow bring-up and by `FlowRuntime::replace_assembly()` on runtime hot-swap when an `assembly` block fails to resolve. Every event carries a structured `details` block — at minimum `{ "error_code": "..." }`, usually plus `input_id`, `input_type`, `program_number`, etc. The manager UI matches on `error_code` to highlight the offending form field without parsing the error string.

| `error_code` | When | Typical `details` | Notes |
|---|---|---|---|
| `pid_bus_spts_input_needs_audio_encode` | Flow bring-up: a referenced input could produce TS via input-level `audio_encode` but isn't configured. | `{ input_id, input_type }` | Set `audio_encode.codec = "aac_lc"` (or HE-AAC / s302m) on the input. ST 2110-31 must use `s302m`. |
| `pid_bus_audio_encode_codec_not_supported_on_input` | Flow bring-up: `audio_encode.codec` validates but has no Phase 6.5 runtime path (today: `mp2`, `ac3`). | `{ input_id, input_type }` | First-light codecs: `aac_lc`, `he_aac_v1`, `he_aac_v2`, `s302m`. `mp2` / `ac3` deferred. |
| `pid_bus_spts_non_ts_input` | Flow bring-up: referenced input has no current path to TS (ST 2110-40 ANC, or a non-TS input without an `audio_encode` escape hatch). | `{ input_id, input_type }` | ST 2110-40 ANC-to-TS wrapping is deferred. |
| `pid_bus_no_program` | Flow bring-up: `assembly.kind = spts/mpts` but `programs` is empty. | `{}` | Should not normally reach runtime — config validation catches this earlier. |
| `pid_bus_essence_kind_not_implemented` | Flow bring-up: `SlotSource::Essence` with a `kind` the resolver can't yet satisfy. | `{ input_id, kind }` | First-light supports `video` and `audio`; `subtitle` / `data` under development. |
| `pid_bus_essence_no_catalogue` | Flow bring-up: Essence slot but the named input has no PSI catalogue yet (non-TS input or ingress not warm). | `{ input_id }` | Switch to a `SlotSource::Pid` slot, or wait for PSI; re-try with `UpdateFlowAssembly`. |
| `pid_bus_essence_no_match` | Flow bring-up: Essence slot of kind X, but no matching ES found in the input's PMT. | `{ input_id, kind }` | Check the input's live PSI catalogue in the manager UI. |
| `pid_bus_spts_stream_type_mismatch` | Flow bring-up: a slot's `stream_type` is not the one its input's `audio_encode` codec is published as (a PCM / AES3 input; every leg of a Switch slot is checked). | `{ program_number, out_pid, input_id, declared_stream_type, expected_stream_type }` | Fatal: the flow does not start. Match the slot's `stream_type` to the input's codec. Not the runtime `pid_bus_stream_type_mismatch` below, which is a Warning. |
| `pid_bus_hitless_leg_not_pid` | Flow bring-up: a `SlotSource::Hitless` leg is neither `Pid` nor `Essence`. | `{ program_number, leg: "primary"/"backup" }` | Nested Hitless is rejected at config-save time; this fires only if a follow-up variant slips past validation. |
| `hitless_seq_aware_leg_unsequenced` | A leg of a `seq_aware` Hitless slot reaches the PID bus without the upstream sequence number the merge runs on: not an `rtp` / `rist` input, or one an ingress transcode (`audio_encode` / `video_encode`), `program_number`, `pid_overrides`, `pid_map` or muxer-mode clock regeneration (an input of a flow with no `assembly`, without `passthrough_clock: true`) rewrites. Three places: **config-save / hot swap** — refused (the message carries the code; `command_ack.error_code` on the WS `create_flow`, `update_flow`, `create_input`, `update_input`, `add_input` and `update_flow_assembly`; an input create — `POST /api/v1/inputs` too — is judged because a flow can be created naming a leg not yet defined). A flow create / update is judged on every flow's slots, since a leg's owning flow decides whether its clock is regenerated — a host flow that drops its `assembly`, or a passthrough flow that takes a leg input on, unsequences another flow's leg — but each targeted edit only over the legs it involves: an input edit or `add_input` the legs on that input, a flow edit its own slots' legs and any leg on an input it owns; **whole config** — the load, `POST /api/v1/config/reload`, `PUT /api/v1/config` and the WS `update_config` — Warning, category `config`: the slot was switched to `primary_preference` (its `reorder_window` and `path_differential_ms` dropped) rather than the config refused whole, or the boot failed — so a reload, or a manager replaying the config it cached before the upgrade, is applied; the load and the reload write the repair back to `config.json` at once; **runtime** — Warning, category `flow`, once per merger, should such a leg reach a seq-aware merger anyway: the merger falls back to primary preference for the rest of its life — it forwards the primary, fails over to the backup after `stall_ms` without it (default 200) and returns, merging nothing — and the flow's `health_reasons` carry a Warning `hitless_seq_aware_leg_unsequenced`, the slot listed in `assembly_health.unsequenced_hitless_slots`, for as long as that merger runs (it used to forward an unsequenced primary alone and drop the backup for good, so the slot went dark with the primary, and never fail over to an unsequenced backup). Before the refusal such a slot never merged: an unsequenced primary went out beside the merged backup, every packet twice. | whole config: `{ error_code, program_number, out_pid, leg, input_id, repaired_to: "primary_preference" }`; runtime: `{ error_code, slot, leg, input_id, source_pid, fallback: "primary_preference", stall_ms }` | Give the slot legs that carry a sequence number, or use `mode: "primary_preference"`. |
| `pid_bus_psi_too_large` | An assembly whose PAT or a PMT would not fit the one TS packet the assembler sends each in: more than **42 programs** (`MAX_ASSEMBLED_PROGRAMS`), or more than **33 streams** in a program (`MAX_STREAMS_PER_PROGRAM`). **Refused before anything is saved or started** — `POST /api/v1/flows` and `PUT /api/v1/flows/{id}/assembly` (400, the code in the message), WS `create_flow` and `update_flow_assembly` (`command_ack.error_code`); `PUT /api/v1/flows/{id}`, WS `update_flow`, `PUT /api/v1/config` and WS `update_config` (the same way) refuse one the edit adds or changes and take a flow they hold unchanged, so it can be renamed or disabled without being fixed first. **Flow bring-up** — Critical, category `flow`, flow-scoped: a `config.json` that already holds such a flow still loads and the node starts; that flow alone is not started (boot, `start_flow`, `restart_flow`), every other flow starts. Up to 0.118.0 every route took it, and the assembler's thread panicked writing past the packet: the flow showed as running and sent nothing. | `{ error_code, programs, max_programs }` or `{ error_code, program_number, streams, max_streams }` | Split the programs across two flows, or the streams of the program across two programs. A descriptor a stream carries from its source is kept only while its PMT fits in the packet. |
| `pid_bus_mpts_pcr_source_required` | Flow bring-up: MPTS program has no effective PCR (neither program-level `pcr_source` nor flow-level fallback). | `{ program_number }` | Config validation also catches this — runtime check is a belt-and-braces guard. |
| `pid_bus_pcr_source_unresolved` | Flow bring-up: configured `pcr_source` `(input_id, pid)` doesn't hit any slot in its program (or in an Essence-slot's input). Any leg of a Switch slot counts, whichever it starts on. | `{ input_id, pid, program_number }` | Make sure the PCR PID is one of the PIDs you're carrying into the program. |
| `pid_bus_switch_empty_legs` | Config-save: a `SlotSource::Switch` has zero legs. | `{}` | A switch slot needs at least one leg. Add the input(s) to switch between. |
| `pid_bus_switch_too_many_legs` | Config-save: a `SlotSource::Switch` has more than 64 legs. | `{}` | Cap is 64 — split into multiple switch slots if you genuinely need more. |
| `pid_bus_switch_duplicate_leg` | Config-save: two legs in the same Switch slot share the same identity (`(input_id, source_pid)` for `pid` legs, `(input_id, kind)` for `essence` legs). | `{}` | Each leg must be unique within a slot. |
| `pid_bus_switch_initial_leg_unknown` | Config-save: `initial_input_id` doesn't match any leg's `input_id`. | `{}` | Pick "Initially active" on one of the leg rows in the Advanced editor. |
| `pid_bus_switch_legs_kind_mismatch` | Config-save: every leg of a Switch slot is `essence`-typed, but they don't all agree on `kind`. | `{}` | All Essence legs in the same Switch slot must declare the same essence kind. |
| `pid_bus_switch_nested_in_hitless` | Config-save: a `SlotSource::Switch` appears as a leg of a `SlotSource::Hitless`. | `{}` | Switch-in-Hitless is rejected by design. Use either the Hitless variant (auto-failover) or a Switch slot (operator-driven), not both nested. Switch-in-Switch is type-system impossible. |
| `pid_bus_switch_codec_mismatch` | Reserved — runtime-only check for a future follow-up that cross-checks the active leg's resolved `stream_type` against the slot's declared `stream_type` on every flip. **Not emitted today.** | `{ slot_path, expected_stream_type, actual_stream_type, leg_input_id }` | Today: rely on `pid_bus_spts_stream_type_mismatch`, at flow bring-up and on a hot swap, for legs on a PCM / AES3 input. Future: the Take ack will lift this code so the manager UI can flash the offending preset. |
| `pid_bus_switch_no_match` / `pid_bus_switch_no_catalogue` | Reserved — runtime-only Essence-leg resolution failure on a Switch slot, mirroring the existing `pid_bus_essence_*` codes. **Not emitted today** (the existing `pid_bus_essence_*` codes fire instead during initial resolution at flow bring-up). | `{ input_id, kind }` | Reserved for a future per-flip runtime resolver. Today, an Essence leg that fails to resolve fires `pid_bus_essence_no_match` / `pid_bus_essence_no_catalogue` at flow bring-up. |
| `pid_bus_switch_splice_budget_out_of_range` | Config-save: `SlotSource::Switch.splice_budget_ms` is outside the accepted `20..=5000` ms range. | `{}` | Pick a budget between 20 ms and 5 s; omit the field to use the default (200 ms for audio). |
| `pes_splice_completed` | Info, **PES Switch Phase 4**. PES-aligned splice committed. Audio (`kind: "audio"`, default since edge 0.64.0) commits on B's first PUSI=1 PES with `pts ≥ last_a_pts + audio_frame_duration`; video (`kind: "video"`, edge 0.66.0) additionally requires an IDR NAL in the same PES (H.264 type 5, HEVC IRAP 16..=21). Active leg has been flipped, PMT bumped (v+1 mod 32), DI=1 armed on next PCR, fresh PSI pushed. Receiver should see a glitchless cut. | `{ kind?, program_number, out_pid, to_input_id, first_b_pts }` (the `kind` field is only present on video splices for backwards compatibility with manager UIs that pre-date the video MVP) | Operator-visible confirmation that the PES-aligned path actually fired. Without this event the operator can't tell whether the splice mode is having any effect. |
| `pes_splice_timeout` | Warning, **PES Switch Phase 4**. PES-aligned splice budget expired without B producing an aligned PES — runtime fell back to today's `pmt_bump` path (immediate flip + PMT v+1 + DI=1). Audio (`kind: "audio"`) and video (`kind: "video"`) both surface here; video timeouts usually indicate B's GoP exceeds the configured `splice_budget_ms` (default 2000 ms — longer than the audio default because the next IDR may be 1–2 s away). | `{ kind, program_number, out_pid, to_input_id }` | Usually means B's stream rate is much slower than expected, B isn't producing PUSI=1 in time, or (video only) B's next IDR didn't land inside the budget. Bump `splice_budget_ms` if expected; otherwise inspect B's ingress for buffer/jitter / GoP-length issues. |
| `pes_splice_codec_param_mismatch` | Warning, **PES Switch Phase 4**. PES-aligned splice arrived at the right boundary but B's codec parameters differ from A's; the runtime refused the PES-aligned commit and fell back to today's `pmt_bump` path (flip + PMT v+1 + DI=1) so receivers re-initialise the decoder cleanly on the new params. The `kind` field tells the two families apart — `"audio"` for AAC `AudioSpecificConfig` differences (profile / sample_rate / channel_config; coverage extended to LATM in edge 0.67.0); `"video"` for SPS-derived differences on H.264 / HEVC slots (profile_idc / level_idc / chroma_format / bit-depth / width / height). | Audio: `{ kind: "audio", program_number, out_pid, to_input_id, a_aac_params: {profile, sample_rate_idx, sample_rate_hz, channel_config}, b_aac_params: {...} }` (kind field is the audio-MVP shape and is omitted in pre-0.67.0 events for backwards compat). Video: `{ kind: "video", program_number, out_pid, to_input_id, a_video_params: {profile_idc, level_idc, chroma_format_idc, bit_depth_luma, bit_depth_chroma, width, height}, b_video_params: {...} }`. | Operator-actionable: receivers will still recover via the PMT bump, but the cut isn't glitch-free. Re-encode the legs to a common config (same SPS for video, same AudioSpecificConfig for audio) or set the slot's `splice_mode` to `pmt_bump` deliberately to silence the event. |
| `pes_splice_degraded` | Warning, **PES Switch**. The assembler flipped an active leg on a Switch slot but the PES-aligned commit couldn't be honoured and it degraded to today's `pmt_bump` path (flip + PMT v+1 + DI=1). This is the assembler-side generic form of the outcome — `reason` names the specific cause: `independent_clocks` (the two inputs are not known to run on one clock, so the PTS a splice aligns cannot be compared), `unsupported_codec`, or `no_aligned_pes_reference` (no PES of the outgoing leg seen yet). `forced` is `true` when a per-switch `splice_mode_override` requested `pes_aligned`. | `{ error_code: "pes_splice_degraded", reason, forced, stream_type, program_number, out_pid, to_input_id }` | Receivers still recover via the PMT bump but the cut isn't glitch-free. On `independent_clocks`, raised by every such Take, set the slot's `splice_mode` to `pmt_bump`; otherwise check the named leg's ingress (buffer / jitter / GoP length) and codec params against the outgoing leg. |
| `input_id_reserved` | An input `id` starts with `hitless:`, the prefix of the Hitless mergers' PID-bus keys. **Create** — `POST /api/v1/inputs` (400), WS `create_input` and `add_input` of a new input (`command_ack.error_code`) — refused. **Whole config** — the load, `POST /api/v1/config/reload`, `PUT /api/v1/config`, WS `update_config` — Warning, category `config`, input-scoped: the input is kept and runs, a merger's key being told by its whole shape (`hitless:{flow_id}:{generation}:slot_{out_pid}_{n}`) and PID 0. | `{ error_code, input_id }` | Rename the input. |
| `pid_bus_slot_source_closed` | Warning, **defensive only — currently unreachable in production**: `NodeEsBus` retains a `broadcast::Sender` per `(input_id, source_pid)` input key for the life of the node (no removal path), so the channel-closed condition this event guards cannot fire; the only keys it removes are Hitless merger outputs, once the flow has stopped or the assembler runs a plan that does not read them, i.e. once no fan-in does (a key is a merger's by its whole shape and PID 0 — told by the `hitless:` prefix alone, an input so named was handed a closed channel before its first packet, and a slot on it fired this); the emit is kept as a tripwire in case the bus lifecycle ever changes. The operational signal for "an input-host flow stopped while sibling assemblies still reference its inputs" is **`pid_bus_slot_stalled`** (below), which latches within ~5 s of the slot going silent and names the dead source. Deliberately NOT "fixed" by dropping bus senders on host-flow stop: the fan-in task exits on channel close, so dropped senders would kill the slot until its flow's next plan swap or restart instead of recovering on host restart — a data-path redesign whose only payoff over the stall event is ~5 s of latency. | `{ error_code: "pid_bus_slot_source_closed", program_number, out_pid, source_input_id, source_pid }` | Should not occur. If seen, treat as `pid_bus_slot_stalled` (restart the owning flow / fix the cross-flow reference) and report the occurrence — it means the bus lifecycle changed. |
| `pid_bus_slot_stalled` | Warning. Runtime: an assembly slot has forwarded **no ES packet for ≥ 5 s** (10 s grace after flow start; hot-swapped-in slots get their own grace from the swap). Catches the failure `pid_bus_slot_source_closed` structurally cannot: a source that is *configured but never delivers* — a never-connected SRT caller, a `pid_overrides` program-number key that matches nothing in the live PAT, a wrong `source_pid`, or a Switch slot whose **active leg** went dead while passive legs still carry bus traffic. Without it, the assembler keeps emitting PSI-only (~3 dgm/s) indefinitely and every byte-level liveness check stays green. Latched per slot — fires once per stall episode, re-arms on recovery. **Only continuous-media stream types are scanned** (MPEG-1/2/H.264/HEVC/JPEG-2000/AVS/VC-1 video; MPEG audio/AAC/LATM/AC-3/E-AC-3): sparse essences (SCTE-35 0x86, private sections 0x05, all of 0x06 — subtitles/teletext/DVB audio are indistinguishable without descriptors at plan level) are exempt so legitimately bursty PIDs never latch false alarms. Exempt slots still count in `total_slots`. The same per-slot state feeds `FlowStats.assembly_health` at 1 Hz (`total_slots`, `stalled_slot_count`, `stalled_slots[]`). | `{ error_code: "pid_bus_slot_stalled", flow_id, program_number, out_pid, input_id, source_pid, seconds_since_data }` | Check the named input's connection state and its `pid_overrides` / `source_pid` against the live PSI catalogue. For Switch slots, `input_id` is the currently-active leg. The slots of a program held after a Take (`pid_bus_take_no_pcr`, below) are reported too, though their input may be delivering. |
| `pid_bus_take_no_pcr` | Warning. Runtime: a Take moved a program to an input on another clock, and 2 s later no PCR has arrived on the leg of the slot that carries the program's PCR — on that leg's PID, or on the PID the input's PMT names as its PCR PID where that is another (a PCR feed, carried on the slot's `out_pid`). Between clocks the program is held from the Take to that first PCR — normally one PCR interval — because a PES ahead of it would go out with timestamps off by the difference of the two clocks. Raised once per Take. | `{ error_code, program_number, out_pid, input_id, source_pid }` — the PCR slot's `out_pid`, and its leg | The input is down, or it sends no PCR where its PMT puts it, or on another PID than that leg while its PMT has not been read to say so. A PCR on a PID of its own, which some encoders and most broadcast muxes use, is played since 0.119.0; up to 0.118.0 no Take could play one. The program goes out again with the first PCR there, with a Take to an input that sends one, or with a plan swap that takes the program's PCR to another input. A swap that leaves it on this input, or only renumbers it, leaves it waiting. |
| `pid_bus_swap_no_pcr` | Warning. Runtime: a plan swap (`UpdateFlowAssembly`, a Node Bus Swap) took a program's PCR to a slot that carries none. Raised at once where the PMTs of the slot's input, as last read (once per version), that list the slot's PID name no PCR PID: nothing is held then. Where they name another PID, the PCR there goes out on the slot's `out_pid` (a PCR feed) and is waited for as one on the slot's own PID is; up to 0.118.0 the event was raised at once for that too, and the program went out without a PCR. Elsewhere raised after 2 s, where the swap took the PCR to an input on another clock, or on one not known to be the same, and what it took there was held those 2 s for a PCR in vain. The program goes out without one from then on, as it did at once up to 0.117.0: the PMT names a PCR_PID that carries none. On an output that has had one program since the flow started, whose clock follows the PCR, its timestamps are off by the difference of the two clocks from the PCR before; on any other they are the input's. Raised once per swap that takes the PCR there. The 2 s run from the first packet held: while none of the slots the swap moved receives anything, `pid_bus_slot_stalled` is raised instead, and where only the one that carries the PCR receives nothing, both are. | `{ error_code, program_number, out_pid, input_id, source_pid }` — the PCR slot's `out_pid`, and what it plays | The input's PMT names no PCR PID, or it sends no PCR where its PMT puts it, or nothing on that slot's (`pid_bus_slot_stalled` follows). A PCR on a PID of its own needs no slot since 0.119.0 (up to 0.118.0 it took a slot on the PCR PID, of `stream_type` 6, named as the program's `pcr_source`). |
| `pid_bus_program_no_pcr` | Warning. Runtime: an assembled program's ES has gone out for 1 s while its `PCR_PID` — the `out_pid` of the slot that carries its PCR — carried none (judged by the 1 s scan, and only by one that follows a scan that saw the program's ES go out as well, so raised 1–2 s in; the program whose ES comes back after none went out — an input reconnecting, a host flow restarting — is not reported by the scan that falls between its first ES and its first PCR). Strict IRDs do not lock and TR 101 290 reports PCR errors. Once an episode: raised again only after `pid_bus_program_pcr_restored`. Not while a Take or a plan swap holds the program for its new leg's first PCR (`pid_bus_take_no_pcr` / `pid_bus_swap_no_pcr` cover that), nor while nothing of the program goes out (`pid_bus_slot_stalled`). Where a swap ended its hold without a PCR, it follows that swap's `pid_bus_swap_no_pcr`. New in 0.119.0: before, such a program went out with no event (edge#233). | `{ error_code, program_number, out_pid, input_id, source_pid, pcr_pid }` — the PCR slot's `out_pid`; the input and PID it plays; `pcr_pid` where that input's PMT has the PCR (the slot's own PID where it has not been read), `null` where the PMT names none | The input sends no PCR on `pcr_pid`, or its PMT names no PCR PID (`pcr_pid: null`): fix the source, or take the program's `pcr_source` to an input that carries one. |
| `pid_bus_program_pcr_restored` | Info. Runtime: the first PCR on a program's `PCR_PID` after `pid_bus_program_no_pcr`. | `{ error_code, program_number, out_pid }` | None. |
| `pid_bus_pid_cap_reached` | Warning, latched once per demuxer. Runtime: an input reached the elementary-stream PID cap — **256 distinct PIDs**, of which at most **32** may be undeclared at once: announced by no PSI table (the PAT names the PMT PIDs, a PMT its ES and its PCR PID), and a PID the PSI declares later stops counting, so the PIDs seen before the PAT and PMTs were read do not use the 32 up for good (up to 0.118.0 they did, and a PID carrying only the PCR counted for ever). The named PID and every further new PID are dropped, so an assembled program can go partly black. Normally means the stream is not 188-byte-aligned MPEG-TS: a 204-byte (Reed-Solomon) capture read with a 188-byte stride puts the sync byte at a sliding offset and manufactures hundreds of bogus PIDs (`BTS204.ts` in the media library yields 658). The refusal is not negatively cached, so a PID refused during the pre-PMT window is re-evaluated on its next packet. | `{ error_code: "pid_bus_pid_cap_reached", input_id, first_refused_pid, distinct_pids, undeclared_pids, max_pids, max_undeclared_pids }` | Check the source really is 188-byte TS. The widest real capture in the repo's corpus (a full DVB-S transponder) carries 133 distinct PIDs and typical MPTS run 22–48, so a breach is almost always misalignment rather than legitimate width. |
| `pid_bus_slot_recovered` | Info. Runtime: first ES packet forwarded on a slot after a `pid_bus_slot_stalled` latch — the pair brackets each outage so the manager event log shows outage duration without polling. Re-arms stall detection for the slot. | `{ error_code: "pid_bus_slot_recovered", flow_id, program_number, out_pid, input_id, source_pid }` | None — confirmation the slot's source resumed. |
| `pid_bus_pcr_source_change_requires_restart` | Critical (rides `command_ack.error_code`). `UpdateFlowAssembly` hot-swap rejected because the **effective `pcr_source` input** differs from the running plan's. The master clock (PCR ingress sampler subscription, fallback-watcher pin, telemetry attribution) is resolved once at flow start and cannot re-key in place — accepting the swap would silently keep clocking the flow from the de-designated input. PID-only `pcr_source` changes on the same input hot-swap fine. | `{ error_code: "pid_bus_pcr_source_change_requires_restart", old_input_id, new_input_id }` | Re-issue the edit as a full `update_flow` (restart) — the manager's flow editor does this automatically; the Node Bus matrix surfaces the refusal. |
| `pid_bus_assembler_unresponsive` | Warning (rides `command_ack.error_code`; HTTP 500 on `PUT /api/v1/flows/{id}/assembly`). An `UpdateFlowAssembly` hot-swap gave the flow's assembler up after waiting 3 s (`ASSEMBLER_ACK_TIMEOUT` in `engine/flow.rs`) — the swap holds the flow's merger lock while it waits, so every later swap of the flow would wait behind it. `awaiting: "queue"`: no room in the assembler's command queue; the swap is refused before anything changes. `awaiting: "applied"`: the assembler took the plan but did not say it was on air; nothing withdraws a plan it holds, so the swap stands — the Hitless mergers already match the new plan, the assembler puts it on air when it resumes, and the plan is recorded and saved to `config.json` as the flow's, though the command still fails — with `command_ack.error_code` `pid_bus_assembly_unconfirmed` rather than this code, so a caller can tell a swap that stands from one refused — and the channels of the Hitless slots the plan dropped stay on the bus until the flow stops. | `{ error_code, awaiting: "queue" \| "applied", timeout_ms }` (the event's `error_code` is this code in both cases) | The assembler is stalled, not slow: restart the flow. After `"queue"`, re-send the plan to apply it. After `"applied"`, the new plan is the flow's: send the previous plan to undo it — that is a swap back, not a no-op. |
| `pid_bus_master_clock_mismatch` | Critical. Two slots of the **same program** can play from inputs on different master clocks at the same time, so the program would carry two uncorrelated time bases. The legs of a Switch slot are alternatives: a program may switch between clocks as long as all of it follows every Take. Judged are the inputs two slots start on and every pair a Take can leave on air (a Take to `x` moves the slots with a leg on `x` and leaves the others). The clock of a Hitless slot or of another flow's input is not known: it is judged only beside a slot that would change clock while it stays. Refused at flow start (`finalize_spts_assembler`) and on `replace_assembly`, both of which `bail!` after emitting — the flow does not start / the hot-swap does not apply — and on `add_input` of an input the running assembly already has a Switch leg on, when a Take to it would mix clocks: it does not join. | `{ error_code, program_number, slot_out_pid, slot_input_id, slot_clock, reference_out_pid, reference_input_id, reference_clock, take_input_id }` — the two slots, the input and clock each would play, and the input whose Take brings them on air (`null`: the flow starts on them) | Give all the program's slots legs on the same inputs and one `initial_input_id`, put the inputs on one clock, or split them into separate programs. |
| `pid_bus_stream_type_mismatch` | Warning, **runtime**. The live source's codec disagrees with the `stream_type` the assembly slot declares; the assembler **corrects the outgoing PMT to the observed codec** and keeps forwarding. Distinct from `pid_bus_spts_stream_type_mismatch` above, the Critical check of a plan at flow bring-up and on a hot swap. | `{ error_code, program_number, out_pid, declared_stream_type, observed_stream_type, source_input_id, source_pid }` | Update the assembly config's `stream_type` to the observed value to clear the warning — the stream is already going out correct. |
| `st2110_video_codec_mismatch` | Warning. The codec the incoming PMT declares for the video PID disagrees with the codec sniffed out of the elementary stream, once the sniff window is decisive; the output decodes with the **detected** codec and keeps running. **Category is `flow`, despite the name** — and it is output-scoped (`emit_output_with_details`), so it carries `output_id` and no `flow_id`. | `{ error_code, declared_codec, detected_codec }` | Fix the `stream_type` on the assembly / source PMT feeding this output — the declared codec comes from there, not from a field on the output. |
| `splice_override_ignored` | Warning. A per-switch `splice_mode_override` arrived on a path that cannot honour it. Two reasons: `flow_not_assembled` — `activate_input` with an override on a **passthrough** flow (no PID-bus assembler; the default seamless cut was used); `bus_route_slot_retarget` — `update_flow_assembly` with `pes_aligned` on a **pinned-slot bus_route swap** (a Take translated by the manager, or a matrix Swap). Plan replacement is inherently a PMT-bump cut — old fan-in cancelled, new fan-in spawned, PMT v+1 + DI=1 — so `pes_aligned` has nothing to drive; PES-aligned splicing needs a Switch slot carrying both inputs as legs. `pmt_bump` overrides on this path are a no-op (it already IS the behaviour) and emit nothing. | `{ error_code: "splice_override_ignored", requested_mode, reason, new_input_id? }` | If you need glitch-free PES-aligned cuts between two specific inputs, author the slot as `SlotSource::Switch` with both inputs as legs (Node Bus matrix → slot inspector) instead of relying on Take's bus_route translation. |

**Source:** `src/engine/flow.rs` (`build_assembly_plan`, `non_ts_spts_error_code`, `resolve_essence_slots`, `assembler_unresponsive` — `pid_bus_assembler_unresponsive`), `src/engine/ts_assembler.rs` (`run_assembler` — splice commit / timeout, the ends of a PCR hold — `pid_bus_take_no_pcr` / `pid_bus_swap_no_pcr`, 1 Hz stall scan — `pid_bus_slot_stalled` / `pid_bus_slot_recovered` and `pid_bus_program_no_pcr`, the forward path — `pid_bus_program_pcr_restored`, `slot_fanin`'s closed channel — `pid_bus_slot_source_closed`), `src/engine/ts_es_bus.rs` (`TsEsDemuxer::admit_pid` — `pid_bus_pid_cap_reached`), `src/engine/pes_splice.rs` (audio + video splice state machines, AAC sentinel, IDR-aware video boundary detector), `src/config/validation.rs` (`validate_slot_source`; `validate_new_input_id` and `HitlessRepairs::report` — `input_id_reserved`; `validate_assembly_psi` / `validate_changed_assembly_psi` / `validate_changed_assemblies_psi` — `pid_bus_psi_too_large`, whose limits are `ts_assembler::PsiTooLarge`).

**On `command_ack.error_code`:** a plan that fails to resolve carries its code only on `update_flow_assembly`, which answers with the code of the Critical the swap raised. It also answers `pid_bus_assembler_unresponsive`, `pid_bus_assembly_unconfirmed`, or `pid_bus_assembly_swap_superseded` (the flow was restarted or stopped while the swap ran: nothing is saved, and no event is raised). A `create_flow`, `update_flow`, `start_flow` or `restart_flow` of such a flow fails with the error text and no code, except `pid_bus_psi_too_large`, which `create_flow`, `update_flow`, `update_flow_assembly` and `update_config` carry on the code since they refuse it before anything starts. The config-save codes (`pid_bus_switch_*`) are in the message of a `validation_error`. `add_input` answers `pid_bus_master_clock_mismatch` with the Critical above. Two more codes are refusals that raise no event: `pid_bus_input_in_use` (`remove_input` of an input the running assembly references) and `pid_bus_activate_input_no_switch_slots` (`activate_input` on an assembled flow with no Switch slot that carries a leg for that input).

---

### Video Encoder (`video_encode`)

In-process video transcoding lifecycle for TS outputs (SRT, RIST, RTP, UDP).
The `started` / `failed` lifecycle pair is emitted at `TsVideoReplacer::new()`
call sites in each output module; the `video_transcode_decode_stalled`
watchdog additionally fires for **input**-side `video_encode` transcode
(ingress), keyed on the input id — see that row's note.

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | Video encoder started: output '{id}' | TsVideoReplacer created successfully. `output_id` set on event | `{ codec }` |
| critical | Video encoder failed: output '{id}': {error} | TsVideoReplacer construction rejected (missing feature, unsupported codec). `output_id` set on event | `{ error }` |
| warning | Output '{id}' / Input '{id}': the video transcoder is consuming input but producing no decoded frames … | **Category `flow`**, not `video_encode`. Decode-stall watchdog: the internal decoder consumed ≥ `DECODE_STALL_INPUT_FRAMES` (200) input frames with **zero** decoded output — the silent audio-only-output failure (e.g. a HW decode backend that opened but fails on every frame: `decode_errors == input_frames`, `output_frames == 0`). One-shot, re-armed when the decoder starts producing frames again. Fires on **both** transcode sides: an **output** with a `video_encode` block (`output_id` set on event, "Output '{id}'" wording) **and** an **input** with a `video_encode` block — `media_player` / RTP / SRT / RIST / UDP / RTMP / RTSP / WebRTC ingress transcode, plus ST 2110-20/-23 which require `video_encode` (`input_id` set on event, "Input '{id}'" wording). | `{ error_code: "video_transcode_decode_stalled", input_frames, output_frames, decode_errors, source_stream_type }` |
| warning | Output '{id}' / Input '{id}': video_encode.scan=interlaced cannot be honoured — {reason}; encoding progressive | An explicit `video_encode.scan: interlaced` fell back to progressive when the encoder opened: no backend in the resolver chain would open for field coding on this host (`h264_qsv` / `h264_nvenc` on a GPU without field encode, and no libx264 in the chain), or the source's decoder hands out one field per picture (HEVC field_seq), which is never field-coded as if it were a frame. Once per encoder open, from the TS video replacer (outputs and ingress transcode; scoped like the stall event) and — edge 0.113.0+ — from the RTMP and CMAF re-encoders ("RTMP output '{id}'" / "CMAF output '{id}'", output-scoped, same details; `source_stream_type` is then the source codec's standard type, `0x1B` / `0x24` / `0x02`). Before 0.113.0 RTMP / CMAF logged it only. What the encoder did open with is on `video_encode_stats.coded_scan`. `scan: auto` never raises it — it codes progressive by design where fields cannot be coded. See `docs/transcoding.md`, Scan. | `{ error_code: "video_encode_interlace_unavailable", reason, source_stream_type }` |
| warning | Output '{id}' / Input '{id}': video_encode frame rate mismatch ({cause}): {why}. Every frame is still encoded on the source clock, but the bitrate runs ~{ratio}x the configured value and the stream advertises the encoder's rate — {remedy} | Edge 0.113.0+ (log-only before). The measured source frame rate disagrees by more than 0.1 % with the rate the TS video replacer's encoder runs at — see `video_encode_fps_mismatch` under *Encoder runtime diagnostics* for the causes. Once per source (re-armed on a source reset), with the log line. Scoped like the stall event. | `{ error_code: "video_encode_fps_mismatch", cause, source_fps_num, source_fps_den, encoder_fps_num, encoder_fps_den }` (+ `pinned_fps_num`, `pinned_fps_den` when `cause` is `pinned`) |

The decode-stall window (200 frames ≈ 4 s @ 50 fps, 8 s @ 25 fps) is sized
above every legitimate transient where output lags input (first-IDR wait,
B-frame reorder, the deferred-encoder-open window) so it never false-fires at
startup or across an input switch. The manager surfaces this on the flow's
event feed **and** as an amber "Video: not present (decode stalled)" badge on
the node-detail flow card + a "NO VIDEO" badge on the dashboard flow tile, so a
transcode dropping to audio-only no longer requires inspecting the raw stats
API to catch.

An ST 2110-20 / -23 output has a watchdog of its own, over the same 200 access
units: `st2110_egress_decode_stalled` (Warning, category `flow`, output-scoped,
`{ error_code, codec }`). Its decoder is reopened once in software, then once as
the other codec. The event is raised once per decoder opened, so up to three
times in a stall neither cures.

**Source**: output side — `src/engine/output_srt.rs`,
`src/engine/output_rist.rs`, `src/engine/output_rtp.rs`,
`src/engine/output_udp.rs` (via `transcode_chain::build_for_output`); input
side — `src/engine/input_transcode.rs::register_ingress_stats` (every Group A
input + `media_player` / `replay` / `test_pattern`); both bottom out in
`src/engine/ts_video_replace.rs` (`Inner::check_decode_stall`, scoped by
`set_decode_stall_watchdog` / `set_decode_stall_watchdog_input`).

### Encoder runtime diagnostics

Surfaced as structured `tracing::warn!` lines — edge-log only, **not** WS
events: the manager never sees them (the edge has no log channel to it),
except `video_encode_fps_mismatch`, which edge 0.113.0+ also raises as a WS
event (below). Each carries `error_code` so log-based dashboards / alerting
rules can match without parsing the human-readable message.

| `error_code` | Severity | Trigger | Fields | What it tells the operator |
|---|---|---|---|---|
| `encoder_chroma_not_supported` | warn | ST 2110-20 ingress encoder open path detects that the operator-pinned HW backend (`hevc_vaapi`, `hevc_qsv`, `hevc_nvenc`, `h264_vaapi`, `h264_qsv`, `h264_nvenc`) doesn't support the requested `(chroma, bit_depth)` on this host's probe matrix. The flow keeps running on a SW fallback (`x265` for HEVC, `x264` for H.264). | `requested`, `backend`, `chroma`, `bit_depth`, `fallback` | This host's iGPU/driver lacks the matching VAAPI/QSV/NVENC entrypoint (e.g. Arrow Lake iHD has no `VAProfileHEVCMain422_10`). Use `hevc_auto` / `h264_auto` to let the resolver pick the cheapest supported backend, or pin to the SW backend explicitly to suppress the warn. Same error code is used by the manager-side preflight in `device-edge/src/validation.rs`. |
| `video_encode_fps_mismatch` | warn (log) + **Warning WS event** (edge 0.113.0+) | `engine::ts_video_replace::TsVideoReplacer` measures the source frame rate from the **decoded frames' PTS** (`video_encode_util::FrameCadence` — not PES DTS deltas, which count fields on a PAFF source and used to report 50 fps for a 25 fps one) and finds it disagrees by more than 0.1 % with the rate the encoder runs at. `cause = "pinned"`: `video_encode.fps_num` / `fps_den` is pinned. With nothing pinned the encoder cannot reopen at a new rate — restart the output to lock the measured one — and `cause` says why it runs at the old: `"input_switch"`, a source reset (input switch, codec or program change) since the encoder opened at an earlier source's rate — the "encoder lock MISSED" case; `"fallback"`, it opened at the fallback because the first decoded frames carried no usable PTS; `"cadence_change"`, it locked this same source's cadence, which has since changed (video to film, a playlist item at another rate) — a splice (a step more than four frames long, alone: a media-player loop) is left out of the measurement and does not raise it. `input_switch` used to be reported for all three. Once per source (re-armed on a source reset); the WS event is raised with the log line, never more often. | Log line: `cause`, `measured_fps`, `drift_pct`, `bitrate_multiplier`; `pinned_fps_num`, `pinned_fps_den`, `pinned_fps` when pinned; `encoder_fps_num`, `encoder_fps_den` otherwise. WS event (category `video_encode`, scoped like the decode-stall event — `output_id` on an output's transcode, `input_id` on an ingress one): `{ error_code: "video_encode_fps_mismatch", cause, source_fps_num, source_fps_den, encoder_fps_num, encoder_fps_den }` plus `pinned_fps_num`, `pinned_fps_den` when `cause` is `pinned` — the measured source rate and the rate the encoder runs at, as integer fractions | The encoder runs at the operator's pinned time_base while frames arrive at the source rate. This does **not** cause a proportional lipsync drift on this path — every source frame is still encoded and output PES PTS still carry the source clock — but the encoder is mistuned: actual bitrate runs `bitrate_multiplier` times the configured value, the default GOP (2 × pinned fps) spans the wrong duration instead of the intended 2 s, and the SPS VUI advertises the wrong rate. Common case: NTSC source (29.97 fps = 30000/1001) into a `25/1` pinned encoder. Either remove the pin (the encoder auto-locks to the measured source rate when unpinned) or set it to the source rate explicitly. `drift_pct` is retained as a published field name for out-of-tree alerting rules; an earlier version of this row read it as a lipsync drift, which it is not. |
| `encoder_tune_not_supported` | warn | `video_encode.tune` names a tune the resolved backend does not accept (`sanitise_tune`). The tune is **dropped** — the encoder opens without it rather than failing `avcodec_open2` with `EINVAL`. | none beyond the message (the tune, the backend label and the accepted list are interpolated) | Your `tune` is a no-op on this backend. Either pick one the backend lists or leave it unset. |
| `encoder_preset_not_supported` | warn | `video_encode.preset` names a preset the resolved backend does not accept (`sanitise_preset`). Unlike `tune`, the preset is **mapped to the nearest legal value** rather than dropped, again to avoid an `EINVAL` open failure. | none beyond the message (requested preset, backend label and substituted preset are interpolated) | The encoder is not running at the preset you configured — it is running at the substituted one, with the speed/quality trade-off that implies. |
| `cmaf_bframes_unsupported` | warn | A CMAF output's `video_encode.bframes` is non-zero. The re-encoder is opened with `bframes = 0` regardless — one warn per re-encoder. | `requested` | The re-encode path hands the segmenter each frame's presentation stamp and no decode time, so it writes no composition-time offsets, and a reordering encoder would hand it display-order stamps in decode order — a timeline stepping back. (Passthrough of a B-frame source is unaffected: since edge#156 it carries the source's DTS and offsets.) Remove `bframes` from the CMAF output's `video_encode` to silence it; there is no configuration that makes B-frames work on this path (see `rtmp_bframes_unsupported` for RTMP's). |

`audio_source_pid_not_found` / `video_source_pid_not_found` used to be
listed here as log-only. They are now WS events as well — see
"Transcode engage" below.

**Source**: `src/engine/st2110_video_io.rs` (chroma resolver), `src/engine/ts_video_replace.rs` (fps mismatch), `src/engine/video_encode_util.rs` (tune / preset sanitisers), `src/engine/cmaf/encode.rs` (CMAF B-frames).

### Transcode engage (`audio_encode` / `video_encode` on TS)

A TS transcode replacer (`TsAudioReplacer` / `TsVideoReplacer`) that cannot
find what it is configured to re-encode falls back to passing the source ES
through. These events make that visible. All are category `flow`, scoped
exactly like `video_transcode_decode_stalled`: `output_id` + "Output '{id}'"
wording on an output transcode (`transcode_chain::build_for_output`),
`input_id` + "Input '{id}'" wording on an ingress transcode
(`input_transcode::register_ingress_stats`). Each also rides a
`tracing::warn!` / `info!` line.

| `error_code` | Severity | Trigger | Details |
|---|---|---|---|
| `audio_transcode_source_not_found` / `video_transcode_source_not_found` | Warning | The engage watchdog (evaluated on every `process()` call, no timers) has not locked 5 s after the replacer started — or after its last source reset / input switch, or after a PMT update removed its ES — **and** either the PMT PID has carried ≥ 10 PUSI packets, or ≥ 10 s and ≥ 1000 TS packets have passed (which covers a source with no PAT and a PMT PID that never carries a PMT). One-shot per waiting period. `reason`: `no_pat`, `pmt_not_parsed` (`first_table_id` names what the PMT PID does carry), `no_supported_es`, `codec_not_replaceable` (the program has audio / video, but only in a codec the replacer cannot decode — DTS, multistream Opus, AC-4, SMPTE 302M, VC-1, JPEG XS, …; a single mono or stereo Opus stream, what every WebRTC input publishes, is decoded since 2026-10 and raised this until then). The ES passes through unchanged while it stands. | `{ error_code, reason, pmt_pid, program_number, first_table_id, es: [{ pid, stream_type }], pinned_pid, waited_ms }` |
| `audio_transcode_source_found` / `video_transcode_source_found` | Info | The replacer locked onto a decodable ES after a `*_source_not_found` Warning — also when the lock comes after an input switch (a source reset), so a Warning raised for one input is answered once transcoding resumes on the next. Only follows a Warning, once per unanswered Warning run. | `{ error_code, source_pid, source_stream_type, pmt_pid, program_number }` |
| `audio_source_pid_not_found` / `video_source_pid_not_found` | Warning | `audio_encode.source_audio_pid` / `video_encode.source_video_pid` pins a PID that is not in the PMT (or is not a decodable stream of that kind), so the replacer fell back to the first decodable one. Raised at PMT parse time — not by the watchdog timer — once per distinct `(pinned, actual)` pair, re-armed when the pin reappears. Used to be a log line only, which let a mis-typed pin silently transcode the wrong track. **`audio_source_pid_not_found` is also raised by the RTMP, CMAF, WebRTC and HLS outputs**, which pick their audio track themselves and ignored the pin in releases up to 0.116.0: always output-scoped, same `details`, the message naming what the output fell back to. On these outputs it is raised exactly when the track the output is on is not the pin (`actual_pid` ≠ `pinned_pid`). A pin the PMT does not carry as audio, or in a codec the output cannot publish (AC-4 on all four; Opus-in-TS on RTMP and CMAF; on a build without `media-codecs` anything but AAC on RTMP and CMAF and anything but Opus and AAC on WebRTC; any codec its remux cannot decode on HLS), leaves the output on the track it would take unpinned: on RTMP / CMAF / WebRTC the program's first audio stream the output can publish, on HLS the last stream it can decode. On RTMP / CMAF / WebRTC a program with no stream the output can publish leaves it on the program's first audio stream, which raises `audio_codec_unpublishable` and raises this too only when that stream is not the pin: a pin on the program's first audio stream, in a codec the output cannot publish, raises `audio_codec_unpublishable` alone. Once per pair for the output's lifetime: a WebRTC output raises it once, not per WHEP viewer or WHIP reconnect. | `{ error_code, pinned_pid, actual_pid, actual_stream_type }` |

What the operator should do: `pmt_not_parsed` with a sane `first_table_id`
means a PMT the edge cannot read — capture it and file it; `no_supported_es`
means the configured transcode has nothing to work on (e.g. `video_encode`
on a radio service) — remove the block; `codec_not_replaceable` means the
source codec is outside the decoder set — the output carries the source ES
as-is; the pin warnings mean the pinned PID is wrong for this source.

**Source**: `src/engine/transcode_engage.rs` (`TranscodeEngageWatch`,
`emit_pinned_pid_absent`), driven from `src/engine/ts_audio_replace.rs` and
`src/engine/ts_video_replace.rs` (`handle_pmt_unit`, `poll_engage`); the
outputs' `audio_source_pid_not_found` from `AudioPinWatch` /
`emit_pinned_audio_pid_absent` (RTMP, CMAF and WebRTC through
`AudioTrackWatch`, which also owes their `audio_codec_unpublishable`) in the
same file, driven from
`src/engine/output_rtmp.rs`, `src/engine/cmaf/mod.rs`,
`src/engine/output_webrtc.rs` and `src/engine/output_hls.rs`.

While a replacer waits for its program's PMT it forwards only PSI / SI and
null packets (the pre-PMT gate — see
[`transcoding.md`](transcoding.md#before-the-pmt-nothing-but-psi)); a PMT
that never parses opens the gate after 5 s, and the `*_source_not_found`
Warning above (`pmt_not_parsed` / `no_pat`) is what explains it. Packets
dropped meanwhile count in `pre_pmt_dropped_packets` on the encode stats.

### Transcode PCR (`audio_encode` / `video_encode` on TS)

The trailing PCR stage of every TS transcode chain (`engine::ts_pcr_remux`)
re-stamps the input's PCR delayed by a measured transcode allowance `D`
(see [`clocking.md`](clocking.md#transcoded-output-pcr-the-remux-model)).
Category `flow`, scoped like the engage events above (`output_id` /
"Output '{id}'" on an output transcode, `input_id` / "Input '{id}'" on an
ingress transcode). Counters on the `transcode_pcr` stats block.

| `error_code` | Severity | Trigger | Details |
|---|---|---|---|
| `transcode_pcr_late` | Warning | A re-encoded PES arrived behind the output PCR after `D` had latched — the pipeline got deeper than it measured (an encoder lookahead change, a HW encoder's async depth, a long source PES). `D` is raised to the lateness + 80 ms and the next PCR carries DI = 1. At most one per 10 s; `since_last_report` counts the late PES in between. From edge 0.113.0 the event's message is **constant** ("re-encoded PES are arriving behind the output PCR; …") and the numbers are in `details` only, so the manager's message-keyed coalescing keeps one row per output with a count rather than a new alarm per report (the log line keeps the numbers). | `{ error_code, pid, late_ms, offset_ms, late_frames, since_last_report }` |
| `transcode_pcr_residency_exceeded` | Warning | The largest lead of the program's video in the epoch plus `D` is past the 1 s T-STD residency (ISO/IEC 13818-1 §2.4.2.6); a strict decoder may overflow its video buffer. Three ways in: keeping a re-encoded PES on time needs a `D` that high (a latch or a guard raise — lateness wins; `pid` is the re-encoded one); the video's lead grew past the cap after re-encoded PES had been measured against `D`, and the one lowering the epoch allows — to the cap less 20 ms, never below the largest measured lateness + 40 ms, a single forward PCR step with DI — could not reach it or was already spent (`pid` is the video's, `lateness_ms` null); or, while PCR is synthesised, holding the synthetic clock behind the video far enough for the audio would put the video past it. Before anything re-encoded is measured `D` is lowered to the cap instead, with no event. Only the followed program's video counts. Once per PCR epoch. | `{ error_code, pid, lateness_ms, offset_ms, video_residency_ms }` |
| `transcode_pcr_synthesized` | Info | A re-encoded video PES on the PCR_PID arrived with no input PCR ever seen, or after the video replacer counted a second of the input's own video decode time without one (it used to be 100 ms of *re-encoded* DTS, which a burst of four to six re-encoded frames between two input PCRs crossed — false entries that each jumped the PCR by the video's lead and raised `D` by ~0.9 s): PCR is synthesised from the video's decode timestamps (`DTS − extra − D`, ≤ 35 ms apart, `extra` holding it behind the video far enough for the audio; `D` itself never moves) until an input PCR arrives, which ends synthesis with DI = 1. Once per stage. | `{ error_code }` |

**Source**: `src/engine/ts_pcr_remux.rs` (`guard`, `check_residency`,
`warn_residency`, `check_synth_entry`), wired in `src/engine/transcode_chain.rs`
(`build_for_output`) and `src/engine/input_transcode.rs`
(`set_decode_stall_watchdog`).

### Muxer-mode clock rewriter (`passthrough_clock` unset)

| `error_code` | Severity | Trigger | Details |
|---|---|---|---|
| `clock_rewrite_pmt_not_learned` | Warning | The per-input `TsPtsRewriter` regenerated PCR for 2 s of source-PCR time without learning a PMT, so it could not re-anchor any PES timestamp: PCR on the master timeline over PTS in the source timeline (VH1 showed a constant −12.6 h PTS−PCR before the PMT walker fix). It now falls back to the **source clock** — PCR passes through unchanged, with DI=1 on the first one — so PCR and PTS agree. If a PMT is learned later, regeneration resumes on the next PCR, again with DI=1. The window re-arms when the PAT drops the program whose PMT was learned (a playlist item or a re-muxed upstream moving to a new PMT PID), so it can fire again later in a flow's life. The PES gate's 2 s of held PES / wall time (below) also expires into this fallback when an anchor exists but no PMT. Input-scoped. Wired on UDP / SRT / RTP / RIST / RTMP / RTSP / media-player / replay inputs (WebRTC runs no muxer-mode rewriter). The assembled output of a PID-bus flow runs a rewriter of its own (the assembler's), whose event is **flow-scoped** (`flow_id`, no `input_id`), `pmt_pids` the output's; up to 0.118.0 it reached only the log. | `{ error_code, pmt_pids, waited_ms }` |
| `clock_rewrite_no_pcr` | Warning | The per-input `TsPtsRewriter` held PES waiting for the first PCR to establish its clock anchor (a PES before the anchor would leave with its source timestamps on a regenerated-PCR stream) and none arrived on the program's PCR PID within 2 s of held PES time (per PID, forward steps only) or 2 s of wall time. PES now pass with their **source** timestamps — there is no regenerated PCR for them to disagree with. The first PCR that does arrive on a PCR PID establishes the anchor, with DI=1, and regeneration starts. Typical cause: a PMT with PCR_PID 0x1FFF over a stream with no PCR, or a PCR_PID naming a PID that never carries one. (An audio-only RTMP publish raised it until 2026-09 — its ingest muxer named the absent video PID as PCR_PID; it now carries the PCR on the audio PID. One whose publisher sends no `onMetaData` is taken as audio-only after 1 s of audio, inside the 2 s hold, so it does not raise it either.) Before this fallback every PES of such a stream was dropped for good and every output of the flow went silent. Input-scoped; wired where `clock_rewrite_pmt_not_learned` is, and flow-scoped from a PID-bus flow's assembled output, `pcr_pids` the output's `PCR_PID`s (up to 0.118.0 log only; there `pid_bus_program_no_pcr` says which program and where its input has the PCR). | `{ error_code, pcr_pids, waited_ms }` |

**Source**: `src/engine/ts_pts_rewriter.rs` (`note_unlearned_pcr`,
`pes_hold_expired`, `fall_back_unlearned`, `fall_back_no_pcr`),
`src/engine/input_post_process.rs` (`set_event_sender`).

---

### RTP Input (`rtp`)

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | RTP input listening on {addr} | Socket successfully bound | `{ bind_addr }` |
| info | RTP input leg {n} listening on {addr} | A leg of a SMPTE 2022-7 RTP input bound its socket, each leg its own | `{ bind_addr, leg }` |

A failed bind is not on this category: it raises `port_conflict` (address in use) or `bind_failed` (anything else) with `component` `RTP input`, `RTP input leg 1` or `RTP input leg 2` — see [Unified bind-failure events](#unified-bind-failure-events-port_conflict--bind_failed). This table used to list an `RTP input bind failed` event under `rtp`, which nothing raises.

**Source**: `src/engine/input_rtp.rs`

---

### UDP Input (`udp`)

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | UDP input listening on {addr} | Socket successfully bound | `{ bind_addr }` |

A failed bind raises `port_conflict` or `bind_failed` with `component` `UDP input`, not an event under `udp` (this table used to list one).

**Source**: `src/engine/input_udp.rs`

---

### Per-NIC Interface Binding

Per-input/per-output `interface_binding` field (loose source-IP bind by default; strict `SO_BINDTODEVICE` when `strict: true`). Surface details + capability gating: [`docs/configuration-guide.md`](configuration-guide.md#per-nic-interface-binding).

| Severity | Error code | Trigger | Details |
|----------|-----------|---------|---------|
| critical | `interface_not_found` | `name` doesn't match any interface enumerated on the host at bind time. The error message lists available NIC names. Emitted from **one** site only — the RIST input path (`src/engine/input_rist.rs:101`) — not from every per-NIC bind site. | `{ error_code }` only — the NIC name and the available-NIC list are interpolated into the message, not into `details` |
| — | `interface_binding_strict_denied` | **Never implemented.** No emitter exists: `apply_strict_binding` (`src/util/socket.rs`) takes no `EventSender` and returns the `EPERM` as an error with context, and the missing-`CAP_NET_RAW` case is rejected earlier still by `resolve_interface_binding`, which `bail!`s. The denial is never an event of this code — on a UDP or RTP input it is the `error` of the Critical `bind_failed` — so an alarm rule keyed on this string can never fire. | — |
| — | `interface_binding_legacy_addr_ignored` | **Never implemented.** `validate_interface_binding` (`src/config/validation.rs`) only delegates to `validate_interface_name`; there is no `interface_addr` conflict check and no warning emitter anywhere, despite a stale comment in `src/util/socket.rs` claiming the validator warns. | — |
| critical | `srt_strict_binding_unsupported` | `strict: true` requested on an SRT/RIST surface or SRT bonding endpoint. Phase 1 limitation — pending `SRTO_BINDTODEVICE` plumbing in `bilbycast-libsrt-rs` / librist. Use `strict: false` (loose source-IP binding) or pin via UDP-based protocols. | `{ where }` |

**Source**: `src/util/socket.rs` (`resolve_interface_binding`, `apply_strict_binding`, `srt_local_addr_from_binding`), `src/config/validation.rs` (`validate_interface_binding`).

---

### Standby listeners (`standby`)

| Severity | Message | Trigger |
|----------|---------|---------|
| warning | Standby listener for input '{id}' failed: {error} | A standby SRT/UDP/TCP listener ended in the `error` state. **Post-bind failures only** — a bind-time port conflict is already a Critical `port_conflict` / `bind_failed` event from the inner bind helper, so this is the belt-and-braces signal for everything after the socket came up (e.g. a `recv` failure). |

Scoped with `emit_input`, so the event carries `input_id` and **no**
`flow_id`. Message-only — no `details`, no `error_code`.

**Source**: `src/engine/standby_listeners.rs`.

---

### Media Player Input (`flow`)

The media-player input emits its lifecycle events on the shared `flow`
category (rather than its own category) so they thread into the same
flow-level event stream as start/stop/fail. Each event carries
`flow_id` and `input_id` in `details`.

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | Media player input started | Input task came up; reports source count and `loop_playback` / `shuffle` flags | `{ flow_id, input_id, source_count, loop_playback, shuffle }` |
| critical | Media player source failed: {error} | A source failed to open, parse, or render (missing file, corrupt container, unsupported codec). Engine sleeps 2 s and advances to the next source. | `{ error_code, flow_id, input_id, source_index, source_kind, source_name, error }` |
| info | Media player playlist exhausted | Final source finished and `loop_playback = false`. The input task exits cleanly — restart the flow to replay. | `{ flow_id, input_id }` |
| warning | Media player output pacer falling behind schedule ({N} ms late) | The `ts` / `mp4` OS-thread pacer (`run_paced_emitter`) fell ≥ 250 ms behind its own schedule (byte-rate deadlines for `ts`, sample-presentation deadlines for `mp4`) — the signature of a source whose instantaneous packet rate (e.g. an oversized IDR or another bursty sample) exceeds what the bounded hand-off queue can absorb in time. Latched — fires once per lagging episode. See issue #67 for the failure this exists to surface (an MP4 with a ~512 KB IDR silently produced no usable video with no alarm). | `{ error_code: "media_player_pacer_lagging", flow_id, input_id, pacer_lateness_ms, pacer_queue_depth, largest_video_sample_bytes }` |
| info | Media player output pacer caught back up to schedule | Lateness dropped back to ≤ 100 ms after a `media_player_pacer_lagging` latch. Clears the latch. | `{ error_code: "media_player_pacer_recovered", flow_id, input_id, pacer_lateness_ms }` |
| info | Media player transition started | A playlist transition was armed — natural end-of-source, loop wrap, or an operator `Next`. Emitted by the Phase-3b controller path only (the legacy loop, `operator_control: false`, emits nothing). | `{ error_code: "media_player_transition_started", flow_id, input_id, transition_id, generation, from_index, to_index, trigger ("natural_eos" / "loop" / "operator_next") }` |
| info | Media player transition completed | The transition committed: the new source is on air and `generation` has incremented. The manager uses this pair to refresh its `Next` token between 1 Hz stats ticks. | `{ error_code: "media_player_transition_completed", flow_id, input_id, transition_id, generation, previous_index, current_index, trigger }` |
| warning | Media player could not prepare the next item | The next playlist entry could not be opened when the transition needed it — missing file, unreadable, or unsupported. The player continues with the current source rather than cutting to dead air. Distinct from the Critical source-failed event, which fires when the item that is *already on air* dies. | `{ error_code: "media_player_next_prepare_failed", flow_id, input_id, target_index }` |

**Playout telemetry** (`InputStats.media_player_stats`, present on `media_player` inputs): `state` (`starting` / `playing` / `stalled` / `failed` / `exhausted`), `current_source_index`, `video_samples_read` / `video_samples_emitted`, `audio_samples_read` / `audio_samples_emitted`, `largest_video_sample_bytes`, `seconds_since_video`, `pacer_queue_depth`, `pacer_lateness_current_ms` / `pacer_lateness_max_ms`, `pacer_lagging`. Written by `stats::collector::MediaPlayerStats` (lock-free atomics, mirrors `SdiCaptureStats`), registered per-input by `input_media_player::run`. This exists because `play_source()` returning `Ok(())` only means the demuxer/muxer didn't error — not that usable video reached the wire; see the linked issue for the concrete failure mode.

The Critical "source failed" event carries a stable `error_code` in
`details` so the manager UI can attribute and highlight the offending file
in the library picker without parsing the free-form message:

| `error_code` | Trigger |
|---|---|
| `media_player_source_missing` | A `ts` source's file does not exist (`io::Error::NotFound`), or the edge may not read it (`PermissionDenied`). A missing or unreadable `mp4` or `image` file raises `media_player_source_failed`: its error is text by then, with no `io::Error` to classify. |
| `media_player_source_unsupported` | The file is not one the player reads: no sync byte within 1 MiB of a `ts` file, an I/O error of kind `InvalidData` on one, or a **fragmented MP4 (fMP4 / `moof`)** (the demuxer can't address samples inside movie-fragment boxes — re-mux to a plain MP4 or use a `ts` source). |
| `media_player_source_codec_unsupported` | An `mp4` or `image` source on a build without both `media-codecs` and `fdk-aac`. |
| `media_player_source_render_failed` | Any other I/O error on a `ts` source, or the pacer thread of a `ts` or `mp4` source could not be started. |
| `media_player_source_failed` | A source stopped with any other error: an `mp4` or `image` file that is missing, unreadable or does not parse or decode, for one. |

**Source**: `src/engine/input_media_player.rs`

The bind-failure unification (`port_conflict` / `bind_failed`) does not
apply — the media player is file-backed and binds no sockets.

---

### Multiviewer / mosaic wall (`flow`, `multiviewer` feature)

The mosaic compositor emits on the shared `flow` category, like the media
player. Present only on a binary built with the `multiviewer` feature; all
three published release artefacts carry it. Full reference:
[`multiviewer.md`](multiviewer.md).

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| critical | Multiviewer wall stopped: {reason} | The compositor exited. The most common reason by far is that no video encoder is compiled into this binary — the flow bus carries MPEG-TS, so a canvas reaches an output only by being encoded, and the message names the rebuild (`--features "multiviewer,video-encoder-x264"`). The wall is off air until the flow restarts. | `{ error_code: "mosaic_failed", input_id }` |
| warning | Multiviewer tile '{id}' sources the wall itself and was left unassigned | A tile's `source_input_id` names the wall's own input id, which would feed the compositor its own output. The tile renders `UNASSIGNED`; the rest of the wall is unaffected. Fix the layout. | `{ error_code: "mosaic_tile_self_reference", input_id, tile_id }` |
| warning | Multiviewer tile '{id}' is waiting for input '{source}' | The tile's `source_input_id` is not running on this node **yet**. The tile subscribes on a retry loop and fills in when the input appears, so this is expected when a wall starts alongside the feeds it watches, and it also covers a source stopped and restarted mid-show. Only a warning that *persists* means a genuinely wrong or deleted input id. | `{ error_code: "mosaic_tile_source_missing", input_id, tile_id, source_input_id }` |

**Source**: `src/engine/input_mosaic.rs`

---

### Tunnel (`tunnel`)

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| info | Tunnel '{name}' started | Tunnel created and connecting | `{ tunnel_name }` |
| info | Tunnel '{name}' stopped | Tunnel stopped by command or config change | `{ tunnel_name }` |
| info | Tunnel connected to relay | TunnelReady received on a new connection: the edge has connected, or the tunnel has moved to its other relay. A native-UDP tunnel raises it when it is first `ready`, and with each move once it has been (it keeps its sockets: there is no new connection), so a tunnel that comes up on its backup raises it once | `{ relay_addr }` |
| warning | Tunnel failed over to {backup or primary} relay {addr} | With two relays: the tunnel is up on another relay than it was. The edge could not reach the one it was on, or the peer has gone from it and is on the other. Comes with `Tunnel connected to relay`. A native-UDP tunnel adds `transport: "udp"` and `reason`: `relay_silent` (its relay stopped answering) or `peer_elsewhere` (its relay answers, and the peer is heard on the other one); before v0.118.0 it raised nothing at all when it moved. A move to a relay that has not answered — with relays up to v0.20.0, the rotation off a relay silent for 25 s — is raised once that relay answers, from the relay last reported, so an outage spent rotating between two silent relays raises one event, or none if the tunnel ends up where it was. Up to v0.117.0 it always said `backup` | `{ from_relay_addr, to_relay_addr, from_idx, to_idx }`, native-UDP `+ { transport, reason }` |
| info | Tunnel failing back to primary relay {addr} | A tunnel that was up on its backup moves to its primary, where the peer is or comes at the same time. Comes with `Tunnel connected to relay`. The tunnel stays up through it if the peer was on the backup. `primary_rtt_ms` may be past the gate if the peer was on the primary and did not come to the backup. Up to v0.117.0 the edge ended its connection first, whether or not the peer could come. A native-UDP tunnel measures both RTTs from its Registers (the median of the last five on each relay, `null` before the first) and adds `transport: "udp"`; before v0.118.0 it never failed back | `{ primary_relay_addr, primary_rtt_ms, active_rtt_ms, gate_ms }`, native-UDP `+ { transport }` |
| warning | Tunnel disconnected from relay: {reason} | QUIC connection lost or forwarder exited. The edge closes the connection itself when the relay refuses to bind a removed side again, or the side of a tunnel with two relays that waits (bound again once a minute; its token may have been replaced meanwhile), or does not answer, or ends the control stream; the reason then ends in `closed`, and the log says which. `relay_stopping` (after v0.118.0) is `true` when a relay after v0.21.0 closed it because it is stopping (close code `CLOSE_SHUTTING_DOWN`): the edge then connects to the tunnel's other relay at once rather than after 1 s to the same one, and with one relay to the same one after 1 s, taking that relay refusing it for 15 s as its restart. It is `false` for the QUIC stateless reset with which a relay after v0.21.0 that was killed and started again with its node secret ends the connection at the edge's next packet (a relay up to v0.21.0 left the edge to its 25 s idle timeout): the edge connects to the same relay again after 1 s | `{ tunnel_name, reason, relay_stopping }` |
| warning | Tunnel peer disconnected: {reason} | The relay says the peer is gone (`peer disconnected`, `peer unbound`). The connection and this edge's bind stay, the state is `waiting`, and the tunnel is `ready` again as soon as the peer is back. With two relays the edge binds the other one too after 10 s, and the tunnel may be ready there (`Tunnel connected to relay`). It comes right after `Tunnel connected to relay` (`peer unbound`) if the peer is on the backup and finds the primary too far: the tunnel is up on the backup 11 s later. Up to v0.117.0 the edge did not read this: it stayed `ready`. A native-UDP tunnel raises it, with `transport: "udp"`, once it has been `ready` and its relay (after v0.20.0) says the peer has not been heard for 16 s (`peer not heard by relay`), or the relay itself stops answering (`relay not heard`); with two relays it looks for the peer on the other one after 10 s. Its `relay_addr` is the relay the tunnel's events last put it on: while it rotates between older relays that do not answer, the one it left, since no event has said it went to the other | `{ reason, relay_addr }`, native-UDP `+ { transport }` |
| warning | Tunnel removed on relay: {reason} | The relay removed this edge's side under it: the manager's `close_tunnel` (`tunnel closed by manager`), or a delete on the relay's REST API (`tunnel deleted via relay REST API`). The state is `down`, and the edge binds its side again on the same connection after 1 s, doubling to 60 s while it is removed again within a minute of binding. Open TCP connections are not cut. Up to v0.117.0 the edge did not read this: it stayed `ready`, and silent until its connection ended | `{ reason, relay_addr }` |
| info | Tunnel ready again | Both sides are bound again, with no new connection: the peer is back, or this edge's removed side is bound again and the peer is there. On a native-UDP tunnel: both sides are heard on its relay again | `{ relay_addr }`, native-UDP `+ { transport }` |
| warning | Tunnel connection to relay failed: {error} | QUIC connect or TLS error, while the tunnel is bound nowhere. The other relay of a tunnel that is bound is tried without an event, and so, after v0.118.0, is a connection refused (`CONNECTION_REFUSED`) by a relay within 15 s of its closing the tunnel's connection with `relay_stopping`: a relay that is stopping refuses new connections until it has drained the ones it closed | `{ relay_addr }` |
| warning | Tunnel '{name}' attempt {N} failed: {error} | Direct-mode retry failed | `{ tunnel_name, attempt }` |
| critical | Tunnel '{name}' failed: {error} | Tunnel task exited with fatal error | `{ tunnel_name }` |
| critical | Tunnel bind rejected by relay: {reason} | HMAC bind token verification failed (`bind authentication failed`): another token is registered for the tunnel, or none is and the relay has `require_bind_auth` on, as after a relay restart until the manager has registered it again. A relay after v0.21.0 with a manager holds such a bind for its authorization instead and refuses it only once its hold has run out (30 s after it authenticated with the manager, 60 s after its start if it has not), or at once when it has no room to hold it. Tried again after 1 s, doubling to 60 s. After v0.118.0 a refusal from a relay within 15 s of its closing the tunnel's connection saying it stops (`relay_stopping`) raises the Warning below instead, and a refusal after that the Critical as before. Raised once for each relay until the tunnel has been up, and by a tunnel that is up, on its other relay, once until it moves or connects anew. Up to v0.117.0 never raised: the edge did not read the refusal, and stayed `connecting` until its connection ended (an edge restart, the relay's disconnect of that edge, or the relay's next stop) | `{ relay_addr }` |
| warning | Tunnel bind refused by a relay that has just restarted: {reason} | After v0.118.0. A relay closed the tunnel's connection saying it stops (`relay_stopping`), and within 15 s refused the tunnel's bind (`bind authentication failed`): a relay with `require_bind_auth` on holds no bind token after its restart until the manager has sent it each tunnel's authorization again. A relay after v0.21.0 with a manager holds such a bind until then and answers it when the authorization comes, so it refuses one this soon only when it has no room to hold it; one with no manager refuses every bind. The edge binds again a second after each refusal, rather than after the doubling wait. A relay that was killed and restarted with its node secret resets the connection instead of closing it, which is not `relay_stopping`, so a refusal after it is the Critical. Raised once until the tunnel has been up, and by a tunnel that is up, on its other relay, once until it moves or connects anew; a refusal from that relay after the 15 s, or from any other relay, is the Critical `Tunnel bind rejected by relay` | `{ relay_addr }` |
| critical | Tunnel '{name}': {N} decrypt failures and zero packets delivered in {W}s — likely tunnel_encryption_key mismatch between edges | AEAD (ChaCha20-Poly1305) decrypt kept failing on inbound tunnel traffic while nothing was delivered across a full window — almost always the two edges hold different `tunnel_encryption_key` values. Emitted once per window | `{ error_code: "tunnel_decrypt_failure", tunnel_name, decrypt_errors_window, packets_delivered_window, window_secs }` |
| warning | Tunnel '{name}': the kernel is dropping datagrams on the carrier socket before the edge reads them (receive buffer overrun) | `kernel_rx_drops` moved within a 10 s window on a native-UDP tunnel: the carrier socket's receive buffer overflowed and the kernel discarded datagrams before the edge read them. SRT/RIST will retransmit what they can, so media may look clean while a share of the wire is wasted, until the loss outgrows the latency budget. Raise `net.core.rmem_max` if the edge has logged that `SO_RCVBUF` was clamped; otherwise the receiving host is not reading fast enough. Raised once per episode — again only after a minute without drops; the message does not change between raises, the numbers are in `details` | `{ error_code: "tunnel_kernel_rx_drops", tunnel_name, dropped_window, dropped_total, window_secs }` |
| warning | Tunnel {tunnel_id}: gateway route {source} via {gateway} dev {interface} not programmed: {error}. The tunnel runs without it… | A relay bond leg, or a native-UDP relay or direct tunnel, with `gateway` / `source` / `interface` set could not have its policy route programmed — the bond routing-table bases refused, no `CAP_NET_ADMIN`, the interface missing, or a netlink error. The route is best-effort, so the tunnel runs on, its packets following the host's own routing, which need not be via that gateway. Raised each time the tunnel starts — for a direct tunnel, each connection attempt, which backs off to one every 30 s while the peer is unreachable; until this release only a log line said so | `{ error_code: "tunnel_gateway_route_failed", tunnel_id, interface, source, gateway, error }` |
| warning | Direct tunnel listener refused a register from {addr}: {why} | A native-UDP **direct-mode** listener refused a `Register` whose PSK token verified. `reason: "slot_held"` — the tunnel is carrying media from a different address, so a replayed token cannot move a live peer (the register PSK is a static `HMAC(tunnel_id, psk)` re-sent in the clear every 5 s, so anyone who observes one can replay it forever). `reason: "unlatchable_source"` — the source address cannot belong to a real peer (port 0, unspecified, multicast, broadcast) and latching it would send the tunnel's return traffic nowhere. **Rate-limited to one report per 12 s hold-down window**, since the path is entirely attacker-driven; `suppressed` counts the refusals hidden since the last report. A `slot_held` refusal is not permanent — a challenger continuously present for 60 s takes the slot, so a hijacked tunnel recovers rather than blacking out for the life of the process | `{ error_code: "tunnel_register_refused", tunnel_id, reason, refused_addr, held_addr, suppressed }` |

A peer that comes and goes does not flood the events page: on one connection at
most four of the three kinds `Tunnel peer disconnected`, `Tunnel removed on
relay` and `Tunnel ready again` are raised at once, and then one every 30 s (a
native-UDP tunnel counts them over its life, its moves included).
What is held back is raised later as what it has come to, within 45 s, so the
last of them says how the tunnel stands. With one exception: an edge that has
bound its removed side again and finds no peer there raises nothing until the
peer is. Its state is `waiting` then, and the last event `Tunnel removed on
relay`.

A native-UDP tunnel whose local port is taken raises the Critical
`port_conflict` of the [unified bind-failure events](#unified-bind-failure-events-port_conflict--bind_failed),
with `"transport": "udp"`, and then `Tunnel '{name}' failed`, and stops, as
every other tunnel kind does, once three more tries a second apart have found
the port taken too (a tunnel a config change replaces lets go of its port a
moment after the new one first tries it); up to v0.117.0 it retried quietly
every second.

**Source**: `src/tunnel/manager.rs`, `src/tunnel/relay_client.rs`, `src/tunnel/udp_relay_client.rs` (the native supervisor), `src/tunnel/native_meet.rs` (when a native tunnel moves)

---

### Manager Connection (`manager`)

A connection attempt or a live session that ends in an error raises one
**"Manager connection lost: …"** Warning, with a constant message per kind of
loss and the specifics in `details`: `error_code` (below), `reason` (the
edge's own description, naming the stage that failed — the same text the
edge logs as `Manager connection to {url} failed: {reason}`) and `url` (the
manager URL that attempt dialled, without any userinfo, query or fragment).
The manager coalesces events on their message and keeps the first
occurrence's `details`, which is why the message varies with the kind: each
kind keeps its own row and count. A clean end of an authenticated session — a
close frame, the end of the stream, or a write that fails under a broken
connection — raises nothing; the edge logs it and dials again 5 s later. The
same close before the auth reply is a `manager_connection_error`. Events raised while the link is
down are queued and reach the manager once the next session authenticates.

| Severity | Message | Trigger | `details.error_code` |
|----------|---------|---------|----------------------|
| info | Connected to manager | The manager answered the auth frame with `auth_ok` or `register_ack` | — |
| warning | Manager connection lost: connection settings refused | The settings cannot be used as they stand: a URL that is not `wss://` or cannot be parsed, `accept_self_signed_cert` without `BILBYCAST_ALLOW_INSECURE=1`, or a `cert_fingerprint` verifier that could not be built | `manager_link_settings` |
| warning | Manager connection lost: could not reach the manager | The dial failed outright: the DNS lookup failed or returned nothing, every resolved address refused the TCP connect, or TLS or the HTTP upgrade failed (certificate rejected, fingerprint mismatch, an answer other than `101`) | `manager_dial_failed` |
| warning | Manager connection lost: dial timed out | The dial did not finish within 30 s; `reason` names the stage that was still running — DNS lookup, TCP connect, or TLS/WebSocket upgrade | `manager_dial_timeout` |
| warning | Manager connection lost: handshake timed out | The auth frame could not be written within 10 s, no auth reply came within 10 s, or the whole handshake did not get an auth reply within 60 s | `manager_handshake_timeout` |
| warning | Manager connection lost: authentication refused | The manager answered `auth_error` (after the Critical below) | `manager_auth_rejected` |
| warning | Manager connection lost: unexpected reply | The auth reply was a frame other than text or close (binary, say), not JSON, or not one of `auth_ok` / `register_ack` / `auth_error` | `manager_protocol_error` |
| warning | Manager connection lost: connection error | The connection broke: a WebSocket error during auth or the session (a reset, a protocol violation), or the connection closed during auth — a close frame or the end of the stream | `manager_connection_error` |
| warning | Manager connection lost: manager went silent | Nothing heard from the manager for longer than the limit its pings set: `max(90 s, 4 × the median of its last 8 ping intervals)`, each interval counted as at most 300 s. Unarmed until the session's first ping, so a manager that never pings is never dropped for being quiet | `manager_silent` |
| warning | Manager connection lost: manager stopped reading | One write to the manager (any frame, the first health frame included) did not complete in 300 s — the manager stopped draining the connection. Independent of the pings, so it also covers the window before the first ping and a manager that never pings | `manager_write_stalled` |
| critical | Manager authentication failed: {reason} | Auth rejected by the manager. After a `rotate_secret` the manager did not store (its acknowledgement written but read too late, or its database write failed), the next reconnect raises this once, with the new secret, before the edge falls back to the previous one | — |
| info | Node authentication secret rotated and persisted | `rotate_secret` saved the new secret to `secrets.json` and its acknowledgement was written to the connection. The next authentication presents the new secret | — |
| warning | Node credentials could not be saved | `details.during` says what: `rotate_secret` — the new secret could not be written to `secrets.json`, so the rotation was **refused** (`success: false`, `config_persist_failed`) and the manager and the edge both keep the old one (a secret `secrets.json` took is acknowledged even if `config.json` then could not be rewritten: `secrets.json` alone decides what a restart presents); `rotation_rollback` — a rotation's acknowledgement never left, and the previous secret could not be put back on disk, so a restart before the next authentication would present the new one, which the manager never stored; `fallback_accepted` — the manager accepted a fallback secret after a rotation, and it could not be written, so the edge is connected but a restart would present the secret the manager refused; `registration` — the node ID and secret the manager issued at registration could not be written to `secrets.json`, so the edge is connected and keeps them in its running config, but a restart before the next successful config save would present the spent registration token. `details.reason` carries the write error | `manager_credentials_not_saved` |

**Source**: `src/manager/client.rs`, `src/manager/link.rs`

---

### NMOS Registry Client (`nmos_registry`)

Surfaced by the IS-04 registration client (`src/api/nmos_registration.rs`) when
the edge is configured to push to an external NMOS registry — see
[`docs/nmos.md`](nmos.md) ("Registration Client"). All four events carry
`details.error_code` so the manager UI can colour-code the rows and operators
can grep on a stable string.

| Severity | Message | Trigger | `details.error_code` |
|----------|---------|---------|----------------------|
| info | `Registered with NMOS registry <url>` | First successful POST of the node resource on (re-)registration. | `nmos_registered` |
| warning | `NMOS heartbeat to <url> returned HTTP <status> — re-registering` | Heartbeat returned non-2xx (typically `404` because the registry expired the node). The client falls back to the registration phase on the next tick. | `nmos_heartbeat_lost` |
| critical | `NMOS registration of <type> at <url> failed: HTTP <status> <error>` | A registration POST returned 4xx/5xx. The client retries with exponential backoff. | `nmos_registration_failed` |
| warning | `NMOS registry <url> unreachable: <error>` | Network / DNS / TLS error reaching the registry. The client retries with exponential backoff. | `nmos_registry_unreachable` |

### Cellular uplink events (`cellular`)

Surfaced by the cellular telemetry poller (`src/util/cellular`) for mobile
uplinks (a USB/PCIe modem via ModemManager, or a RutOS router the edge polls).
Node-level (no `flow_id`); all carry `details.error_code` + `details.interface`.
Debounced so a flapping link doesn't spam the feed. See
[`docs/cellular.md`](cellular.md).

| Severity | Message | Trigger | `details.error_code` |
|----------|---------|---------|----------------------|
| info / warning | `cellular uplink '<iface>' registration <from> → <to>` | Registration state transition. Warning when the new state is `denied` / `sim_missing` / `sim_pin_required`, else info. | `cellular_registration_changed` |
| warning | `cellular uplink '<iface>' signal degraded (<n>/5 bars)` | Bars drop to ≤ 1 (enter the degraded state; hysteresis). | `cellular_signal_degraded` |
| info | `cellular uplink '<iface>' signal recovered (<n>/5 bars)` | Bars climb back to ≥ 3 (leave the degraded state). | `cellular_signal_recovered` |
| warning | `cellular uplink '<iface>' unreachable` | A RutOS poll has failed 3 cycles in a row. | `cellular_uplink_unreachable` |
| info | `cellular uplink '<iface>' reachable again` | A RutOS poll succeeds after being unreachable. | `cellular_uplink_recovered` |
| warning | `cellular uplink '<iface>' is <state> with no keep-alive daemon …` | A modem source is `disabled`/`searching` for 3 cycles with no host keeper running, so it can't be woken from the UI. Provision `bilbycast-cellular-modem.service`. Also carries `details.state`. | `cellular_keeper_missing` |

### Starlink dish events (`starlink`)

Surfaced by the Starlink telemetry poller (`src/util/starlink`) for an interface
that egresses over a Starlink terminal (the edge polls the dish's local gRPC).
Node-level (no `flow_id`); all carry `details.error_code` + `details.interface`.
Debounced so a flapping link doesn't spam the feed. See
[`docs/starlink.md`](starlink.md).

| Severity | Message | Trigger | `details.error_code` |
|----------|---------|---------|----------------------|
| info / warning | `starlink uplink '<iface>' <from> → <to>` | Dish connectivity-state transition. Warning when the new state is `unknown` (an unmapped dish state), else info. A dish that stops responding surfaces via `starlink_uplink_unreachable`, not as an offline transition here. Carries `details.from` / `details.to`. | `starlink_state_changed` |
| warning | `starlink uplink '<iface>' obstructed` | The dish reports a current sky obstruction (enter; hysteresis). Carries `details.obstruction_fraction`. | `starlink_obstructed` |
| info | `starlink uplink '<iface>' obstruction cleared` | The obstruction clears and the rolling fraction is low. | `starlink_obstruction_cleared` |
| warning | `starlink uplink '<iface>' alert: <name>` | A dish hardware alert (e.g. `thermal_throttle`, `motors_stuck`) becomes active — once per newly-raised alert. Carries `details.alert`. | `starlink_alert` |
| warning | `starlink uplink '<iface>' unreachable` | The dish gRPC poll has failed 3 cycles in a row. | `starlink_uplink_unreachable` |
| info | `starlink uplink '<iface>' reachable again` | The dish poll succeeds after being unreachable. | `starlink_uplink_recovered` |

### Configuration (`config`)

| Severity | Message | Trigger |
|----------|---------|---------|
| info | Configuration updated | Config applied via manager command |
| warning | Failed to persist configuration: {error} | Config write to disk failed after update |

**Source**: `src/manager/client.rs`

### System Resources (`system_resources`)

| Severity | Message | Trigger |
|----------|---------|---------|
| warning | CPU usage {value}% exceeds warning threshold {threshold}% | CPU stays above warning threshold for grace period |
| critical | CPU usage {value}% exceeds critical threshold {threshold}% | CPU stays above critical threshold for grace period |
| warning | RAM usage {value}% exceeds warning threshold {threshold}% | RAM stays above warning threshold for grace period |
| critical | RAM usage {value}% exceeds critical threshold {threshold}% | RAM stays above critical threshold for grace period |
| warning | {metric} usage recovered below critical, still above warning | Metric drops below critical but remains above warning |
| info | {metric} usage returned to normal | Metric drops below warning threshold |

**Details**: `{ "metric": "cpu"|"ram", "current_percent": float, "warning_threshold": float, "critical_threshold": float }`

**Source**: `src/engine/resource_monitor.rs`

| Severity | Message | Trigger | Details |
|----------|---------|---------|---------|
| warning | Flow '{id}' creation blocked: system resources critical | Flow creation rejected because `critical_action` is `"gate_flows"` and a metric is in critical state | `{ flow_id }` |
| warning | Hot-add of input '{input_id}' to flow '{flow_id}' blocked: system resources critical | An `add_input` (WS, or the `update_flow` / `update_config` diff) to a running flow while flow starts are gated as above | `{ error_code: "input_resource_critical", flow_id, input_id }` |
| warning | Update of input '{input_id}' blocked: it restarts flow '{flow_id}', and flow starts are gated while system resources are critical | The `update_input` WS command (or `PUT /api/v1/inputs/{input_id}`) edited an input of a running flow while starts are gated as above. Applying it means restarting the flow, and the gate would refuse that restart and the rollback alike, leaving the flow down — so the flow is not touched, the edit is not persisted, and the command fails with `command_ack.error_code: "input_resource_critical"` (HTTP 409 on REST), the code a gated hot-add (`add_input`) already refuses with. Source: `src/manager/client.rs` (`restart_flow_for_input_update`) | `{ error_code: "input_resource_critical", flow_id, input_id }` |

**Source**: `src/engine/resource_monitor.rs`, `src/engine/manager.rs`

Requires `resource_limits` config block. When `critical_action` is `"gate_flows"`, new flow creation is rejected while any metric is in the critical state. Events fire on state transitions with a configurable grace period (default 10 seconds) to avoid flapping.

#### HW encoder / decoder oversubscription

| Severity | Message | Trigger |
|----------|---------|---------|
| warning | Flow '{id}' caused {family} encoder oversubscription: {in_use} sessions in use, {max} probed at startup. Reduce HW transcodes or restart on a host with more capacity. | A new flow's HW `video_encode` outputs push the per-family in-use count above the startup-probed `max_sessions`. Soft warning only — the flow still starts. |
| warning | Flow '{id}' caused {family} decoder oversubscription: {in_use} sessions in use, {max} probed at startup. Drop a HW-decoded display output or restart on a host with more capacity. | A new flow's HW **decode** sessions (NVDEC / QSV / VAAPI / RKMPP — transcode-input decode or a HW-decoded display output) push the per-family in-use count above the startup-probed `max_sessions`. Soft warning only — the flow still starts. |

**Details** (encoder): `{ error_code: "hw_encoder_oversubscribed", family: "nvenc"|"qsv"|"amf"|"vaapi"|"rkmpp", role: "encoder", in_use: u32, max_sessions: u32, flow_id }`

**Details** (decoder): `{ error_code: "hw_decoder_oversubscribed", family: "nvdec"|"qsv"|"vaapi"|"rkmpp", role: "decoder", in_use: u32, max_sessions: u32, flow_id }`

**Source**: `src/engine/manager.rs::create_flow` → `emit_hw_oversubscribe_warnings`. The probed-max-sessions number comes from `engine::hardware_probe::probe_encoder_session_limits` / `probe_decoder_session_limits` at startup (the 1080p tier probes up to 32 sessions, the 4K tier up to 8; see [`docs/configuration-guide.md`](configuration-guide.md#capacity--resource-budget) and the `tuning.probe_session_limits=false` opt-out). Soft warning matches the existing modal `updateResourceImpact` 80/100 % units pattern — the alarm tells the operator to fix it without blocking flow creation.

### Remote upgrade (`upgrade`)

Surface for the `upgrade_binary` lifecycle. Manager UI gates the per-node "Upgrade" button on the `"upgrade"` capability bit; older edges that predate this surface never see the controls.

**Events** — the whole of what the `upgrade` category actually emits. Seven
codes. Five are progress signals; the other two are failures:
`upgrade_rolled_back`, which comes from the boot watchdog after the fact, and
`upgrade_preflight_failed`, the one *staging* failure that is an event as well
as a `command_ack` code. Every other staging failure becomes an `UpgradeError`
that the `upgrade_binary` WS arm maps straight onto `command_ack.error_code`
without touching the event sender. The preflight refusal is raised as well
because it comes after the download, when the manager has normally stopped
waiting for the ack: it waits 10 s, answers the operator `requested` past that
and only logs an ack that comes later. The event is what reaches the node's
upgrade status (the manager records it `failed`, `update_error =
upgrade_preflight_failed`) and a group rollout's verdict.

| Severity | Error code | Trigger |
|----------|------------|---------|
| info | `upgrade_started` | Manager command accepted, staging begins. Carries `from_version`, `to_version`, `channel`, `arch`, `variant`. |
| info | `upgrade_downloaded` | Manifest verified + tarball downloaded + SHA-256 matched. Carries `to_version`, `size_bytes`. |
| info | `upgrade_staged` | Tarball extracted, symlink swapped. Edge is about to drain flows + exit for systemd respawn. |
| info | `upgrade_completed` | New binary booted + authenticated to manager + healthy for `boot_health_window_secs`. Status flipped to `stable`. Carries `healthy_seconds`. |
| info | `upgrade_staged_manual` | `manual_only = true` — tarball is on disk under `versions/<v>/` but the symlink swap is deferred until a SIGUSR1. |
| warning | `upgrade_preflight_failed` | The new binary did not start on this host, so it was not installed and the node stays on the version it runs (the `command_ack` code of the same name, below, says when and why). The message is the refusal's, quoting the loader. Carries `from_version`, `to_version`, `channel`, `arch`, `variant`. Raised by edges after v0.118.0. |
| critical | `upgrade_rolled_back` | Boot watchdog reverted the symlink to `previous` after `max_boot_attempts` failed boots, **or** the new binary failed to authenticate within `boot_health_window_secs`. Carries `from_version`, `to_version`. |

Up to v0.118.0 there was a seventh, a code-less Warning `Manager requested
cross-arch install: arch={arch}, host={host}`, raised as the node went on to
install another arch's build because the command named it. That build never
started, and the node stayed down on it (bilbycast-edge#216). The command is
now refused instead (`upgrade_arch_mismatch` below), and the Warning is gone.

**Details**: `{ error_code, from_version, to_version, channel, arch, variant, … }` (fields populated according to the lifecycle stage).

**`command_ack` error codes** — these are `UpgradeError` codes returned to
the operator on the `command_ack` for `upgrade_binary`. **None of them but
`upgrade_preflight_failed` is ever emitted as an event**, so a manager alarm
rule keyed on another will never fire; they are visible on the command result
and in the node's log, nowhere else — and since the manager stops waiting for
the ack after 10 s, the ones that come after the download (`upgrade_checksum_mismatch`,
`upgrade_extract_failed`, `upgrade_disk_full`, a tarball `upgrade_network_error`)
usually only in its log.

| Error code | Trigger |
|------------|---------|
| `upgrade_signature_invalid` | The Sigstore bundle did not parse, its certificate does not chain to a trusted Fulcio CA, or the manifest signature does not verify under the certificate's key. |
| `upgrade_identity_not_allowed` | Bundle was signed but the cert's identity claims (issuer / repo / workflow / ref) do not match the compiled-in `ALLOWED_SIGNERS` allowlist. The actual identity claims are logged for forensic review. Every edge from v0.105.0 to v0.114.0 raises this against **every genuine release**: it read the repository from the wrong certificate extension (older edges fail earlier, with `upgrade_signature_invalid`). Move such an edge to a fixed release once by hand with `install-edge.sh --upgrade-installer`; see [upgrade.md](upgrade.md). |
| `upgrade_rekor_invalid` | The bundle's Rekor entry is missing, was logged outside the certificate's validity window, does not bind this manifest and certificate, or carries a Signed Entry Timestamp that no trusted Rekor key verifies. Edges up to v0.117.0 report this as `upgrade_signature_invalid`; the code is the verifying edge's, the one being upgraded. |
| `upgrade_disabled` | Edge received `upgrade_binary` while `upgrades.enabled = false`. The command is rejected. |
| `upgrade_channel_not_allowed` | Edge received `upgrade_binary` for a channel not in `upgrades.allowed_channels`. |
| `upgrade_version_too_old` | Requested version is below `min_version` or further back than `rollback_grace`. |
| `upgrade_sequence_too_old` | Manifest's `sequence` is `≤` the last installed sequence — replay defence. |
| `upgrade_in_progress` | A second `upgrade_binary` arrived while the first was still staging. |
| `upgrade_url_invalid` | Manifest tarball URL host is not in the upgrade host whitelist (`github.com` + the `*.githubusercontent.com` release-asset CDN). |
| `upgrade_checksum_mismatch` | Downloaded tarball SHA-256 did not match the value in the verified manifest. |
| `upgrade_extract_failed` | Tarball extracted but the binary couldn't be located, hoisted, or made executable. |
| `upgrade_preflight_failed` | The staged binary was run once with `--help` before `current` moved, and did not exit 0 within 30 s: the kernel would not execute it (`ENOEXEC`, another CPU's binary; `ENOENT`, its dynamic loader absent), the loader refused it (a missing shared library such as `librockchip_mpp.so.1`, a `GLIBC_x.y` this host's glibc lacks — exit 127 / 1), it exited with any other status or a signal, or it hung. The message says which and quotes the first 512 characters of its stderr. Nothing was installed: the staging directory is removed, `current` is untouched and the node runs on. Raised as a Warning event too (above). A check that could not be made at all — its stderr file not created, the child not waited on — is not this code but an ordinary staging failure, `upgrade_disk_full` for a full disk, else `upgrade_extract_failed`. Edges up to v0.118.0 do not preflight; they switched to such a binary and stayed down on it, past the boot watchdog, which runs inside it (bilbycast-edge#216). |
| `upgrade_disk_full` | `ENOSPC` while extracting. |
| `upgrade_network_error` | Manifest, bundle, or tarball fetch failed after retries — or Sigstore's trust root could not be loaded through its TUF repository (`tuf-repo-cdn.sigstore.dev` unreachable, or what it served did not verify), in which case the release itself was never checked and the message names the trust root. Edges up to v0.117.0 report a trust root that did not load as `upgrade_signature_invalid` (`Sigstore Fulcio + Rekor verification failed`); the code is the verifying edge's, the one being upgraded. |
| `upgrade_arch_mismatch` | The command named a `target_arch` other than this node's own, or the manifest carries no artefact for the host's `(arch, variant)` tuple. A node installs only the build it runs: an override is refused before anything is fetched, a missing artefact once the manifest has verified. Up to v0.118.0 an arch override was installed, with the code-less Warning above. |
| `upgrade_variant_mismatch` | The command named a `variant` other than the one this build is (`rockchip`, `full`, or `default` for a build with neither RKMPP nor x264 / x265); refused before anything is fetched. Up to v0.118.0 nothing produced this code: a variant override was installed as given. The manager no longer sends `target_arch` or `variant` (it refuses both, `upgrade_override_unsupported`); an older manager, or any other client of the WS protocol, can. |
| `upgrade_version_invalid` | The requested version — or the edge's own current version — did not parse as valid semver. |
| `upgrade_manifest_invalid` | The fetched `manifest.json` was not valid JSON, or failed the `(version, channel, "edge")` cross-check. |

**Source**: `src/upgrade/mod.rs::error_codes` for the strings
(`check_requested_artefact` refuses an override; `apply.rs::preflight` runs the
staged binary); the events come from `src/upgrade/mod.rs` (started /
downloaded / staged / staged_manual, and `UpgradeCoordinator::staging_failed`
for preflight_failed) and `src/upgrade/watchdog.rs` (rolled_back / completed)
only — `verify.rs`, `download.rs` and `apply.rs` emit nothing. The full operator-facing
trust model and runbook live in [`docs/upgrade.md`](upgrade.md).

### MXL (Media eXchange Layer) (`flow`)

Lifecycle + format events for MXL inputs / outputs. Gated by the `mxl` Cargo feature (default off). The manager UI surfaces these events only when an edge advertises one of `mxl-video` / `mxl-audio` / `mxl-anc` on `HealthPayload.capabilities`. See [`docs/mxl-integration-plan.md`](mxl-integration-plan.md) for the integration plan and [`bilbycast-mxl-rs/CLAUDE.md`](../../bilbycast-mxl-rs/CLAUDE.md) for the build prereq footprint.

**Every MXL code below is interpolated into the event *message*, not into
`details`.** All of them are raised with the plain `event_sender.emit(…)` under
category `flow` with no `details` payload at all, so `details.error_code` is
empty for the whole MXL surface — an alarm rule keyed on `error_code` will
never fire on one. Match on the message text (`(error_code: mxl_…)`), and note
that `mxl_reader_opened` is the one code written **without** the `error_code:`
prefix — its message reads `(mxl_reader_opened)`.

| Severity | Error code | Trigger |
|----------|------------|---------|
| critical | `mxl_domain_unavailable` | An MXL **input** spawns on a host whose boot libmxl probe found nothing (`engine::flow::spawn_mxl_unavailable`). The task emits and then parks on the input's cancel token. The **output** path returns the same string from `anyhow!` instead, so it reaches the operator as a `command_ack` error, not as an event. |
| critical | `mxl_feature_disabled` | An MXL **input** is configured on a binary built without the `mxl` Cargo feature. Same shape as above: the output arm `bail!`s the same string onto `command_ack` rather than emitting. |
| critical | `mxl_attach_failed` | `attach_instance` on the configured `domain_path` failed. Raised on every essence, input and output (`mxl_io.rs`, `mxl_video_io.rs`). |
| critical | `mxl_reader_open_failed` | `create_flow_reader` (audio `SamplesReader` / ANC `GrainReader`) failed to open the MXL flow. |
| info | `mxl_reader_opened` | Reader opened successfully. Written without the `error_code:` prefix. |
| critical | `mxl_writer_open_failed` | `create_flow_writer` failed on an MXL output. |
| critical | `mxl_writer_kind_mismatch` | The writer opened but would not convert to the essence's concrete writer (`to_samples_writer` / `to_grain_writer`) — the MXL flow on the bus is a different kind from the one configured. |
| info | `mxl_writer_opened` | Writer opened successfully. Message carries `was_created=…`, i.e. whether this edge created the MXL flow or attached to an existing one. |
| warning | `mxl_audio_no_encode_set` | An MXL audio **input** has no `audio_encode`. Float32 PCM samples are consumed and drained but not republished onto the broadcast channel; set `audio_encode` to bridge into a TS-carrying flow. Raised once at input start. |
| warning | `mxl_audio_decode_pending` | An MXL audio **output** is scaffolded only — broadcast TS audio is consumed but not yet decoded to Float32 PCM onto the MXL bus. Raised once at output start. |
| critical | `mxl_video_no_media_codecs` | An MXL video input or output on a binary built without `media-codecs`. The V210↔compressed bridge needs the codec layer. |
| critical | `mxl_video_encode_config_failed` | The MXL video input's `video_encode` config was rejected before the encoder opened. |
| critical | `mxl_video_encode_failed` | The encoder failed to open on the MXL video input's first frame; the reader loop breaks. |

**Details**: none — see the note above the table. The `domain_path` / flow name / essence are carried in the message prefix (`{ctx}`) instead.

**Source**: `src/engine/mxl_io.rs` (audio + ANC), `src/engine/mxl_video_io.rs` (video) and `src/engine/flow.rs::spawn_mxl_unavailable`. The boot probe in `src/main.rs` emits **nothing** — success and miss are both `tracing::info!` only; the probe's outcome becomes operator-visible when a flow tries to spawn an MXL input. The M1/M2/M3 milestone framing this section used to carry is stale: all six `input_mxl_*` / `output_mxl_*` modules plus `mxl_io.rs` and `mxl_video_io.rs` shipped, and `spawn_single_input` / `start_output` dispatch to them.

Five codes this section listed historically — `mxl_ptp_required`, `mxl_input_not_wired`, `mxl_output_not_wired`, `mxl_format_unsupported` and `mxl_grain_drop` — were **never implemented**: no emitter, no `anyhow!`, nothing anywhere under `src/`. `mxl_domain_not_tmpfs` is the same, and worse: the tmpfs check exists (`engine::mxl::domain::is_tmpfs` at boot) but only logs, while a rustdoc on the config field still promises the Warning event. There is also no MXL `master_clock` / PTP rule in `src/config/validation.rs`, so nothing enforces what `mxl_ptp_required` described.

---

## Manager-Generated Events

In addition to events sent by the edge, the manager itself generates these events when an edge connects or disconnects:

| Severity | Category | Message | Trigger |
|----------|----------|---------|---------|
| info | connection | Node connected to manager | Edge successfully authenticates |
| warning | compatibility | Node WS protocol version is older / newer than the one this manager speaks with edge nodes | The edge's auth `protocol_version` differs from the manager edge driver's (`WS_PROTOCOL_VERSION`, 4). An older edge is told "Upgrade the node", a newer one "Upgrade the manager". Up to manager v0.93.0 the message was "Node WebSocket protocol version (X) differs from manager (Y). Consider upgrading." |
| critical | connection | Node disconnected from manager | Edge WebSocket closes |

These are generated server-side in `bilbycast-manager/crates/manager-server/src/ws/node_hub.rs`.

---

## Event Categories Summary

| Category | Count | Description |
|----------|-------|-------------|
| `flow` | unaudited | Flow lifecycle (start/stop/fail, output add/remove, input/output CRUD including update, media-player start/source-failed/playlist-exhausted/pacer-lagging/pacer-recovered) + source PCR/PTS/DTS discontinuity + PID-bus PID cap reached (`pid_bus_pid_cap_reached`) + AC-4 on a display output (`display_audio_ac4_undecodable` — category is `flow`, not `display`) + multiviewer wall stopped / tile self-reference / tile source missing (`multiviewer` builds) + config-only output detach (`output_detached_without_runtime_removal`) + the two config-diff restart failures (message-only, no `error_code`) + the two `update_input` restart outcomes (`input_update_flow_restart_failed`, `input_update_rollback_failed`) |
| `bandwidth` | 4 | Per-flow bandwidth monitoring (alarm, block, recovery) |
| `srt` | 21 | SRT input and output connection state (now with structured details), including each SMPTE 2022-7 leg attaching, a leg slow to connect and a listener leg's stale accept, on inputs and outputs, a 2022-7 output caller leg that cannot reach its peer, a bonded caller output that can open no member (`srt_bond_connect_failed`), an input re-settling its payload format (`srt_payload_format_changed`), and a socket-group bond's members (`srt_bond_member_down`, `srt_bond_member_restored`, `srt_bond_source_not_applied`) |
| `redundancy` | 9 | SMPTE 2022-7 dual-leg status + raw-TS active-leg failover (`redundancy_failover_mode`) + leg SSRC mismatch (`redundancy_ssrc_mismatch`) + an RTP input's buffered-merger leg health (`redundancy_leg_dropped`, `redundancy_leg_recovered`, `redundancy_both_legs_down`) + a 2022-7 SRT output's lost leg (`redundancy_output_leg_lost`, output-scoped) |
| `rtmp` | 3 + 9 | RTMP publisher connections (input) + output connection lifecycle, `codec_needs_encode`, `audio_codec_unpublishable` and `aac_channel_layout_missing` (all output-scoped) |
| `rtsp` | 6 | RTSP input state (now with structured details), a session that plays but delivers no media (`rtsp_no_media`, once per episode) and its media returning (`rtsp_media_restored`), a URL the input can never play (`rtsps_unsupported`, `rtsp_url_unparseable`) and a password the URL parser may misread (`rtsp_userinfo_misread`) |
| `hls` | 2 | HLS output failures |
| `webrtc` | 21 | WHIP/WHEP session lifecycle + `codec_needs_encode` (output-scoped from edge 0.113.0; HEVC and audio cases added) + `webrtc_negotiation_panic` + `opus_layout_unsupported` + `webrtc_no_h264` + `webrtc_setup_timeout` + `audio_codec_unpublishable` and `aac_channel_layout_missing` (output-scoped) + `whep_answer_unusable` |
| `audio_encode` | 11 | Audio encoder lifecycle — ffmpeg sidecar (RTMP/HLS/WebRTC) + in-process TsAudioReplacer (SRT/RIST/RTP/UDP) |
| `video_encode` | unaudited | Video transcoder lifecycle (started / failed) on the TS, RTMP, WebRTC and CMAF re-encoders, plus `video_encode_interlace_unavailable` (TS outputs and inputs; RTMP / CMAF from edge 0.113.0) and `video_encode_fps_mismatch` (TS outputs and inputs, a WS event from edge 0.113.0) |
| `tunnel` | 17 | Tunnel connection state (now with structured details), failover and failback (QUIC, and native UDP with `transport` / `reason`), what the relay says of a tunnel that is up (the peer gone, this edge's side removed, ready again) + AEAD decrypt failure (`tunnel_decrypt_failure`) + direct-listener register refusal (`tunnel_register_refused`) + carrier-socket kernel receive drops on a native-UDP tunnel (`tunnel_kernel_rx_drops`) + a gateway route a tunnel could not program (`tunnel_gateway_route_failed`) |
| `manager` | 13 | Manager WebSocket connection: connected, the nine `Manager connection lost` kinds, authentication refused, a secret rotated, credentials not saved |
| `config` | 8 | Configuration changes, the three stale-environment-variable kinds (`deprecated_env_var`), `tuning_requires_restart`, and a bond routing-table base that is not a whole number as written (`bond_rt_base_unparseable`) or is refused (`bond_rt_base_refused`) |
| `master_clock` | 2 | Source-PCR PLL lock-state transitions (fallback to wallclock, recovery) |
| `system_resources` | 11 | CPU/RAM threshold monitoring + flow creation gating + the gated refusals of an input hot-add and of an input update that would restart a flow (both `input_resource_critical`) + HW encoder/decoder oversubscription (`hw_encoder_oversubscribed` / `hw_decoder_oversubscribed`) |
| `rtp` | 3 | RTP input listening, single-leg and each leg of a 2022-7 input (a failed bind rides `port_conflict` / `bind_failed`) |
| `udp` | 1 | UDP input listening (a failed bind rides `port_conflict` / `bind_failed`) |
| `rist` | 5 | RIST Simple Profile connection lifecycle: an input listening (single or 2022-7) or lost, an output connected or exited with an error. Message-only, and listed in no table here; its `interface_binding` refusals are under [Per-NIC Interface Binding](#per-nic-interface-binding) |
| `bond` | 14 | Bonded input/output — per-path alive/dead, bond-aggregate degraded/down/recovered, session reset (`bond_session_reset`), socket rebuild (`bond_path_rebuilt`), interface lost (`bond_interface_lost`), MTU-budget exceedance (`bond_payload_exceeds_mtu`), leg reconnecting (`bond_leg_reconnecting`), a relayed leg's move between its relays (`bond_leg_relay_moved`), per-leg diagnosis (`bond_leg_diagnosis`), protocol-version mismatch (`bond_protocol_version_mismatch`), ingress-dejitter ignored (`bond_ingress_dejitter_ignored`). **Note:** the shared-leg broker's `bond_leg_oversubscribed` / `_cleared` + `bond_leg_admission_pressure` ride category `bonding`, and `bond_legs_unencrypted` and `bond_gateway_route_lost` ride category `media` — see the Bonding section |
| `ptp` | — | SMPTE ST 2110 PTP slave clock state changes (Phase 1) |
| `network_leg` | 4 | SMPTE 2022-7 Red/Blue leg-up + active-leg switch. Leg **loss / recovery** is not here — it rides `redundancy` |
| `nmos` | — | NMOS IS-04 / IS-05 / IS-08 controller activity (Phase 1) |
| `nmos_registry` | 4 | IS-04 registration client lifecycle (registered, heartbeat lost, registration failed, registry unreachable) |
| `scte104` | — | SCTE-104 splice events parsed from ST 2110-40 ANC (Phase 1) |
| `sdi` | 28 | Native SDI (DeckLink) capture **and** playout lifecycle — signal lost/restored, raster or chroma the mode cannot carry, device open refused / lost, a card that stops draining scheduled frames, audio that stops scheduling. `sdi-decklink` feature. See the [SDI section](#sdi-sdi-sdi-decklink-feature) |
| `cmaf` | 24 | CMAF / CMAF-LL output lifecycle + origin upload failures + CENC init + scrub-thumbnail capture + `audio_codec_unpublishable`, `aac_channel_layout_missing`, `aac_config_changed`, `cmaf_no_random_access` and `cmaf_random_access_found` (output-scoped). See the [CMAF section](#cmaf--cmaf-ll-output-cmaf) |
| `media` | 12 | Bonded input/output spawn + socket-rebuild failures (Critical), a keyed bond with a RIST leg refused at its start (`bond_rist_leg_unencrypted`, Critical), the gateway route lost and not re-programmed (`bond_gateway_route_lost`), bond start/stop (Info) and the unencrypted-legs warning (`bond_legs_unencrypted`) — `src/engine/{input,output}_bonded.rs`. Kept distinct from `bond`, which carries the per-path telemetry; see the Bonding section |
| `flow_group` | 3 | Flow-group start rollback / started / stopped. See the [Flow groups section](#flow-groups-flow_group) |
| `standby` | 1 | Standby listener post-bind failure. See the [Standby listeners section](#standby-listeners-standby) |
| `port_conflict` | — | EADDRINUSE at a runtime bind site, or an internal collision between two configured entities. See [Unified bind-failure events](#unified-bind-failure-events-port_conflict--bind_failed) |
| `bind_failed` | — | Every other bind failure (permission denied, no such device, multicast group rejected). Same section as `port_conflict` |
| `display` | — | Local-display (HDMI / DisplayPort + ALSA) output lifecycle and runtime health. See [Display-output events](#display-output-events-display) |
| `replay` | — | Replay-server recording + playback lifecycle, disk pressure, crash recovery, filmstrip. See [Replay-server events](#replay-server-events) |
| `upgrade` | 7 | Remote binary upgrade lifecycle. See the [Remote upgrade section](#remote-upgrade-upgrade) — of the failure codes there only `upgrade_preflight_failed` is an event as well as a `command_ack` code |
| `cellular` | 6 | Cellular uplink telemetry (modem / RutOS). See [Cellular uplink events](#cellular-uplink-events-cellular) |
| `starlink` | 6 | Starlink dish telemetry. See [Starlink dish events](#starlink-dish-events-starlink) |
| **Total** | **255** | The numbered rows above; `flow`, `video_encode` and the rows marked — are not in it |

**What the Count column counts.** Each number was recounted against the code
on 2026-10-31: the events this document's tables list for that category (a
message raised at two severities is one row; one a table splits per leg is a
row per leg), or, for `rist`, `media` and `network_leg`, which no table lists
row by row, the distinct events the code raises. **Total** sums the numbered
rows. `flow` and `video_encode` are still *unaudited* — `flow`'s emitters mix
structured `error_code` events and message-only lifecycle events across the
tree — and the rows marked — are not counted either. `src/manager/events.rs::category`
declares 36 constants, and the broker's `bonding` is raised as a plain string,
so read the table as a directory, not as a generated index, and the
Description column as the authoritative part of each row.

The code also raises events no table here lists, and the counts leave them out:
the SRT bonded input and output lifecycle (`SRT bonded input connected
(caller)` / `(listener)`, `accept failed`, `connection failed`, `disconnected,
reconnecting`, and the output's `connected` / `disconnected`) and the SRT
input's `ingress_delay_ms`-over-latency warning (`srt`); the flow-group and
essence-flow persistence events (`config`); `manager binary frame too short`
(`manager`); the RTMP and WebRTC `audio_encode` lifecycle messages beyond the
rows above (`audio_encode`); and the local display's decode fallbacks
(`display_hw_decode_*`, `display_*_prime_export_failed`,
`display_unsupported_pixfmt`), which ride `system_resources` and are listed in
the [Display section](#display-output-events-display).
Until 2026-10-31 the Total read 118, a figure the column had long stopped
summing to; `rtp` and `udp` also counted a bind-failure row that nothing raises
under them, and `bond` counted `bond_gateway_route_lost`, which rides `media`.

### Phase 1 ST 2110 categories

The four `ptp` / `network_leg` / `nmos` / `scte104` categories are
defined in `src/manager/events.rs` as part of the SMPTE ST 2110 work.
Producers wire them in step 9 of the Phase 1 plan; the categories are
declared up-front so the manager UI's category icons and filter
dropdown render them as soon as the first event arrives. Severity
mapping:

| Category | Typical severity | Triggers |
|----------|------------------|----------|
| `ptp` | info / warning / critical | Lock state — **message-only, no `error_code`**: filter on `details.lock_state`, which takes six values, not five: `acquiring` (Info), `locked` (Info), `holdover` (Warning), `master` (Warning — this node is the grandmaster), `unknown` (Warning — the reporter returned a state we don't model) and `unavailable`, whose severity is state-dependent: **Info** on first sight (ptp4l simply isn't running yet) but **Critical** when the previous state was `locked` or `holdover`. Details also carry `domain`, `offset_ns`, `mean_path_delay_ns`, `grandmaster_id`. There are no `ptp_acquiring` / `ptp_lock_acquired` / `ptp_lock_lost` / `ptp_holdover` / `ptp_unavailable` identifiers — those never existed in code and an alarm rule keyed on one can never fire. Clock-quality monitoring (from the node-level PTP monitor) is the half that *does* carry `details.error_code`: `ptp_offset_high` / `ptp_offset_recovered` (absolute offset crossed the operator's `offset_warn_ns`, 80 % hysteresis), `ptp_path_delay_high` / `ptp_path_delay_recovered` (mean path delay crossed `path_delay_warn_ns`), `ptp_grandmaster_changed` (`details.grandmaster_id` / `previous_grandmaster_id`). Thresholds are off by default; the continuous offset/path-delay trend is on the edge's Prometheus `/metrics` (`bilbycast_edge_ptp_*`) |
| `network_leg` | info / warning | **Message-only, no `error_code`** — details are `{ leg, dual_leg }` only, so filter by category or message text. Four messages, all from `RedBluePair` (`src/engine/st2110/redblue.rs`): `Red leg up (first packet received)` / `Blue leg up (first packet received)` (Info, once per leg) and `2022-7 active leg switched to Red` / `…to Blue` (Warning, on every merge-order flip). `dual_leg` is what separates a real 2022-7 switch from a single-leg input. **Leg loss and recovery are not on this category** — they alarm under `redundancy` as `redundancy_leg_dropped` (Warning), `redundancy_both_legs_down` (Critical) and `redundancy_leg_recovered` (Info), emitted by `emit_leg_health_event` in `src/engine/input_rtp.rs` from the buffered hitless merger, and those *do* carry a structured `details.error_code`. Of the `red_leg_lost` / `blue_leg_lost` / `leg_recovered` / `both_legs_lost` names this row used to list, three appear nowhere under `src/` at all; only `leg_recovered` survives, and only inside comments (`src/redundancy/merger.rs`, `src/engine/input_rtp.rs`) that predate the `redundancy_`-prefixed codes above. |
| `nmos` | info / warning / critical | NMOS controller IS-05 activations, IS-08 channel-map changes. Critical is an activation the running flow could not take (`action: sender_activation_failed` / `receiver_activation_failed`), answered HTTP 500. A sender activation changes transport parameters and never `active`, so on a passive sender it saves them with no task and raises Info `action: sender_params_saved_passive` in place of `sender_activated`. One coded failure: **`invalid_transport_params`** (Warning) — an IS-05 sender/receiver activation was refused and answered HTTP 400. Flow-scoped, details `{ subsystem: "is-05", action, error_code, resource_id, entity_id, error }` (`src/api/nmos_is05.rs`) |
| `scte104` | info / warning | Cue-out / cue-in / cancel splice messages parsed from ANC. A cancel (`splice_cancel`) is Warning, the rest Info |

### By Severity

| Severity | Count | Description |
|----------|-------|-------------|
| critical | 23 | Service-impacting: flow/tunnel failures, auth rejection, both legs lost, bandwidth block, audio/video encoder failures, bind failures (RTP/UDP/RIST), media-player source failed |
| warning | 24 | Degradation: disconnects, stale connections, upload failures, reconnects, bandwidth exceeded, audio_encode restart, resource gating, tunnel retry, master-clock PLL fallback, media-player pacer lagging |
| info | 44 | State changes: connections established, flows started, config updated, bandwidth recovery, encoder started, input/output CRUD, bind success (RTP/UDP), media-player started/playlist-exhausted/pacer-recovered, master-clock PLL recovery |

## Unified bind-failure events (`port_conflict` / `bind_failed`)

Every runtime bind site (SRT listener, RTP/UDP/RIST/RTMP inputs,
standby UDP/TCP listeners, tunnel egress) emits a Critical event under
one of two reserved categories. A flow's inputs report in the scope of
both the flow and the input (`flow_id` **and** `input_id` set on the
event), so the event lands on the input that failed, and a standby
listener in the input's scope alone:

| Category | When | `details.error_code` |
|----------|------|----------------------|
| `port_conflict` | OS reports `EADDRINUSE` or the config-load validator detected an internal collision between two configured entities | `port_conflict` |
| `bind_failed` | Any other bind error (permission denied, no such device, multicast group rejected, etc.) | `bind_failed` |

Standard `details` shape:

```json
{
  "error_code": "port_conflict",
  "component": "SRT input listener leg 2",
  "addr": "0.0.0.0:9527",
  "protocol": "UDP",
  "error": "<original error message>"
}
```

The manager UI keys off `error_code` to highlight the offending field
in the input/output modal, surfaces the event on the per-node banner
when an unresolved one occurred in the last hour, and exposes
quick-filter chips for both categories on `/events`. The same shape
appears on `command_ack` payloads via the new optional `error_code`
field on `CommandAckPayload`, so manager-initiated Create/Update
commands can rely on `error_code === "port_conflict"` without parsing
the `error` string.

Producers should use `EventSender::emit_port_conflict()` and
`emit_bind_failed()` (defined in `src/manager/events.rs`) rather than
emitting raw `Event` instances — the helpers populate `details` with
the canonical shape and the recent-event tracker that lets the
WS command handler return runtime bind failures synchronously on the
`command_ack` for `create_flow` / `update_flow`. The tracker keeps the
latest bind failure per flow, and per input of a flow when the event names
one; `update_input` reads the second, so only the edited input's own bind
failure refuses an edit. A bind failure here is a Critical whose
`error_code` is `port_conflict` or `bind_failed`, or one with none; a
Critical of another kind raised in the same spawn window — an RTSP
input's `rtsps_unsupported` at its first poll, say — is kept apart (the
assembly swap reads the latest of any kind for its `pid_bus_*` code) and
cannot replace a bind failure before the command reads it. Until 2026-11
it could, and the command acked success for an output that never bound.

## Content Analysis events

In-depth content-analysis tiers (Lite, Audio Full, Video Full —
gated by `FlowConfig.content_analysis`, module:
[`src/engine/content_analysis/`](../src/engine/content_analysis/))
emit flow-scoped events when their heuristics cross a threshold.
Every event sets `details.error_code` to the category name so the
manager UI can route / filter without string parsing.

| Category | Severity | When it fires | Tier |
|---|---|---|---|
| `content_analysis_scte35_pid` | Info | A new PID carrying `stream_type = 0x86` (SCTE-35) appears in the PMT | Lite |
| `content_analysis_scte35_cue` | Info | A `splice_info_section` is decoded on any SCTE-35 PID (debounced to one event per unique cue) | Lite |
| `content_analysis_caption_lost` | Warning | Captions (SEI `user_data_registered_itu_t_t35` with ATSC `GA94`) were present, then disappear for ≥ 5 s. 30 s event-ratelimit. | Lite |
| `content_analysis_mdi_above_threshold` | Warning | RFC 4445 Delay Factor exceeds 50 ms in a 1 s window. 30 s event-ratelimit. | Lite |
| `content_analysis_audio_silent` | Warning | Decoded AAC audio's EBU R128 momentary loudness drops to ≤ −60 LUFS for ≥ 2 s (on codecs we can't yet decode — MP2 / AC-3 / E-AC-3 — the analyser falls back to the PES-bitrate-below-1 kbps proxy). 30 s event-ratelimit. | Audio Full |
| `content_analysis_video_freeze` | Warning | YUV sum-of-absolute-differences between two consecutive decoded video frames drops below 0.75 on a 0–255 mean-absolute-difference scale for ≥ 3 s. Runs on decoded Y planes from the in-process FFmpeg decoder (`video_engine::VideoDecoder`). 30 s event-ratelimit. | Video Full |

All tiers are opt-in via the `content_analysis` block on the flow
(Lite defaults ON for TS-carrying inputs; Audio/Video Full default
OFF). The tiers attach as independent broadcast subscribers — they
cannot add jitter or block the data path. Lag on the broadcast
channel increments a `lite_drops` / `audio_full_drops` /
`video_full_drops` counter on `ContentAnalysisAccumulator`.

## Configuration-guide pointer

Content-analysis configuration schema and examples live in
[`docs/configuration-guide.md`](configuration-guide.md) under
"Content Analysis (in-depth)".


## Replay-server events

The replay server (Phase 1, gated by the `replay` Cargo feature)
emits events under category `replay` for both recording-side and
playback-side state changes. Every event sets
`details.replay_event` to a stable string identifier; failure events
also set `details.error_code`. No recorder event's code is also a
`command_ack.error_code`, and a refused command raises no event.

| `replay_event` | Severity | When it fires | Stable `error_code` |
|---|---|---|---|
| `recording_started` | Info | A flow with `recording.enabled = true` brought up its writer | — |
| `recording_stopped` | — | **Never implemented.** The `stop_recording` handler in `src/manager/client.rs` returns an empty ack and emits nothing, and there is no writer-side emitter either. A stop is visible only as the absence of further recording activity — no `replay_event` string of this name exists anywhere under `src/`. | — |
| `recording_start_failed` | Critical | The writer task failed to start (storage unavailable, permission denied) — at flow start, or, when the recording's previous writer was still finishing its segments, once that writer had let the recording go (the open then waits in the writer task, after the flow has already reported `recording_started`). Both carry the flow and `details.error`, the second `details.recording_id` too; after the second the recorder answers `start_recording` / `mark_in` / `mark_out` with `replay_recording_not_active` until the flow stops. Also when another running flow's writer is still working in the same recording directory 30 s after the recorder was started (`HANDOVER_GRACE`) — two flows naming one recording, through `storage_id` (or one flow's `storage_id` naming another flow's id) — with the flow already reported started, the same `details.recording_id` and the same answers to its commands; a flow that is stopping is waited for instead, so a recording one push moves from one flow to another is handed over | `replay_disk_full`; `replay_recording_in_use` for the last |
| `clip_created` | Info | A `mark_out` materialised a new clip into `clips.json` (with fsync). `details.clip` carries the full `ClipInfo`. | — |
| `clip_deleted` | Info | A `delete_clip` succeeded | — |
| `recording_deleted` | Info | A `delete_recording` succeeded — the recording's directory under `<replay_root>/<recording_id>/` was unlinked. `details.bytes_freed` carries the byte total reclaimed. | — |
| `playback_started` | Info | A replay input transitioned to playing | — |
| `playback_stopped` | Info | A replay input was stopped by command | — |
| `playback_eof` | Info | A replay input reached the end of its range and `loop_playback = false` | — |
| `playback_loop_failed` | Warning | A replay input with `loop_playback = true` reached the end of its range and could not go back to its start — the media there is no longer on disk (retention, a crash, the recording deleted under the replay) or not yet closed. Playback stops, as at `playback_eof`; `details.error` carries the refusal | the refusal's code when it names one: `replay_segment_missing`, `replay_segment_not_ready` |
| `writer_lagged` | Critical | The recording writer's internal queue reached its 32 MiB budget (counted in bytes: payload plus a per-message overhead), or, past its own first 4 MiB, the node's recorders between them reached the 256 MiB they share — the writer has been seconds behind its feed, and packets are dropped to keep the broadcast channel non-blocking. Rate-limited to one event per 5 s under sustained lag. | `replay_writer_lagged` |
| `disk_pressure` | Warning | Recording disk usage crossed 80 % of the configured `max_bytes` cap (or of the replay-root filesystem when `max_bytes = 0`). Sticky until usage falls back below 70 % so the events feed isn't spammed. `details.pct` carries the snapshot percentage. Emit early so operators can free disk before the recorder hits ENOSPC. | `replay_disk_pressure` |
| `disk_full` | Critical | Either the writer hit a disk-write error (typically ENOSPC), or a finished segment's close — flush, fsync, rename, done in order by the recorder's closer task — failed on the disk itself (ENOSPC, EDQUOT, EIO, EROFS). The second carries `details.segment_id`; that segment's staging file is unlinked and the segment is lost, and recording carries on with the next one. On a write error, the open segment is closed — finalised into place if it can be, else its staging file is unlinked, with no second event — and packets are dropped until the next segment roll, when the writer tries to open a fresh segment; there is no error latch, so recording resumes on its own once space is freed (a `stop_recording` + `start_recording` forces that retry immediately rather than waiting for the next attempt). Under sustained ENOSPC this event repeats once per `segment_seconds` while the fresh segment can still be opened and only its first write fails; if the open itself fails, the open is retried, and this Critical event repeated, at most once per 5 s of feed (`SEGMENT_OPEN_RETRY_INTERVAL`), with what arrives in between dropped the same way. The flow remains up throughout. | `replay_disk_full` |
| `segment_close_failed` | Critical | A finished segment's close failed for a reason other than the disk itself — its staging file removed from under the writer, a rename refused (permissions, something else at the final path). The staging file is unlinked, the segment is lost (its index entries remain, naming a file that does not exist), and recording carries on with the next segment. `details.recording_id`, `details.segment_id`. | `replay_segment_close_failed` |
| `recovery_alert` | Warning | Edge restarted after a crash; `.tmp/` orphan segments were unlinked, `recording.json` was corrupt, and / or the directory or `index.bin` held a segment id past the one `recording.json` had reached (segments a crash lost while the closer was behind, or a metadata write that failed). Resume continues from the largest of `recording.json`'s `current_segment_id`, the largest segment id on disk + 1 and the largest id in `index.bin` + 1 — see `docs/replay.md` § Segment ids. `details.tmp_orphans_removed`, `details.meta_corrupt`, `details.next_segment_id`. | `replay_recovery_alert` |
| `metadata_stale` | Warning | `recording.json` write failed after a segment's close. The next start resumes past the directory listing and the ids in `index.bin` as well as the stale file, so no segment id is reused. | `replay_metadata_stale` |
| `max_bytes_below_segment` | Warning | Retention can't satisfy `max_bytes` without unlinking the live edge — the operator's cap is smaller than one segment. | `replay_max_bytes_below_segment` |
| `filmstrip_setup_failed` | Warning | The filmstrip writer for a recording could not create its `thumbs/.tmp` staging directory; the filmstrip is abandoned for that recording (the recording itself continues). `details.recording_id`. | `replay_filmstrip_setup_failed` |
| `filmstrip_decode_failed` | Warning | The filmstrip writer's decoder rejected the buffered TS (e.g. an audio-only flow that will never yield a video frame). `details.detail` carries the decoder's reason. Rate-limited to one event per 60 s (`DECODE_FAIL_EVENT_INTERVAL`) while the decoder keeps failing, so a cadence tick can't spam the feed. | `replay_filmstrip_decode_failed` |

Stable `command_ack.error_code` values surfaced by the replay-server WS
actions (`start_recording`, `mark_in`, `mark_out`, `cue_clip`,
`play_clip`, `scrub_playback`, `delete_clip`, `get_clip`, …).
`replay_segment_missing` and `replay_segment_not_ready` reach an ack in
the error text only, as their rows say:

| `error_code` | Meaning |
|---|---|
| `replay_recording_not_active` | Flow has no `recording` block, or `mark_in/mark_out` came before the recorder was armed |
| `replay_no_playback_input` | `cue_clip` / `play_clip` / `stop_playback` / `scrub_playback` was sent to a flow whose active input is not a `replay` variant |
| `replay_clip_not_found` | The requested `clip_id` does not exist on this edge |
| `replay_storage_id_invalid` | The `delete_recording` handler's `recording_id` was rejected (empty, > 64 chars, or a character outside `[A-Za-z0-9_-]`), or the directory unlink itself failed. Emitted from exactly one site, `src/manager/client.rs` — **not** at config save / `update_flow` time, as this row claimed. (Two codes this row used to name alongside it — `replay_invalid_segment_seconds` and `replay_invalid_recording_id` — have no producer anywhere under `src/` and were removed; so was `replay_index_corrupt`, which described an `index.bin` CRC / size check that does not exist. The only crash-recovery signal that ships is the `recovery_alert` event above.) |
| `replay_invalid_field` | `mark_out` / `rename_clip` / `update_clip` `name` exceeded 256 chars / contained control characters, or `description` exceeded 4096 chars; or an `export_clip` / `export_recording` request carried a `resume` this edge would not have handed out (`docs/replay.md`) |
| `replay_invalid_range` | `update_clip` was given a prospective `in_pts_90khz` / `out_pts_90khz` whose result would not satisfy `out > in` — inverted **or zero-length**, since `ClipStore::update` (`src/replay/clips.rs`) refuses `prospective_out <= prospective_in`; `export_recording` was given `to_pts_90khz` ≤ `from_pts_90khz` (both `ts` and `mp4`, `src/replay/export.rs` / `export_mp4.rs`); or `export_clip` named a clip whose **stored** range has `out_pts_90khz <= in_pts_90khz` — `export_clip` identifies its range by `clip_id` alone and carries no PTS bounds, so the range it fails on is the clip's own. `play_clip` does **not** surface this code: the replay input refuses a `to_pts_90khz` below `from_pts_90khz` (or below the cued clip's start) with `replay_invalid_range` in the message, but `dispatch_replay_input_command` (`src/manager/client.rs`) maps every reply error from `cue_clip` / `play_clip` / `scrub_playback` onto `error_code: replay_clip_not_found`, so only the `error` text names it. `scrub_playback` takes a single `pts_90khz` and has no range at all |
| `replay_invalid_tag` | Phase 2 / 1.5 — `update_clip` (or any tag-bearing path) carried a tag that failed `[A-Z0-9_-]{1,32}`, or > 16 tags per clip |
| `replay_clip_update_failed` | `update_clip` produced no result (clip vanished mid-update or persistence failed for an unclassified reason) |
| `replay_recording_active` | `delete_recording` was sent for a recording that the writer is currently appending to — operator must `stop_recording` first |
| `replay_export_format_unsupported` | `export_clip` / `export_recording` was given a `format` other than `"ts"` / `"mp4"`, or an MP4 export met essence the muxer has no mapping for (MPEG-2 video, Opus audio) |
| `replay_export_too_large` | An `export_recording` TS export resolved to > 4 GiB of bytes (a TS clip export has no cap), or an MP4 export's source range or muxed essence passed 256 MiB — operator should mark a clip first to bound the pull, or download TS |
| `replay_export_spans_restart` | An MP4 export's range crosses a recorder restart, and the media either side of the join is two separate timelines. Settled, not transient — retrying cannot move the restart; export each side separately, or download TS. A `format: "mp4"` export with no `to_pts_90khz` is refused this way on any recording that has ever restarted |
| `replay_export_failed` | `export_clip` / `export_recording` hit an unclassified read error mid-pull (transient I/O, or a segment retention removed between planning a chunk and reading it). The manager does not retry: its `stream_export` proxy (`crates/manager-server/src/api/nodes.rs`) sends each `byte_offset` exactly once — a failure on the first chunk surfaces as an ordinary HTTP error (422 for a node rejection), and a failure on any later chunk ends the streaming body at that chunk, so the browser sees a truncated download. Nothing retries it: the operator re-requests the export from the Replay page and the pull starts again from `byte_offset` 0 (the `resume` a chunk acks carries a download from one chunk to the next, not across a failure). |
| `replay_no_segments` | `export_recording` ran against a recording with no segments on disk yet |
| `replay_segment_missing` | An export (TS or MP4, `export_clip` / `export_recording`, and the DVR clip cutter's exact cut) needs a segment `index.bin` names that is no longer on disk — lost to a crash or a failed close, or pruned by retention — and is refused rather than returned short of the range; or a `cue_clip` / `play_clip` / `scrub_playback` into a lost window found no recorded media after it before the end of the range (a cue or scrub with media after the hole lands there instead, and the ack names where); or a whole-recording replay or export found none of the index's segments on disk, or an export from a lost tail was asked for with no end; or a later chunk of a TS export still owed bytes from a segment that has gone since the download began (it is read from the cursor the previous chunk acked, `resume`, and refused rather than stepped over — retention removing segments the download has already delivered costs it nothing); or a manager that follows no export cursor asked for a whole recording whose first indexed segment is gone, which is refused at the first chunk. Settled, not transient — told from a segment still being recorded (`replay_segment_not_ready`) by the live writer's hold on the recording. Carried in the error text: the replay-input dispatcher re-codes cue / play / scrub errors onto `replay_clip_not_found`, and the export verbs' mapping in `src/manager/client.rs` does not name this code yet, so an export ack carries `replay_export_failed` with `replay_segment_missing` at the head of the message |
| `replay_segment_not_ready` | A cue / play / scrub or export reached a segment `index.bin` already names that the recording's live writer has yet to put in place — the open segment, or one waiting on its closer (a mark-out at "now" exported at once, a range ending in the newest few seconds), or a whole-recording replay or export found only the open first segment. Transient: the same request succeeds once the segment has closed, within `segment_seconds` plus the closer's lag. Carried in the error text, as `replay_segment_missing` is |
| `replay_no_index` | `export_clip` / `export_recording` ran against a recording with an empty `index.bin` (no IDR captured yet) |

Producers should use `EventSender::emit_with_details(EventSeverity::*,
category::REPLAY, message, flow_id, details)` (defined in
`src/manager/events.rs`) — `category::REPLAY` is the canonical
constant.

## Display-output events (`display`)

The local-display output (Linux-only, gated on the `display` Cargo
feature) emits most of its events under category `display`. The
hardware-decode lifecycle, the unsupported-pixel-format event and the two
PRIME-export failures are `system_resources`, and the input-switch trio
and the AC-4 notice are `flow`; those rows say so. Every event sets
`details.error_code`, and names its output in `details.output_id` (the
deinterlace and tonemap rows: in the event's own `output_id`). None of the
codes comes back on a `command_ack` — see below the table.

| Event | Severity | Trigger | Notes |
|---|---|---|---|
| `display_started` | Info | The connector is open and its first modeset succeeded. ALSA is opened later, on the first audio block | `details = { error_code: "display_started", output_id }` |
| `display_stopped` | Info | Cancellation token fired; CRTC + framebuffers + ALSA released | Includes lifetime `frames_displayed` / `late_drops` / `audio_underruns` |
| `display_output_waiting` | Info / Warning | **Two cases.** (1) Another flow's display output on THIS edge already holds the `(device, audio_device)` pair: the output registers as a FCFS waiter on the per-edge `DisplayClaimRegistry` and parks until the holder releases (Info). (2) `KmsDisplay::open` itself failed and is being retried on a 500 ms cancel-aware backoff (Warning, `reason: "kms_busy"`) — most often because another process (a desktop compositor / display manager holding the DRM master, or a second edge on the host) owns the connector. A successful open after retries emits `display_output_acquired`. | (1) `details = { error_code: "display_output_waiting", output_id, device, audio_device, holder_flow_id, holder_output_id, queue_position }`. (2) `details = { error_code: "display_output_waiting", output_id, device, audio_device, reason: "kms_busy", kms_error_code, kms_error_message }` — `kms_error_code` is `display_master_busy` when a compositor/display-manager holds the DRM master (stop it, e.g. `systemctl stop gdm`, or run headless) |
| `display_output_acquired` | Info | The per-edge `DisplayClaimRegistry` promoted this output to be the new holder of the `(device, audio_device)` pair. Always follows a `display_output_waiting` for the same `(flow_id, output_id)`; pairs with the existing `display_started` event a moment later (after the KMS modeset). | `details = { error_code: "display_output_acquired", output_id, device, audio_device, previous_holder_flow_id, previous_holder_output_id }` |
| `display_auto_matched` | Info | `scaling_mode: match_source` modeset to the source-covering mode succeeded | Fires on first decoded frame and again on every source-shape change |
| `display_auto_match_failed` | Warning | `scaling_mode: match_source` modeset rejected by KMS — output keeps running at the startup mode | Lifts whatever `display_*` error string KMS returned |
| `display_monitor_native_set` | Info | `scaling_mode: monitor_native` modeset to the connector-preferred (panel-native) mode succeeded | Fires once per output start; usually a no-op since KMS opened at preferred |
| `display_monitor_native_set_failed` | Warning | `scaling_mode: monitor_native` modeset rejected by KMS — output keeps running at the startup mode | Same shape as `display_auto_match_failed` |
| `display_device_unavailable` | — | **Never implemented.** No emitter exists in `engine::output_display` or `display::kms`, and there is no udev watch or mid-flow connector re-poll anywhere in the display path. A connector that is not `Connected` is caught only inside `KmsDisplay::open`, which bails `display_device_invalid`. A cable pulled mid-flow raises no Critical alarm of its own — the observable symptoms are `display_flip_timeout` and, after 30 s, `display_frame_loss_sustained`. | — |
| `display_mode_set_failed` | Critical | `drmModeSetCrtc` refused the chosen mode on an enumerated connector with anything but `EACCES` / `EPERM` (`EINVAL` / `ENOSPC`, say), and the connector still could not be opened after 20 attempts, about 10 s. Raised once, after the `display_output_waiting` Warning; the output goes on retrying | `details = { error_code, output_id, device, audio_device, reason: "kms_busy_persistent", kms_error_message, attempts }`. Note: a missing `nvidia-drm.modeset=1` usually fails *earlier* — the connector doesn't enumerate at all, surfacing `display_device_invalid` (below), not this |
| `display_master_busy` / `display_device_invalid` / `display_resolution_unsupported` | Critical | The same, as the code for another cause: another DRM master holds the connector (`drmModeSetCrtc` returned `EACCES` / `EPERM`); it is not found or not connected, or the KMS error is not recognised; it has no modes | As above |
| `display_flip_timeout` | Warning | A queued page flip's `DRM_EVENT_FLIP_COMPLETE` did not arrive within `FLIP_EVENT_TIMEOUT_MS` (500 ms) — the GPU/driver stopped posting vblank completions (black/frozen panel; classic dmesg `[nvidia-drm] Flip event timeout on head 0` on an older NVIDIA driver + newer kernel). The display thread no longer hangs: it drops the frame, keeps retrying (cancel-aware), and recovers automatically if completions resume. Throttled to ~one event / 30 s. | `details = { error_code: "display_flip_timeout", output_id }`. Remediation: upgrade to a current NVIDIA driver branch and verify `nvidia-drm.modeset=1` |
| `display_audio_device_invalid` | Critical | `snd_pcm_open` failed on the configured `audio_device` | `details = { error_code, output_id }` |
| `display_audio_open_failed` | Critical | Any other audio failure: the device refused its parameters, or a write failed (`ENODEV` mid-stream, say). Each also counts in `audio_underruns` | `details = { error_code, output_id }` |
| `display_frame_loss_sustained` | Warning | **Latched.** Presented frames fell **20 %** or more short of what the panel could have shown, for a whole **30 s** window. The presentable count is `min(frames the decode child handed over, vblanks the panel's mode offered)` — the shortfall is what the display side failed to put on screen out of that, and `frames_dropped_mpsc_full` (the 24-slot hand-off overflowing because blit + page-flip cannot keep up) is what it is normally made of. One frame in five that had a slot and never arrived is ~5 fps of judder on a 25 fps source. Fires once per episode; cleared by `display_frame_loss_recovered`. **The panel's mode is the denominator, not the decoder's output rate**: a source legitimately faster than the panel (1080p60 into a 3840x2160@30 panel) is decimated on purpose by the display thread and the hand-off overflows continuously — a bare drop ratio reads a permanent 50 % there and latched a Warning that could never clear on an output that looks correct. Windows carrying fewer than 60 produced frames are rolled without a verdict (an output presenting 3 frames in 30 s has a different problem) and never clear a standing latch — going quiet is not recovering; so is a mode that reports no refresh rate, which leaves nothing to measure against. `frames_dropped_late` and `frames_dropped_stale_gen` are deliberately **excluded** from both sides: they count the catch-up drain and the queue being shed across an operator switch, both of which are the pipeline working correctly. That makes the produced-frame estimate conservative, which can only under-report a shortfall, never invent one. | `details = { error_code, output_id, present_shortfall_pct, frames_dropped_mpsc_full, frames_displayed, frames_presentable, panel_refresh_hz, window_seconds, threshold_pct }`. Remediation: enable HW decode, drop the source resolution, or move the output to a host that can blit at rate — read against `blit_us_avg` / `decode_us_avg` on `DisplayStats` to tell which stage is the bottleneck |
| `display_frame_loss_recovered` | Info | The present shortfall fell back to **≤ 5 %** for a whole window after a `display_frame_loss_sustained` latch. Clears the latch. The 5 % / 20 % hysteresis stops an output hovering at the threshold from flapping. | `details = { error_code, output_id, present_shortfall_pct, window_seconds }` |
| `display_decoder_overload` | — | **Never implemented.** Documented here historically as "`frames_dropped_late` > 5 % over a 5-s rolling window"; no such emitter exists in `engine::output_display`. `display_frame_loss_sustained` above is the signal that actually ships, on the mpsc-full counter rather than `frames_dropped_late` (which counts healthy catch-up). | — |
| `display_av_drift` | — | **Never implemented.** No emitter exists for it. Live A/V offset is on `DisplayStats.av_sync_offset_ms`; the manager reads it continuously rather than being told about it. | — |
| `display_subscriber_lagged` | Warning | broadcast `Lagged(n)`; rate-limited to one event / second | The video + audio decoders are flushed and resync on the next IDR. The continuous-rate `subscriber_lag_events` counter on `DisplayStats` tracks every Lagged event for the manager UI |
| `display_unsupported_pixfmt` | Warning | *(category `system_resources`)* Decoder emitted a frame in a pixel format the display path can't deinterleave / scale (e.g. 4:4:4 semi-planar, custom HW formats); first occurrence + re-emitted every 60 s while the rate persists | `details = { pixel_format (i32 AVPixelFormat), decoder_kind ("cpu"/"nvdec"/"qsv"/"vaapi"), width, height, output_id }`. Today the dispatch covers planar YUV 4:2:0 / 4:2:2 / 4:4:4 (8/10/12-bit) and semi-planar `NV12` / `NV16` / `P010LE` / `P016LE` / `P210LE` / `P216LE` — every other format drops frames silently between events. The continuous-rate `frames_dropped_unsupported_pixfmt` counter on `DisplayStats` tracks every dropped frame |
| `display_hw_decode_unavailable_falling_back` | Warning | *(category `system_resources`)* Operator forced a HW backend (`hw_decode = nvdec` / `qsv` / `vaapi` / `rkmpp`) the host can't satisfy at probe time. The display task falls back to CPU and continues — broadcast invariant is "picture stays on screen". | `details = { error_code, output_id, preference, reason ("feature_disabled"/"driver_missing"/"probe_unavailable"/"no_readable_pixfmt"), fell_back_to: "cpu" }`. Manager UI flags the dropdown as "wrong choice" while the picture still renders via CPU |
| `display_hw_decode_unavailable` | Warning | *(category `system_resources`)* **The runtime twin of `_falling_back`, and a different fault.** `_falling_back` is decided at start from the host probe — the backend was never opened. This one fires when the probe said yes and `VideoDecoder::open_with_backend` then failed on **all four** attempts (immediate, then 50 ms / 100 ms / 200 ms), so the output demotes to CPU **for the rest of the run** and `decoder_kind` reports `"cpu (hw unavailable)"`. Emitted at most once per output (`fallback_event_emitted` latches it), so a repeat means a new output, not a second failure. Distinct again from `display_hw_decode_runtime_failed`, which is a decoder that opened, worked, and then broke mid-stream. | `details = { error_code, output_id, requested_backend, fell_back_to: "cpu", attempts: 4, last_error }`. Read against `decoder_demotions` on `DisplayStats`. Unlike a runtime demote this one is never retried by `display_hw_decode_repromote` — the backend never opened, so there is no working session to re-arm |
| `display_hw_decode_reset` | Warning | *(category `system_resources`)* A sustained `send_packet` error run (≥ 30 consecutive) tore the HW decoder down and re-opened it on the **same** backend rather than demoting. A wedged session (RKMPP task-queue starvation, VAAPI surface-pool stall) is indistinguishable from a broken backend at the `send_packet` boundary, but unlike a broken backend it recovers from a re-open on the next keyframe. Fires per reset, up to `MAX_HW_RESET_ATTEMPTS` (2) consecutively; the budget refills on the first decoded frame, so a backend that wedges and recovers indefinitely emits this repeatedly and **never** reaches the demotion below | `details = { error_code, output_id, backend, attempt, max_attempts, consecutive_send_errors }`. Each reset costs ≥ 30 frames of picture, so a steady trickle is a real fault even with `decoder_demotions == 0` — read it against the `decoder_resets` counter on `DisplayStats` |
| `display_hw_decode_runtime_failed` | Warning | *(category `system_resources`)* Either (a) a sustained `send_packet` error run on the HW decoder (≥ 30 consecutive errors ≈ 1 s on 25–30 fps) that survived `MAX_HW_RESET_ATTEMPTS` reset attempts, or (b) decoder accepted packets but produced no frame within 2.5 s of first send — both paths converge on `force_cpu_fallback`, which emits this once per HW→CPU demotion | `details = { error_code, output_id, requested_backend, fell_back_to: "cpu", trigger ("send_packet_errors"/"watchdog_no_frames"), last_error }`. The continuous-rate counters `send_packet_errors`, `decoder_demotions`, `decoder_resets`, `frames_received_since_open` on `DisplayStats` complement this single event |
| `display_hw_decode_repromote` | Info | *(category `system_resources`)* A backend-wide CPU demote is being retried: the display task is re-opening the operator's hardware backend after a backoff (30 s, doubling to a 10-minute ceiling). Fires per attempt. **This is not a fault** — it is the recovery half of `display_hw_decode_runtime_failed`, which is a Warning. A demote responds to a condition that is usually transient (an input gap, a wedged session, a contended device), and before this retry existed it outlived its cause for the life of the flow: measured on bilby-pi as 50 minutes on CPU at 39 ms/frame against a 20 ms budget, dropping frames continuously, after the network had fully recovered. A repeating cadence of this event **is** a signal: it means each probe is re-demoting, so read it against `decoder_demotions` — a matching climb there is a persistent fault the backoff is damping, not a recovery. The MPEG-2 CPU pin is never retried and never emits this. **The backoff bounds how often a probe may fire; it does not on its own arm one.** A probe costs ~1-2 s of disturbed picture (decoder teardown + keyframe re-arm + PRIME cache invalidation), so it is suppressed entirely while measured CPU decode averages under 60 % of the source frame period — on a host where CPU decode comfortably keeps up the demoted state costs the operator nothing and this event will simply never appear, which is **not** a fault. The suppression requires ≥ 50 frames out of the current decoder first (a wedged CPU decoder is cheap *because* it is producing nothing, and must never be allowed to suppress the retry). | `details = { error_code, output_id, backend, attempt, cpu_seconds }` |
| `display_hw_decode_no_frames` | Warning | *(category `system_resources`)* Watchdog: HW decoder opened cleanly + accepted at least one packet, but produced zero frames in 2.5 s. Normally followed in the same iteration by `display_hw_decode_runtime_failed` (with `trigger: "watchdog_no_frames"`) — the two together describe the symptom and the action. **Not always**: when the source is MPEG-2 on a CPU-pinned backend the follow-up is `display_hw_decode_mpeg2_pinned` instead, and once that pin is active the watchdog no longer fires for MPEG-2 at all (the gate subtracts the pin, because no hardware decoder was ever opened for it) | `details = { error_code, output_id, backend, ms_since_first_send }` |
| `display_hw_decode_mpeg2_pinned` | Warning | *(category `system_resources`)* MPEG-2 hardware decode failed on this backend, so MPEG-2 is pinned to CPU **for this run** while H.264/HEVC keep the hardware path. Fires at most once per output — a backend-wide demote would have stripped hardware decode from every later source in the playlist, which is the failure this pin exists to avoid. Per-output `mpeg2_cpu_decode` overrides the *static* policy but not this runtime-learned pin | `details = { error_code, output_id, backend, trigger ("send_packet_errors" / "watchdog_no_frames"), last_error }` |
| `display_input_switch_acquiring` | Info | *(category `flow`)* `TsDemuxer` surfaced `DemuxedFrame::Discontinuity` because the upstream PMT `version_number` advanced — the canonical signal `TsContinuityFixer::on_switch` injects on every operator switch (including dead-input switches). The display loop flushes every persistent decoder so the next AU from the new stream becomes the fresh anchor — except an H.264 decoder on the CPU or VAAPI backend, which is dropped and re-opened on the new stream's first keyframe so its reorder depth is seeded from the new SPS (a flush keeps the old source's) | `details = { error_code, output_id }`. Always paired with a follow-up `display_input_switch_acquired` (success) or `display_input_switch_slow_gop` (warning) — the operator UI uses both to render an "acquiring..." chip with elapsed-ms |
| `display_input_switch_acquired` | Info | *(category `flow`)* First decoded video frame from the new stream landed; the pre-flush counter (`frames_received_since_open`) advanced past 0 for the current open-window | `details = { error_code, output_id, elapsed_ms }`. Healthy short-GOP sources finish well under one second; long-GOP DVB-style sources finish near `2 × source_GOP_ms` |
| `display_input_switch_slow_gop` | Warning | *(category `flow`)* Acquisition has been in flight for 5 s without producing a decoded frame. One-shot per acquiring window (re-armed on the next `_acquiring`) — usually a long source GOP or a genuinely broken pipeline | `details = { error_code, output_id, elapsed_ms }`. Distinguishable from `display_hw_decode_no_frames` by category (`flow` vs `system_resources`) and by whether the watchdog also fired in the same window |
| `display_prime_fallback_engaged` | Warning | The kernel refused the zero-copy (PRIME) framebuffer import for a reason `prime_scanout_permanently_rejected` classifies as permanent: an `addfb` failure, a malformed descriptor, an `IN_FORMATS` pair the plane will never scan out (#116), or an `atomic_commit` EINVAL that is neither EBUSY nor a flip-event timeout — the transient forms are deliberately excluded, because an earlier version demoted an output for the rest of the session on one flip hiccup. The output demotes to CPU blit via a per-frame sysmem download for the rest of the run. **Fires once per run.** | `details = { error_code, output_id }`. Expect higher process CPU and a climbing `blit_us_avg` / `download_count`. On Intel Gen9 this is structural, not a fault — the plane advertises NV12 on no modifier, so zero-copy was never available there |
| `display_atomic_unavailable` | Warning | `drmModeAtomicCommit` was rejected (EOPNOTSUPP, or EINVAL on the first commit), so the present path falls back to legacy per-frame `set_crtc`. **One per `KmsDisplay` lifetime**, so an operator can tell "10 fps because atomic was refused" apart from "10 fps because the host can't keep up". | `details = { error_code, output_id }` |
| `display_audio_disabled_persistent_failure` | Critical | **Latched.** 10 consecutive ALSA failures carrying the same error code (`AUDIO_DEGRADE_THRESHOLD`). The audio channel then drains silently and video continues; the counter resets on the first successful write, so a transient xrun or a USB-audio reseat does not latch it. Fix the `audio_device` or the user's group permission and restart the flow. | `details = { error_code, output_id }`. This is the event `installation.md` forwards the reader here for |
| `display_audio_ac4_undecodable` | Warning | The demuxer reported AC-4 audio. There is no AC-4 decoder, so video continues with silence. One-shot. Category is `flow`, not `display`. | `details = { error_code, output_id }`. `DisplayStats.audio_codec` reads `"ac4"` while this is in effect — silence there is by design, not a fault |
| `display_hdr_tonemap_active` | Warning | A PQ (HDR10) or HLG source arrived on an SDR-only panel, so every frame is downloaded to sysmem and run through the CPU LUT tonemap. One-shot per flow run. | `details = { error_code, color_transfer, transfer_label ("PQ (HDR10)" / "HLG"), panel_hdr_capable: false }`. Remediation: an HDR-capable panel, or accept the CPU cost. `download_count` climbs on every frame while this is active |
| `display_vaapi_prime_export_failed` | Warning | A VAAPI surface could not be exported as DRM PRIME for one frame — the frame is dropped and a demote is pending. Category is `system_resources`. | `details = { error_code, output_id, decoder_kind, width, height, ffmpeg_error }` |
| `display_rkmpp_prime_export_failed` | Warning | The RKMPP twin of the row above, with one difference: the frame is **recovered** by a timed sysmem download and presented via CPU blit rather than dropped. Category is `system_resources`. | `details = { error_code, output_id, decoder_kind, width, height, ffmpeg_error }` |
| `display_resolution_unsupported_for_sw_blit` | Warning | CPU-decoded frames exceed the `SW_BLIT_MAX_W` x `SW_BLIT_MAX_H` CPU-blit ceiling (1920x1080) and are being dropped. Re-emitted on an interval while the condition persists. Display resumes automatically if zero-copy frames start arriving again. | `details = { error_code, output_id, source_width, source_height, max_supported_width, max_supported_height }`. `frames_dropped_unsupported_pixfmt` counts every dropped frame |
| `display_teardown_forced_release` | Warning | The output's render threads did not drain within the cancel grace period, so DRM master was force-released to free the connector for the next opener. The wedged blocking thread is abandoned and dies with the process. | `details = { error_code, output_id, device, audio_device, grace_seconds }` |
| `display_deinterlace_engaged` | Info | Decoder marked the stream's frames interlaced (`AV_FRAME_FLAG_INTERLACED`) — the display path bob-deinterlaces: each frame is split into its two fields, presented as full-height frames at 2× the frame rate (missing rows replicated from the field's own rows). One-shot per flow run | `details = { error_code, width, height, top_field_first }`. Interlaced VAAPI frames are downloaded to sysmem for the bob (zero-copy PRIME would scan out weaved fields with comb artifacts). The mode auto-match sees the *field* cadence, so a 50 Hz-capable panel locks to 50 Hz for 1080i25 |

**None of the display codes is a `command_ack.error_code`.** A display
output opens its connector and its audio device on its own task, after
the ack, so what fails there is one of the events above. What is refused
before that has no display code on the ack either:

| Refusal | What the ack says |
|---|---|
| A field the config checks refuse, such as a `device` or `audio_device` of the wrong form, `program_number` 0 or an `audio_track_index` above 15 | `validation_error` |
| A build without the `display` Cargo feature, or not for Linux | The output is refused at start, and `display_device_invalid` is only in the error's text. The ack carries the command's own code if it has one (`output_activate_failed`, `output_hotswap_failed`), else none |

Other display codes you may meet:

- `display_device_busy` — the manager's, not the edge's: an output whose
  `(device, audio_device)` pair is already used on the node is refused
  with HTTP 422 before any command is sent. The edge logs a warning and
  allows the duplicate, and the runtime `DisplayClaimRegistry` serialises
  the two (`display_output_waiting` / `display_output_acquired`).
- `display_program_not_found`, `display_audio_track_not_found` and
  `display_decoder_overload_predicted` — **never implemented**, nothing
  emits them, so a rule keyed on one can never fire. Past the bounds the
  config checks put on `program_number` and `audio_track_index`, no event
  reports a value the stream does not have: `TsDemuxer` has no PAT-watch
  timer, and an index past the last audio track takes the last.
- `display_master_busy` — another DRM master (a desktop compositor /
  display manager such as GDM, gnome-shell, or an X server) already owns
  the connector, so `drmModeSetCrtc` returned `EACCES`/`EPERM`. Distinct
  from `display_mode_set_failed`, any other refusal of the mode. Rides as
  the `kms_error_code` field inside the `kms_busy` variant of the
  `display_output_waiting` event, then as the code of the Critical above.
  Remediation: stop the compositor (`sudo systemctl stop gdm`) or run the
  edge headless.
- `display_flip_timeout` — the standalone Warning event above: a queued
  page flip's completion never arrived within 500 ms (the GPU/driver
  stopped posting vblank completions). Remediation: a current NVIDIA
  driver + `nvidia-drm.modeset=1`.

Configuration schema and operator-visible knobs live in
[`docs/configuration-guide.md`](configuration-guide.md) under
"Display Output (HDMI / DisplayPort + ALSA)". Producers should use
`EventSender::emit_with_details(EventSeverity::*, "display", message,
flow_id, details)` (defined in `src/manager/events.rs`).
