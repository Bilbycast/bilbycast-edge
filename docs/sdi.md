# Native SDI I/O (Blackmagic DeckLink)

bilbycast-edge can capture SDI directly from Blackmagic DeckLink cards —
video plus embedded audio, encoded in-process and published as a standard
A+V MPEG-TS flow — with no external SDI→IP converter. Gated behind the
`sdi-decklink` Cargo feature (default **off**), backed by the sibling
[`bilbycast-decklink-rs`](https://github.com/Bilbycast/bilbycast-decklink-rs)
crate. Upstream tracking issue:
[Bilbycast/bilbycast-edge#19](https://github.com/Bilbycast/bilbycast-edge/issues/19).

| Capability | Status |
|------------|--------|
| SDI input, video (UYVY422 8-bit, any raster the card detects) | **Verified on hardware** (1080i50, DeckLink Quad 2) |
| SDI input, embedded audio (2 ch → AAC) | **Verified on hardware** (8/16 ch untested) |
| SCTE-104 VANC extraction → SCTE-35 PID | Implemented and unit-verified; live VANC source verification pending |
| SMPTE 12M timecode / CEA-608/708 caption VANC extraction | Implemented and unit-verified (round-trip + presence-transition logic); live VANC source verification pending |
| Signal-loss / raster-change / device-loss resilience | **Verified by physically pulling the cable** |
| Per-port hardware status on `HealthPayload` | **Verified** (all 8 ports, live during capture) |
| Encoder backends | All of them — x264 / x265 / NVENC / QSV / VAAPI / `h264_auto` / `hevc_auto` (x264 + NVENC hardware-verified; QSV/VAAPI compile-verified) |
| SDI output (playout), video | Edge-integrated (`OutputConfig::Sdi`): broadcast → demux → decode → UYVY repack → PTS-scheduled playout on the card's clock. Crate layer **verified by physical loopback** (bars photographed) |
| SDI output, audio | Edge-integrated: AAC/MP2/AC-3/E-AC-3 decode → 48 kHz interleaved → timestamped, lip-synced to video on the card's clock. **Verified on hardware** (loopback audio measured). Opus/AC-4 not handled (video-only); non-48 kHz dropped |
| SCTE-35 → SCTE-104 VANC injection | Codec/demux unit verified; generic DeckLink VANC attachment **hardware loopback verified** (1080i50). Full edge TS→SDI→edge loop remains pending |
| 10-bit (`v210`) | Rejected at config validation; unpacker not yet written |
| Embedded audio onto the ST 2110-30/-31 PCM bus | **Not implemented** — capture audio is AAC-coded into the TS. A -30/-31 output on the flow does emit PCM, but via a PCM→AAC→PCM round-trip; there is no bit-transparent de-embed |

## Why the Blackmagic SDK and not FFmpeg's `decklink` avdevice

The first implementation used libavdevice. It worked — and silently hid the
single most important failure mode in an SDI plant: FFmpeg substitutes colour
bars on `bmdFrameHasNoInputSource`, so **a pulled cable is indistinguishable
from a healthy feed**. This was proven on hardware: pulling the SDI cable
produced no error, no event, and a perfectly healthy-looking 10 Mbps stream.

Talking to the SDK directly also removed the `--enable-decklink
--enable-nonfree` FFmpeg build (the edge binary stays redistributable), the
FFmpeg ≥ 8 requirement, a duplicate-`libav*` symbol clash with the vendored
`video-engine` FFmpeg, and an enumeration bug that wedged the card for the
process lifetime. The release binary links **zero** external `libav*`/`libsw*`
libraries; `libDeckLinkAPI.so` is dlopened at runtime by the SDK dispatch.

## Architecture

```
DeckLink card ──(SDK callback, C++ shim)──► decklink-rs::DecklinkCapture
                                                  │  CapturedVideo { signal_present, … }
                                                  │  CapturedAudio { i32 PCM }
                                                  ▼
engine::sdi_io  ── unpack_uyvy422 (straight into the encoder's chroma layout,
                │                  no libswscale pass)
                ├─ ScaledVideoEncoder (x264/x265/NVENC/QSV/VAAPI/auto)
                ├─ embedded PCM → planar f32 → AudioEncoder (AAC, in-process fdk-aac)
                └─ shared TsMuxer → A+V RtpPacket { is_raw_ts: true } → broadcast
```

One device handle carries both essences (unlike MXL, where video and audio
are separate flows).

The capture loop runs under `tokio::task::block_in_place`; the encoder and
muxer state (PCR/PTS continuity) survive device re-opens so receivers never
see a stream reset across a raster change.

### Clocking: the card is the clock

**No PTP requirement** (unlike ST 2110 / MXL), and the flow's master clock is
**never consulted on the SDI ingest path**. `sdi_io` derives every timestamp
from the card itself: video PTS advances one frame period per frame the card
delivers, audio PTS advances by the sample count the card delivers, and
`TsMuxer` builds PCR from those. There is no `master.now_27mhz()` anchor and no
`ts_pts_rewriter` — `sdi_io` builds no `InputPostProcess`, so the muxer-mode
PTS regeneration that TS-carrying inputs get by default does not apply here.
The rate of the emitted stream is the card's oscillator, whatever the master
says.

That is why `MasterClockKind::Wallclock` is the auto-default
(`master_clock.rs`, alongside TestPattern / MediaPlayer / Replay): the master
still has to exist and be readable by the rest of the flow, and Wallclock is
always-locked and monotonic. A source-PCR PLL would be pointless here — it
would try to recover a clock nothing on this path stamps — and PTP would add a
grandmaster dependency no SDI code reads.

**"Self-clocked" is not "co-clocked", and the difference bites.** Each SDI port
is its own free-running oscillator unless the card is genlocked to house
reference, so two SDI inputs on the *same card* are not on the same clock: they
drift against each other, slowly and silently. That is exactly the failure
`ClockIdentity` exists to catch — it is the identity the PID-bus assembler
checks so that whatever plays together in one output program comes from
genuinely coherent inputs. Two un-genlocked SDI ports must therefore report
**different** identities, and a program that would play them together is
**refused** (`pid_bus_master_clock_mismatch`), because "video from SDI 1 + audio
from SDI 2" is a lip-sync error that grows without bound and shows up on no
counter. A program whose Switch slots all have a leg on both ports plays one of
them at a time, and is not.
Note the asymmetry: sharing the Wallclock *kind* is fine — it is a per-flow
pacing policy — while sharing a Wallclock *identity* would assert a coherence
the hardware does not provide. `reference_locked` per port (below) is what
tells an operator whether house reference is actually patched; the edge does
not read it back to relax this rule.

### The 90 kHz PTS contract (load-bearing)

`sdi_io` timestamps frames in **90 kHz ticks** — they flow through the
encoder into PES unchanged — and declares that timebase to the encoder via
`ScaledVideoEncoder::set_pts_90k()`. This is not cosmetic: feeding 90 kHz
ticks against the default 1/fps timebase makes libx264's VBV rate control
read frames as minutes apart, overflow internally, and **segfault** roughly
one lookahead-depth of frames after open. NVENC merely tolerates the same
mistake, which is how it originally shipped unnoticed. ST 2110-20/-23 ingest
shares this contract (and previously shared the bug). Details:
`docs/clocking.md` does not cover this; see the module doc in
`engine/video_encode_util.rs` and `VideoEncoderConfig::time_base_num`.

**Every `ScaledVideoEncoder` call site that stamps 90 kHz PTS must call
`set_pts_90k()` before the first `encode*`** (lazy-open reads it). Current
call sites: `engine::sdi_io`, `engine::st2110_video_io`, and
`engine::input_media_player::image_slate`. The third one is a cautionary
case, because a missing declaration does **not** always announce itself as
a crash: the media-player still-image path shipped without it and instead
*silently over-allocated bitrate*. At 25 fps the 90 kHz step is 3600 ticks,
which rate control read as 3600 frame periods (144 s per picture) and
budgeted `bitrate × 144 s` for every frame — a 500 kbps slate emitted ~9 MB
per frame, **~1.84 Gbps on the wire (~3600× configured)** and ~3.2 GB per
15 s slate. Hardware-measured on bilby-bite; the resulting firehose was also
what drove the edge's RSS growth into the OOM killer. So the symptom to
watch for is not only a segfault but *any* encoder output wildly above its
configured bitrate — check `set_pts_90k()` first.

## Building with SDI

SDI is behind the **`sdi-decklink`** Cargo feature, which is **off** in a plain
`cargo build`. Turning it on needs the Blackmagic DeckLink SDK **headers** at
build time. That is the only extra input — and it is the reason the published
release artefacts shipped *without* SDI from v0.99.2 through v0.102.0.

### What you actually need, and why

| | Needed at **build** time | Needed at **run** time |
|---|---|---|
| SDK headers (`DeckLinkAPI.h`, `DeckLinkAPIDispatch.cpp`) | ✅ yes | ❌ no |
| `libDeckLinkAPI.so` (ships in Desktop Video) | ❌ no | ✅ yes |
| A DeckLink card | ❌ no | ✅ yes (to carry signal) |

`DeckLinkAPIDispatch.cpp` `dlopen`s `libDeckLinkAPI.so` at runtime, so you can
compile an SDI-capable binary on a machine with no card and no driver. A host
that later runs it without Desktop Video fails the boot probe gracefully, never
advertises the `sdi-decklink` capability, and the manager UI hides the SDI I/O
types for that node. There is no runtime cost to shipping SDI to a non-SDI host.

**Version floor: SDK 16 or newer.** The shim uses `IDeckLinkVideoBuffer` with
`StartAccess`/`EndAccess`, which SDK 16 introduced. Older SDKs will not compile.

### Checklist A — build it yourself, locally

For third parties and anyone building from source on their own machine. You do
**not** need a GitHub account, a private repo, or any credential.

- [ ] **1. Get the SDK.** Go to <https://www.blackmagicdesign.com/support/>,
      search for **"Desktop Video SDK"**, pick version **16 or newer**, and
      download it. You will have to fill in the registration form and accept
      Blackmagic's EULA — that is Blackmagic's gate, not ours.
- [ ] **2. Unzip it and find `Linux/include`.** That one directory holds both
      `DeckLinkAPI.h` and `DeckLinkAPIDispatch.cpp`. Nothing else from the SDK
      is used.
- [ ] **3. Point `DECKLINK_SDK_DIR` at that directory** — at the directory
      itself, not its parent:
      ```bash
      export DECKLINK_SDK_DIR=/path/to/Blackmagic_DeckLink_SDK_16.0/Linux/include
      ls "$DECKLINK_SDK_DIR"/DeckLinkAPI.h "$DECKLINK_SDK_DIR"/DeckLinkAPIDispatch.cpp
      ```
      Both files must list. If they don't, you are pointing one level off.
- [ ] **4. Build**, adding `sdi-decklink` to whatever features you already use:
      ```bash
      cargo build --release --features sdi-decklink,video-encoder-x264
      ```
      SDI also requires `media-codecs` (on by default) — without it both the
      SDI input and output refuse to start with `sdi_no_media_codecs`, since
      neither can encode or decode.
- [ ] **5. Install Desktop Video on the machine that has the card** (kernel
      driver + `libDeckLinkAPI.so`), from the same support page.
- [ ] **6. Confirm the card is visible** to the OS before blaming the build:
      ```bash
      ls /dev/blackmagic/          # device nodes should be listed
      ```
- [ ] **7. Confirm the edge sees it** — start the edge and check that
      `sdi-decklink` appears in `HealthPayload.capabilities`, and that
      `HealthPayload.sdi_devices[]` lists your ports.

**If you run the edge under the packaged systemd unit**, also do Checklist C
below — the hardened unit blocks the DeckLink device nodes by default.

### Checklist B — build it in GitHub Actions (maintainers)

The release workflow already lists `sdi-decklink` in the feature set for all
three artefacts. It strips the feature at build time whenever no SDK credential
is configured, warns, and continues. So this checklist is entirely about
**making the headers reachable from CI** — no workflow edit is required.

The SDK is **not** vendored into this public repo. It lives in a separate
**private** repo that CI checks out.

- [ ] **1. Get the SDK** exactly as in Checklist A steps 1–2. You want the
      `Linux/include` directory.
- [ ] **2. Create a PRIVATE repo** named `Bilbycast/bilbycast-decklink-sdk`.
      Private matters: nothing is redistributed.
- [ ] **3. Commit ONLY `Linux/include`.** Not `Samples/`, not the `.so`, not
      the installer, not the PDFs:
      ```bash
      mkdir bilbycast-decklink-sdk && cd bilbycast-decklink-sdk
      git init
      cp -r /path/to/SDK/Linux/include .
      ls include/DeckLinkAPI.h include/DeckLinkAPIDispatch.cpp   # both must exist
      git add -A && git commit -m "DeckLink SDK 16.0 headers"
      git tag sdk-16.0
      git remote add origin git@github.com:Bilbycast/bilbycast-decklink-sdk.git
      git push -u origin main --tags
      ```
      CI *locates* `DeckLinkAPI.h` rather than assuming a path, so keeping the
      vendor's nesting or flattening it both work.
- [ ] **4. Generate a deploy key** (an SSH keypair used by one repo):
      ```bash
      ssh-keygen -t ed25519 -N "" -C "bilbycast-decklink-sdk deploy key" \
        -f ~/.ssh/decklink_sdk_deploy
      ```
      This writes `decklink_sdk_deploy` (private) and `decklink_sdk_deploy.pub`
      (public).
- [ ] **5. Add the PUBLIC half as a deploy key** on the SDK repo:
      `bilbycast-decklink-sdk` → Settings → Deploy keys → Add deploy key.
      Paste the contents of `decklink_sdk_deploy.pub`. **Leave "Allow write
      access" unchecked** — CI only reads.
- [ ] **6. Add the PRIVATE half as a secret** on the **edge** repo:
      `bilbycast-edge` → Settings → Secrets and variables → Actions → New
      repository secret. Name it exactly **`DECKLINK_SDK_DEPLOY_KEY`** and
      paste the entire contents of `decklink_sdk_deploy`, including the
      `-----BEGIN OPENSSH PRIVATE KEY-----` and `-----END …-----` lines.
- [ ] **7. Verify before releasing.** Push any commit to `main` and open the CI
      run: the **`cargo check (sdi-decklink)`** step should run and pass. If it
      says *"SDI compile gate skipped"*, the secret is not visible — recheck
      the name in step 6.
- [ ] **8. Cut a release** (`./release-all.sh --yes`). In the release run's
      build logs, the preflight must print
      `OK: DECKLINK_SDK_DEPLOY_KEY is set` and the *Verify binary* step must
      print `OK: SDI compiled in (dl_read_frame present)`. The published
      release notes flip automatically to the SDI-present wording.

**Why a deploy key rather than a personal access token.** A fine-grained PAT
with `Contents: Read` also works and is accepted as `DECKLINK_SDK_TOKEN`, but a
PAT **expires** and is tied to one person's account. Because the preflight warns
rather than blocks, an expired PAT silently drops SDI from every subsequent
release — the exact failure this feature already suffered. A deploy key is
scoped to one repo, belongs to no individual, and does not expire.

**To bump the SDK later**, commit the new headers to the SDK repo. Nothing in
`bilbycast-edge` changes.

### Checklist C — grant the device nodes under systemd

Only if you run the edge from the packaged unit
([`packaging/bilbycast-edge.service`](../packaging/bilbycast-edge.service)).
It runs `DevicePolicy=closed`, so device access is deny-by-default.

Without a grant for each of the card's device nodes, every open the SDK makes
is denied (`EPERM`) and a correctly built SDI binary **enumerates zero cards**.
`api_available()` still returns true (it only needs `libDeckLinkAPI.so`, which
loads fine), but with no device in the status cache the edge does **not**
advertise `sdi-decklink`, so the manager shows no SDI for the node at all. The
boot log names each denied node (see the table below).

The unit grants the node names confirmed on hardware
([#168](https://github.com/Bilbycast/bilbycast-edge/issues/168)):

| Nodes | Cards |
|-------|-------|
| `/dev/blackmagic/io0`…`io7` | Multi-channel cards: a DeckLink Quad 2 has one node per channel. |
| `/dev/blackmagic/dv0`…`dv7` | Single-channel DeckLink SDI cards, one node per card. |

These are `misc` character devices (major 10, minors assigned dynamically), so
the unit's `DeviceAllow=char-blackmagic rwm` class rule cannot match them; the
path rules are what grant access, as for `/dev/rga`. systemd does not glob
device paths, so each node is listed. A listed path that does not exist when
the unit starts is skipped with a log line, so the extras are harmless.

- [ ] **1. Check what your card actually exposes:**
      ```bash
      ls /dev/blackmagic/
      ```
- [ ] **2. Confirm your unit covers them.** The unit shipped with this
      release grants `io0`…`io7` and `dv0`…`dv7`. **A manager-driven upgrade
      replaces only the binary, never the unit**, so a host installed from an
      older release still runs the older list (`io0`…`io7` only, in every
      release up to v0.116.0). For names outside the list — an older unit on
      a `dvN` host, a second Quad 2's `io8`…, more than eight `dvN` nodes,
      another prefix — add the rules in a drop-in, one per line with no
      trailing comment (systemd reads a `#` after the value as part of it and
      drops the rule):
      ```bash
      sudo systemctl edit bilbycast-edge
      ```
      ```ini
      [Service]
      DeviceAllow=/dev/blackmagic/dv0 rw
      DeviceAllow=/dev/blackmagic/dv1 rw
      ```
      Alternatively refresh the unit itself with
      `install-edge.sh --upgrade-installer` ([installation.md](installation.md)).
      That **also moves the node to the latest release**, so prefer the
      drop-in on a production node you are not ready to upgrade.
- [ ] **3. Restart** (after a hand edit, `daemon-reload` first):
      ```bash
      sudo systemctl daemon-reload && sudo systemctl restart bilbycast-edge
      ```
      Path rules resolve when the unit **starts**. A node the driver creates
      later (driver loaded after the edge, card hot-plugged) stays denied until
      the next restart, even when the unit lists it.
- [ ] **4. Confirm** `HealthPayload.sdi_devices[]` is now populated and the
      boot log carries no `sdi.decklink` warning.

**Reading the boot log.** Whenever the DeckLink API enumerates zero devices,
or some device nodes are denied to the edge, the probe logs one `WARN` under
target `sdi.decklink` (`journalctl -u bilbycast-edge | grep sdi.decklink`)
saying which of these it found:

| The warning says | Cause | Fix |
|------------------|-------|-----|
| `… are denied to this process by its device cgroup (EPERM): dv0, dv1 …` | The unit's `DeviceAllow=` list (in a container, the runtime's device rules) does not grant those nodes, or they appeared after the edge started. | Steps 2 and 3 above. |
| `… are denied by file permissions or an AppArmor/SELinux policy (EACCES): …` | File mode and the service user's groups, or an LSM policy. | `ls -l /dev/blackmagic/`, `id bilbycast`, the LSM's audit log. |
| `… although N device node(s) in /dev/blackmagic/ are present and accessible …` | The device nodes are reachable, so look past them: most often the card's firmware is older than the driver (`dmesg` shows `firmware version mismatch`), or Desktop Video's driver and library disagree. | `dmesg \| grep -i blackmagic`; `DesktopVideoUpdateTool --list`, update, reboot. |
| `… /dev/blackmagic/ holds no device nodes …` | No card fitted, the Desktop Video kernel driver is not loaded, or (in a container) the nodes were not passed through. | `lspci \| grep -i blackmagic`, `lsmod \| grep blackmagic` (after a kernel upgrade DKMS rebuilds it on the next boot). |
| `… could not be read (…)` | `/dev/blackmagic/` itself is unreadable: its permissions, or a container whose `/dev` is not the host's. | `ls -ld /dev/blackmagic/`. |

With some nodes denied but other cards enumerating, the warning says how many
devices did enumerate and that the ports behind the denied nodes are missing.
Releases up to v0.116.0 logged a single `capability enabled but no devices
enumerated — Desktop Video is installed; is a card fitted?` for all of these
(and claimed a capability the node did not advertise); on those, start from
`ls -l /dev/blackmagic/`: nodes present means step 2 above or the firmware row,
none means the last-but-one row.

### How CI protects this going forward

`sdi-decklink` used to be compiled **nowhere** in CI, because the release
workflow drops it whenever the credential is absent. That is how the edge's SDI
code drifted ahead of `bilbycast-decklink-rs` — calling `api_available`,
`read_frame_timeout` and a three-argument `write_video_with_ancillary` that
existed in no committed branch — without anything going red (issue #76, item B).

`ci.yml` now carries an **SDI compile gate**: it checks out the SDK headers and
runs `cargo check --all-targets --locked --features sdi-decklink` on every push
and PR from this repo. It is compile-only, so it needs no card and no Desktop
Video. Fork PRs receive no secrets, so it **skips** there with a notice rather
than failing — a contributor who cannot access the SDK is not blamed for it.

## Configuration

```json
{
  "id": "sdi1", "name": "SDI 1", "type": "sdi",
  "device": "DeckLink Quad (1)",
  "format": "auto",
  "pixel_format": "uyvy422",
  "audio_channels": 2,
  "scte35_extraction": true,
  "timecode_extraction": true,
  "captions_extraction": true,
  "video_encode": {
    "codec": "h264_nvenc", "chroma": "yuv420p",
    "tune": "", "preset": "fast", "rate_control": "cbr",
    "bitrate_kbps": 10000, "gop_size": 50
  }
}
```

| Field | Values | Notes |
|-------|--------|-------|
| `device` | SDK display name, e.g. `"DeckLink Quad (1)"` | As listed by the boot probe and `HealthPayload.sdi_devices[]`. |
| `format` | `"auto"` (default, **strongly preferred**) or a DeckLink mode FourCC (`"Hi50"`, `"Hp25"`, …) | A forced mode that mismatches the source makes the card report **no signal and emit bars**. Use `auto`. |
| `pixel_format` | `"uyvy422"` | `"v210"` (10-bit) is rejected at validation — no unpacker yet. |
| `audio_channels` | 0 / 2 / 8 / 16 | 0 = video-only. AAC family output only; encoder-init failure degrades to video-only with a Warning, never kills the flow. |
| `scte35_extraction` | boolean (default `false`) | Translate SCTE-104 VANC cue-out/cue-in/cancel into SCTE-35 PID `0x01FC` (stream type `0x86`). |
| `timecode_extraction` | boolean (default `false`) | Decode SMPTE 12M-2 ATC VANC timecode (DID `0x60`) into a live `InputStats.sdi_stats.timecode` field. Continuous state (updates every frame on a locked source), not an event. |
| `captions_extraction` | boolean (default `false`) | Detect CEA-608/708 caption presence from VANC (DID `0x61`) — presence and cc_count only, not caption text. Fires `sdi_captions_detected` once per session per caption type. |
| `video_encode` | mandatory | Same schema as everywhere else. `chroma` must be `yuv420p` or `yuv422p` at 8-bit (capture is 8-bit 4:2:2); every backend including `h264_auto`/`hevc_auto` works. |

Validation rejects — at config load, not mid-show — `v210`, `bit_depth: 10`,
`chroma: yuv444p`, and non-{0,2,8,16} channel counts.

## Failure modes and events

Three failure modes, deliberately handled differently. All events ride the
`sdi` category with a structured `error_code`:

| Severity | error_code | Meaning / behaviour |
|----------|------------|---------------------|
| warning | `sdi_signal_lost` | Card reports `bmdFrameHasNoInputSource` (cable pulled, source down, forced-mode mismatch). **The flow keeps encoding** the card's bars/black — holding the TS up is what downstream wants — and alarms. The commonest failure; restarts nothing. |
| info | `sdi_signal_restored` | Signal came back. |
| info | `sdi_capture_opened` | Capture (re)opened; message carries raster + rate + session number. |
| info | `sdi_scte35_emitted` | An SCTE-104 cue was translated and emitted; carries event ID and opcode. |
| info | `sdi_captions_detected` | CEA-608 or CEA-708 captions seen for the first time this session; carries the caption type and cc_count. Fires once per type per session — no "lost" transition, since caption gaps are normal even on a healthy source. |
| warning | `sdi_capture_open_failed` | Device open failed; retried every 500 ms until it returns (one event per session, not per retry). |
| warning | `sdi_raster_changed` | Source format changed; session re-opens with `auto` re-detection. Muxer + PTS state persist, so receivers see a clean continuation. |
| warning | `sdi_capture_lost` | Device delivered an error / vanished; re-open loop begins. |
| critical | `sdi_encode_failed` / `sdi_encode_config_failed` | Encoder could not open — fatal for the flow (re-opening the device would not fix a config problem). |
| critical | `sdi_pixfmt_unsupported` / `sdi_encode_chroma_unsupported` | Defensive runtime guards behind the validation rules above. |

Verified on hardware by physically pulling the cable: `sdi_signal_lost` at
T+0, `sdi_signal_restored` on reconnect, stream sustained at full rate
throughout with no session restart.

## Telemetry

**Per-input** — `InputStats.sdi_stats` (additive; absent on non-SDI inputs):

| Field | Meaning |
|-------|---------|
| `signal_present` | Card is locked to a signal *right now* — queryable state, so a manager that connects after a loss still sees it. The byte stream looks healthy during signal loss (bars are encoded deliberately), so bitrate can never tell you this. |
| `signal_losses` | Cumulative transitions — distinguishes a flapping cable from a clean run. |
| `frames_dropped` | Frames the capture shim dropped because **this edge** fell behind the SDI cadence (encoder saturated, thread starved). Invisible to every transport-side counter. Cumulative across re-opens. |
| `sessions` | Capture sessions opened; > 1 means at least one raster change / device re-open. |
| `scte35_cues_emitted` | SCTE-104 cues successfully translated and emitted on the SCTE-35 PID. |
| `timecode` | Latest decoded SMPTE 12M-2 VANC timecode as `HH:MM:SS:FF` (`;` before FF for drop-frame). `None` if no ATC packet has been seen this session — either the source doesn't carry one, or `timecode_extraction` is off. |
| `captions_cea608_present` / `captions_cea708_present` | CEA-608/708 captions detected this session. Sticky (set once, never cleared) — mirrors the `sdi_captions_detected` event's "no lost transition" rule. |

### SCTE-104 trigger extraction

When enabled, generic VANC packets are copied before the DeckLink SDK frame is
released. The edge filters DID/SDID `0x41/0x07`, decodes supported single-op
SCTE-104 messages, and emits SCTE-35 `splice_insert()` sections directly in
the egress TS. Cue-out, cue-in, cancel, pre-roll, break duration and auto-return
are preserved; zero pre-roll becomes an immediate splice with no scheduled PTS.

Encoding, CRC and TS carriage are round-trip unit-tested. Capture plumbing still
needs verification with a live VANC source, and cue semantics have not yet been
tested with a dedicated SCTE-104 inserter.

### Timecode and caption extraction

Issue [#19](https://github.com/Bilbycast/bilbycast-edge/issues/19) asked for
VANC demux to cover three things — SCTE-104, SMPTE 12M timecode, and
CEA-608/708 captions — "the same ancillary bus used by ST 2110-40". The
timecode and caption **decoders** already existed in this codebase
(`engine/st2110/timecode.rs`, `engine/st2110/captions.rs`, both fully unit
tested) but had never been wired to anything — not even ST 2110-40 itself.
This is that wiring, using the same generic VANC capture loop SCTE-104
extraction already established (one pass over each frame's ancillary
packets, filtered by config flag and DID/SDID).

The two are deliberately handled differently, because they behave
differently on the wire:

* **Timecode** arrives on (typically) every frame on a locked source — an
  event per packet would flood the event stream at frame rate for the whole
  duration of the flow. It's surfaced as **live state**
  (`InputStats.sdi_stats.timecode`), not an event: read it whenever you want
  the current value, same as `signal_present`.
* **Captions** fire `sdi_captions_detected` **once per type per session**,
  on the transition from absent to present — mirroring `sdi_signal_lost`/
  `sdi_signal_restored`'s transition-based pattern rather than a per-packet
  flood (CEA-608 in particular can arrive every field). CEA-608 and CEA-708
  are tracked independently; one being present never masks a later
  detection of the other.

**Known, deliberate scope limits** — not gaps to be surprised by:

* **No caption text decode.** Only presence + `cc_count`
  (`CaptionSummary`, as `captions.rs` already produced before this work).
  `captions.rs`'s own module doc already scoped this out: "the full decoder
  pipeline can be added behind an opt-in feature later."
* **No "captions lost" transition.** A gap in caption packets isn't
  necessarily meaningful — captions are legitimately intermittent even on a
  healthy source (no dialogue = no CC data for stretches).
* **ATC SDID `0x60` (LTC) and `0x61` (VITC) are not distinguished** — both
  decode identically via `is_atc_packet`. If a source carries both
  simultaneously, whichever arrives is what's stored (no preference logic).
* **No injection** — this is extraction only, matching the scope of issue
  #19's original ask. The generic VANC-write path
  (`write_video_with_ancillary`) already exists from the SCTE-35 injection
  work, so adding timecode/caption injection later would be a smaller lift
  than SCTE injection was, but it's not part of this work.

Timecode round-trips (including drop-frame and boundary values) and the
caption presence-transition logic (fires once per type, types independent,
no cross-type interference) are unit tested. Hardware verification: SDI
test-signal generators commonly carry ATC timecode by default, making it
easier to verify than SCTE-104 was; captions need a real caption-carrying
source (camera/deck/generator) to verify against, harder to synthesize.

**Per-output (playout)** — `OutputStats.sdi_stats` (additive; absent on non-SDI
outputs):

| Field | Meaning |
|-------|---------|
| `frames_sent` | Video frames successfully scheduled onto the card. |
| `frames_late` | Frames the card displayed **late** (behind their slot but still shown) — a scheduling/CPU-pressure signal, **not** lost picture. Deliberately *not* counted as a drop. Cumulative across re-opens. |
| `frames_dropped` | Frames **dropped** — never presented (card fell behind the cadence, or the edge skipped a frame against a wedged card). Also folded into the generic `packets_dropped`. Cumulative across re-opens. |
| `scte35_cues_injected` | SCTE-35 cues translated and attached as SCTE-104 VANC (counted once per cue). |

**Per-host** — `HealthPayload.sdi_devices[]`, one entry per port, refreshed by
a 10 s background poller (`IDeckLinkStatus` needs no open handle, so this
covers **all** ports — idle ones and ports held by other processes — without
disturbing live flows): signal / reference (genlock) / ancillary lock, busy,
detected raster + colorimetry + field dominance, detected dynamic range
(SDR vs HDR), SDI link config, PCIe link speed and width (an undersized PCIe
slot is a classic invisible cause of capture drops). Every field is optional on
the wire; **absent means "the card did not say", never "no"**.

Idle-port status is not dependable on every card. On the original DeckLink
Quad, at least, a port with no open capture reports `signal_locked: false` and
no `detected_mode` even with a live source plugged in, and the same cable reads
locked the moment a capture opens the port
([#170](https://github.com/Bilbycast/bilbycast-edge/issues/170)). The edge does
not pass that `false` on as "no signal". For a port the card says nobody holds
(`busy: false`), a `false` is trusted only from a record as full as the one the
Quad 2 on `bilby-z440` gives — the one card verified to report idle ports —
which answers the ancillary input lock and both PCIe link fields on every port,
held or not; the original Quad answers none of the three on an idle one. Given
anything thinner, the edge sends no `signal_locked` and sets
`signal_status_unavailable: "idle_port"`, which the manager shows as *Signal
unknown*. The card name cannot tell the two apart — the Quad 2 enumerates as
`DeckLink Quad (n)` as well — so the test is the record, and it errs towards
unknown on any card whose idle record has not been seen: an unknown sends nobody
to the rack, a false "no signal" does. The reason is therefore inferred from
what the record leaves out, not measured: the manager's wording ("this card only
reports signal while the input is running in a flow") is true of the original
Quad, and a card not yet seen that does report idle ports but leaves out any one
of those three fields reads *Signal unknown* too, losing its idle "no signal"
until a capture opens the port. A port held open (by this edge or by another
process), a port whose busy state the card does not report, and a `true` are
all passed through as the card gives them. The card answers once the input runs
in an enabled flow — but a capture opened before its source is patched keeps
smeared thumbnails until it is restarted
([#169](https://github.com/Bilbycast/bilbycast-edge/issues/169)), so restart
such a flow once its source arrives. The rule is
`engine::decklink::idle_signal`.

`bilby-voyager`'s Quad 2 in its `2dhd` profile was commissioned on the same
assumption ([#169](https://github.com/Bilbycast/bilbycast-edge/issues/169)),
and [#175](https://github.com/Bilbycast/bilbycast-edge/issues/175) suspects
the behaviour depends on whether the sub-device is active in the current
profile rather than on the card model. That card is where the 2026-10-21
report behind
[bilbycast-manager#118](https://github.com/Bilbycast/bilbycast-manager/issues/118)
came from — six idle inputs on `DeckLink Quad (1)` to `(6)` reading "no
signal" with live sources patched — so whether this rule reaches that report
depends on the record those idle ports give. **Not
verified on hardware**: which record voyager's idle ports give in that profile
(a full one there would still show an idle port's `false` as "no signal"), and
the original Quad's idle record beyond what #170 reported. The rule is
unit-tested against those two records, the original Quad's as #170 describes it
and `bilby-z440`'s as its health reported it.

**Capability** — `sdi-decklink` on `HealthPayload.capabilities`, advertised
only while the boot probe reached the SDK **and** `sdi_devices` holds at least
one port. A card-less host with Desktop Video advertises nothing (the
capability means "this edge has SDI ports"), and neither does a host whose
device nodes the edge cannot open — see Checklist C.

## SDI output (playout)

`decklink-rs::DecklinkPlayout` implements scheduled video **and audio**
playout against the **card's clock** — a 3-frame pre-roll, then an 8-frame
in-flight window whose completion callbacks pace the writer (no userspace
timers). The caller owns the timeline: `write_video` takes an explicit
`stream_time_90k`, and audio is scheduled via
`bmdAudioOutputStreamTimestamped` on that same 90 kHz timeline, which is what
gives hardware A/V lock (see "One timeline for both essences" below). The card
requires strictly ascending display times, so a `stream_time_90k` that does not
advance is refused (`Error::TimeNotMonotonic`) rather than handed over.
The crate exposes late frames and dropped frames as **separate** counters
(`late_frames()` / `dropped_frames()`) — late means displayed behind its slot
but still shown (soft, scheduling pressure), dropped means never presented
(hard loss); callers should keep them distinct rather than summing them (the
edge integration below does).

Verified by physical loopback on a DeckLink Quad 2: colour bars
(`examples/playout_bars.rs`) scheduled on one sub-device, emerging on its
pair-partner connector, through a BNC loop into another port, captured
through the full edge pipeline and photographed — correct colours, moving
sweep element, `late=0 dropped=0` over 3000 frames.

### Edge integration (`engine/output_sdi.rs`)

```json
{
  "id": "sdi-out1", "name": "SDI monitor", "type": "sdi",
  "device": "DeckLink Quad (1)",
  "mode": "Hi50",
  "pixel_format": "uyvy422",
  "audio_channels": 2,
  "audio_offset_ms": 0,
  "program_number": null,
  "scte35_injection": true
}
```

| Field | Values | Notes |
|-------|--------|-------|
| `device` | SDK display name | Same namespace as the input's. Mind the connector-pair routing below. |
| `mode` | DeckLink mode FourCC, **required** | Playout has nothing to auto-detect from; `"auto"` is rejected at validation. Must match the decoded video's raster — mismatched frames are dropped with `sdi_playout_raster_mismatch`, never displayed garbled. |
| `pixel_format` | `"uyvy422"` | 10-bit playout not yet implemented. |
| `audio_channels` | 0 / 2 / 8 / 16 | 0 = video-only. The flow's audio is decoded (AAC / MP2 / AC-3 / E-AC-3), interleaved into this channel count, and lip-synced to video via the shared playout clock. Fixed 48 kHz — a non-48 kHz track drops with an alarm. |
| `audio_offset_ms` | `-1000..=1000`, default `0` | Operator A/V-sync trim. **Positive delays audio** (plays later — corrects audio-early); **negative advances it** (plays earlier — corrects audio-late). A constant shift on each scheduled audio block's card time; the drift-free sample counter is untouched, so it never accumulates. Use it to null a residual lip-sync offset once measured on a monitor. |
| `program_number` | optional | MPTS down-select, like every other output. |
| `scte35_injection` | boolean (default `false`) | Decode PMT stream type `0x86` cues and attach SCTE-104 DID/SDID `0x41/0x07` to the next three scheduled frames. |

### SCTE-35 trigger injection

When enabled, the selected program's SCTE-35 PID is section-reassembled by
the shared TS demuxer. CRC-valid `splice_insert()` cues are decoded into the
same `Scte104Message` model used by extraction, encoded as single-operation
SCTE-104, and attached to three successfully scheduled SDI frames for receiver
reliability. Line number `0` asks the DeckLink SDK to auto-place the packet in
VANC. Component splices, encrypted sections and non-`splice_insert` commands
are ignored. Event `sdi_scte104_queued` confirms translation and queuing.

The binary codec, CRC validation, section demux and SDK feature build are
automated-test verified. Generic attachment is hardware-verified: 500 1080i50
frames carrying a known 25-byte SCTE-104 packet scheduled with zero late/drops,
and a looped port captured the exact bytes (the SDK placed requested line `0`
on physical VANC line 9). A full edge TS cue → SDI → edge extraction run remains
the final system-level verification.

Pipeline: broadcast subscriber → `TsDemuxer` → H.264/HEVC/MPEG-2 decode
(`VideoDecoder`) → `pack_uyvy422` (the exact inverse of the input's unpacker —
4:2:0 sources upsample chroma by row duplication) → `DecklinkPlayout`. Only
**8-bit 4:2:0/4:2:2** decoded video can be packed to UYVY422; a 4:4:4 or 10-bit
source drops frames with `sdi_playout_chroma_unsupported` rather than displaying
corrupted colour. The
card's completion callbacks pace the pipeline; a bounded hand-off channel
absorbs jitter and drops (counted on `packets_dropped`) rather than buffering
latency. Card-reported **dropped** completions fold into `packets_dropped`;
card-reported **late** completions do **not** — they surface only on
`sdi_stats.frames_late` (see Telemetry above), because a late frame *was*
presented and counting it as loss would misreport a busy host as a broken one.
Keyframe-gated after every decoder (re)open. Failure modes mirror
the input: unsupported mode/device is **fatal** (`sdi_playout_mode_unsupported`
— a retry can never fix a config problem); a device that vanishes mid-run
re-opens with backoff (`sdi_playout_lost` / `sdi_playout_open_failed` /
`sdi_playout_opened`). Cost model: 275 units (CPU decode, 1080p-class).

#### One timeline for both essences

Video and audio are placed on a **single 90 kHz timeline**, anchored so that
the first displayed video frame's PTS is time 0. Each is scheduled from **its
own source PTS**, `pts - anchor`:

* **Video** — the card time comes from the frame's own PTS, snapped to the
  playout mode's frame grid (`FrameGrid::slot_of` → `time_of`), and the slot
  must strictly advance or the frame is dropped. `time_of` is exact rational
  arithmetic (`slot × 90 000 × den / num`), never `slot × frame_duration`: the
  card's frame duration is a whole number of ticks, but 59.94 needs 1501.5, and
  half a tick per frame walks video ~1.2 s away from audio over an hour.
* **Audio** — decoded, interleaved to 48 kHz 32-bit and scheduled timestamped
  at its own `pts - anchor`. The running position then advances by exact sample
  count and re-anchors only on a > 0.5 s divergence (a source discontinuity,
  not accumulated drift).

The "advances drift-free by sample count" property of the audio accumulator is
a statement about **audio versus its own source PTS** — it says nothing on its
own about lip-sync. Sync holds because *both* essences are placed from source
timestamps on the same timeline, so a frame the edge never writes (decode
error, raster mismatch, `Busy`, a keyframe wait after a discontinuity) leaves a
**hole** and every later frame still lands where its timestamp says. Deriving
video's card time from how many writes *succeeded* — as a naive
`writes × frame_duration` counter would — is what silently and permanently
desynchronises the two after a single skipped frame, with nothing in the
telemetry to show it.

Two consequences worth knowing at a rack:

* Audio placed **before** the anchor has no video to pair with and is dropped.
  At startup this is expected and deliberate (video pre-roll has already
  started playback, and dropping past audio is what keeps sync), so it does not
  alarm. A source that steps its PTS *behind* the first video frame mid-run is
  a real fault and raises `sdi_playout_audio_stalled`.
* `audio_offset_ms` shifts only the *scheduled* card time; the sample counter
  tracks the untrimmed position, so the trim is a constant offset that never
  accumulates.

### Hardware gotchas that will cost you a day at a rack

On 8-port Quad cards, **software device numbering interleaves across the
physical connectors** (physical 1–8 = software 1,5,2,6,3,7,4,8), sub-devices
pair as (1,5)(2,6)(3,7)(4,8) sharing adjacent connectors, and a sub-device
playing out while its own connector carries an input **emits on its pair
partner's connector**. Idle outputs emit NTSC black, so a looped input
showing `signal=yes` proves nothing — check `detected_mode`. Full table and
evidence: `bilbycast-decklink-rs/CLAUDE.md`.

**Which connector is physical 1** is the part that costs the day. The table
counts outward from the REF (genlock) connector, as Blackmagic's Desktop Video
Utility diagram draws the card, so physical 1 is the SDI connector next to REF.
Nothing the edge reports carries that: `sdi_devices[]` identifies a port only
by its enumeration index, SDK name and software channel, and a breakout's
spigots can be dressed in any order, REF's included. On `bilby-voyager`
(DeckLink Quad 2 in its `2dhd` profile, eight half-duplex sub-devices) the
walk put physical 1 at the **bottom** connector, so reading the bracket
top-down gives `8, 4, 7, 3, 6, 2, 5, 1` and the documented interleave looks
wrong until you turn it over. Do not assume that orientation holds for another
card, another profile, another chassis or a differently dressed breakout — on
voyager, replacing the original Quad with the Quad 2 behind the same breakout
reversed the channel order. Establish the map per card and per profile, by
walking a live source along the connectors, and again whenever either changes.

Two things make the walk harder than it sounds, and both are worth knowing
before you start:

* **An idle port may not report its signal.** On the original DeckLink Quad,
  at least, a port with no open capture reads `signal_locked: false` whatever
  is plugged into it; the edge reports such a port as signal unknown
  (`signal_status_unavailable: "idle_port"`) rather than as no signal
  ([#170](https://github.com/Bilbycast/bilbycast-edge/issues/170)), but either
  way walking a source along the breakout shows nothing. Make every
  channel an input in an **enabled flow** first — an input in no flow, or in a
  stopped one, never opens the card — then walk. Those captures open dark, and
  a capture that opens dark keeps smeared thumbnails once the source arrives,
  although its encoded output is clean
  ([#169](https://github.com/Bilbycast/bilbycast-edge/issues/169)): restart
  each flow once its real source is patched.
* **The mapping changes with the card's profile**, not only with the card. A
  profile switch renumbers and re-roles the sub-devices — the BNC that fed
  channel 1 feeds a different channel afterwards — so a map taken before one is
  void after it. In the Quad 2's four-sub-device full-duplex profile (`1dfd`)
  channels 5–8 enumerate but will not open for capture at all, so only 1–4 can
  be walked there
  ([#175](https://github.com/Bilbycast/bilbycast-edge/issues/175)).

Write the answer down as a connector label in the manager (the node's **SDI
Devices** panel → **Label connectors**): it is shown on that panel and leads
each port in the **SDI Port** picker of the manager's input and output forms,
is kept while the card is out for service, and is carried in a backup. The
Visual Flow Editor's DeckLink device picker does not show it yet: it lists
sub-devices by SDK name alone, so match a port there by the name the input and
output forms show in brackets after its label. But a
label belongs to the sub-device **name** (`DeckLink Quad (3)`), not to the BNC,
and nothing in the edge or the manager notices when the two part company. After
a profile switch or a card replacement, every label whose name the card still
enumerates is shown against whatever connector now carries that name — so walk
the connectors again after either, and re-enter the labels, or blank the ones
that no longer apply, before anyone picks a port by them.

## Verification techniques (what actually worked)

* **Signal-loss test**: physically pull the cable. Anything less lies —
  the avdevice implementation passed every software test and failed this one.
* **Picture checks**: add a temporary `udp` output (`127.0.0.1:9999`), grab a
  frame with `ffmpeg -i "udp://127.0.0.1:9999?fifo_size=5000000&overrun_nonfatal=1"
  -frames:v 60 -update 1 /tmp/x.png`, and *look at it*. Chroma bugs (ghosting,
  smear, levels shifts) survive every unit test and die on sight.
  **Kill stray ffmpeg processes first** — an interrupted grab stays bound to
  the UDP port and silently eats the stream.
* **Deterministic no-signal**: force a `format` that mismatches the source
  (e.g. `Hp50` against a 1080i50 feed) — reproduces the whole signal-loss
  path without touching the rack.
* **Automated lip-sync, no monitor required**: generate a test clip with a
  short video flash and a short audio tone-step *of different frequency to
  the bed tone* aligned at the same instants (a plain silence/tone pip is
  fragile — a short transient can fail to survive a decode/re-encode cleanly
  enough for onset detection, which reads as a false dropout). Loop it
  through `media_player` → SDI out → SDI in loopback capture, then detect
  video onsets via `ffmpeg -vf signalstats` (YAVG threshold) and audio onsets
  via zero-crossing rate per short window (a frequency step is far more
  robust to codec artifacts than an amplitude/silence step). Compare onset
  timestamps for offset and drift. This is how the 12 h soak's A/V sync was
  verified without physical access to the rack.

## Production readiness

**Verified on hardware** (bilby-z440, DeckLink Quad 2, live 1080i50 source):
capture → encode (x264 + NVENC) → A+V TS; signal-loss/reconnect by physically
pulling the cable; per-port `HealthPayload.sdi_devices[]`; SDI→SDI loopback
video (photographed clean) and audio (measured continuous, lip-synced by the
card clock); config validation rejecting bad chroma/bit-depth/mode at load.

**12-hour soak** (full-duplex SDI in+out, 2-channel embedded audio,
**1080i50**): 12 h 05 m, 716 samples, **0** signal losses, **0** capture/output
drops, 1 capture session (no re-opens), RSS flat at 585 MB (no leak), 100.07 %
frame cadence, **0** segfaults/panics/encode-failures/audio-warnings. The run
is real and it is clean — it is the evidence that capture → encode → mux →
playout holds up for a full shift without leaking, drifting or wedging.

**What the soak does not cover, and why the raster matters.** It ran at
1080i50, where the 90 kHz timestamp arithmetic divides exactly: the video
period is `90 000 × 1/25 = 3600` ticks, and each frame's audio block is
`48 000/25 = 1920` samples = `1920 × 90 000 / 48 000 = 3600` ticks. Both are
integers, so at this raster there is no per-frame residue to get wrong — a run
here cannot exercise the timestamp arithmetic that fractional rasters depend
on, however long it lasts. The fractional (1000/1001) rates are the hard case:
at 59.94 the video period is `90 000 × 1001/60 000 = 1501.5` ticks, at 23.976
it is 3753.75, and the SDK's audio block size must vary at the NTSC rates
(`48 000/29.97 = 1601.6` samples/frame) where the exact factor is 15/8 per
sample. A truncated per-frame step would compound there — on the order of
17 s/day at 23.976 and 29 s/day at 59.94 — which is precisely the regime the
soak says nothing about. Read it as strong evidence for **integer-rate rasters**
(25 / 50 / 30 / 60), and treat 59.94 / 29.97 / 23.98 as unverified on a card —
see "Not yet field-validated" below.

**Automated A/V lip-sync** (media_player → SDI out, loopback capture, a
freq-step test clip — a 200 ms white flash + 200 ms 3 kHz tone-burst aligned
every 1 s on a continuous 1 kHz bed — detected via `signalstats` YAVG for
video and zero-crossing rate for audio): confirmed audio is **not** dropped
(an earlier "pip every 3 s" reading was a measurement artifact of 40 ms
AAC-coded transients, not a pipeline fault — a continuous tone comes back
continuous, 96.7 % active windows, flat RMS) and the A/V offset is **rock
steady with zero drift** across every event. The *absolute* offset is
confounded by the capture/monitor path's own bias and could not be isolated
remotely, so `audio_offset_ms` (below) exists for an operator to null it
against a real reference monitor.

**Robustness properties** built in and worth stating for an operator:

* **Signal loss never drops the transport stream** — the card's bars/black are
  encoded through, an alarm is raised, nothing restarts.
* **No panics on the media path** — malformed/short frames, decode errors,
  unsupported chroma, and a wedged card are all handled (drop + throttled
  alarm, or bounded-wait), never `unwrap`/`panic`. The crate is built for a
  long-running broadcast binary.
* **The reactor never does codec work** — playout decode/encode runs on a
  `spawn_blocking` worker fed by an async demuxer; capture runs its whole
  blocking loop (card read → unpack → encode → mux) inside
  `tokio::task::block_in_place`, which hands the reactor off to another worker
  thread rather than parking it. Neither path does codec work on a reactor
  thread, but they get there differently — `block_in_place` requires the
  multi-thread runtime and would panic under a current-thread one rather than
  degrade.
* **Bounded everywhere** — the hand-off channel drops rather than buffers
  latency; the playout write times out rather than hanging on a dead card;
  an input switch drops the decoder, which re-opens on the new input's first
  keyframe with its H.264 reorder depth seeded from that AU's SPS (a flush
  kept the old input's depth — this frame-threaded decoder cannot be
  re-seeded — so a switch from an IPPP source to a deeper one showed a GOP
  of garbage).

**Not yet field-validated** (works in bring-up, needs hardware not on hand):

* Rasters other than 1080i50 (720p / 1080p50 / 2160p). The **fractional-rate
  (1000/1001) rasters — 59.94 / 29.97 / 23.98 — are the ones to watch**: they
  are the only rates whose 90 kHz timestamps do not divide exactly, so they
  exercise timestamp arithmetic no hardware run has yet covered (see the
  12-hour soak above). Measure A/V drift over hours, not minutes, before
  trusting one on air.
* 8- and 16-channel embedded audio (2-channel verified).
* QSV / VAAPI encoder backends (compile-verified; no Intel/AMD host to date).
* The *absolute* lip-sync number against a real monitor — presence,
  drift-freedom, and linearity of the `audio_offset_ms` trim are all measured
  (see above); only the "what's the real-world offset on my rack" question
  needs eyes on a physical monitor.

**Operational prerequisites**:

* Blackmagic **Desktop Video** installed (kernel driver + `libDeckLinkAPI.so`).
* Run with `tuning.probe_session_limits=false` if NVENC session probing stalls
  startup on this driver.
* `format: "auto"` on inputs; an explicit `mode` FourCC on outputs.
* For broadcast-grade wire pacing on TS egress, grant `CAP_SYS_NICE` (the
  shipped systemd unit does) — unrelated to SDI but logged loudly at boot.

## Known limitations / roadmap

What is **not** delivered from issue #19, stated plainly — these are scope
gaps, not bugs waiting to be found:

* **Embedded audio lands as AAC-in-MPEG-TS. There is no bit-transparent PCM
  path onto the ST 2110-30/-31 bus.** `sdi_io` de-embeds the card's PCM and
  immediately re-encodes it: `setup_audio` accepts the AAC family only
  (`aac_lc` / `he_aac_v1` / `he_aac_v2`) and stamps `stream_type 0x0F` into the
  PMT. The SDI input does not route through `engine::input_pcm_encode`, so
  `s302m` and raw-PCM carriage are unavailable and the samples are lossily
  coded before any other output sees them. Whatever a downstream PCM output
  emits is therefore a **PCM → AAC → PCM** round-trip, never the card's
  original samples — tolerable for monitoring and for many distribution paths,
  but not what a -30/-31 essence bus implies, and for ST 2110-31 (AES3
  transparent) the round-trip defeats the point of the standard.
* **An ST 2110-30 output on an SDI flow does carry audio — but judge it as a
  coded feed, not an AES3 tie-line.** `InputConfig::Sdi` is in
  `engine::audio_decode::input_can_carry_ts_audio`, so a PCM-only audio output
  (ST 2110-30/-31, `rtp_audio`) on the same flow builds the TS→AAC→PCM bridge
  in `st2110_io::run_st2110_audio_output` and emits real PCM rather than
  forwarding raw TS at a receiver expecting RFC 3190. What arrives is the
  round-trip above, with AAC's coding loss and its added latency baked in.
  There is no configuration that gets the card's original samples onto a -30
  essence stream.
* **VANC extraction exists, but there is no SDI → ST 2110-40 path and no
  caption text.** `decklink-rs` hands every captured VANC packet up on
  `CapturedVideo.ancillary`, and `sdi_io` parses it behind the three
  `scte35_extraction` / `timecode_extraction` / `captions_extraction` switches
  — but each lands somewhere narrow: SCTE-104 becomes a SCTE-35 section on a TS
  PID, SMPTE 12M ATC becomes `InputStats.sdi_stats.timecode`, and captions are a
  **presence flag** (`captions_cea608_present` / `captions_cea708_present` plus
  a one-shot `sdi_captions_detected` event), never decoded text. Nothing
  re-emits any of it as RFC 8331 ancillary RTP, so an ST 2110-40 output on an
  SDI flow forwards the flow's TS bytes, not the card's ANC. All three parsers
  are unit-verified only; none has met a live VANC source. Separately,
  `sdi_devices[].ancillary_locked` is a **status bit** off `IDeckLinkStatus`
  saying the card's ANC stream is locked — it carries no payload and is not
  evidence that anything was extracted.
* 10-bit (`v210`) capture unpack — unlocks the 10-bit HEVC hardware paths.
* HW-decode for the playout path (CPU decode only today); audio resampling (48 kHz-only today); Opus/AC-4 playout audio.
* 8/16-channel embedded audio and non-1080i50 rasters are implemented but
  not yet hardware-verified.
* Genlock: playout free-runs against the card clock today (`reference_locked`
  is surfaced per-port so an operator can see whether house reference is
  patched, but nothing reads it back — see "Clocking" above for why that keeps
  two SDI ports from ever being treated as co-clocked).
* Device control (input-connection selection, Quad profile switching) is
  deliberately out of scope until an ownership model exists — a profile
  switch reassigns channels under running flows.

## Upstream fixes discovered during this work

Bring-up surfaced seven pre-existing bugs, none SDI-specific. Each is fixed
on its own branch for independent review: NVENC-fatal `tune`/`preset`
defaults (`fix/nvenc-tune-default`), the 4:2:2→4:2:0 scaler-skip chroma
corruption + full-range scaler target (`fix/scaler-chroma-mismatch` +
video-crates `fix/planar-yuv-layout`), the 90 kHz/1-fps timebase segfault
(`fix/encoder-timebase-90k`, plus `set_pts_90k` here and in ST 2110), silent
standalone-edge encoder failures (fixed inline), and a `PKG_CONFIG_PATH`
override in `libffmpeg-video-sys` (`fix/pkg-config-path-inheritance`).
