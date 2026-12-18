# Codec / Encoder / Decoder / Transcoder Reference

Canonical support matrix for every video and audio codec backend in
`bilbycast-edge`. Cross-linked from
[`docs/transcoding.md`](transcoding.md) and from `CLAUDE.md`'s feature-flag
table. The host runtime probe (`engine::hardware_probe`) layers
per-driver / per-host gates on top of the matrix below; this document
captures the **static** support shape and the **resolver** behaviour for
the `*_auto` codec strings.

## Decision tree — which codec do I pick?

For most operators the answer is **`h264_auto`** (or **`hevc_auto`**) on
the `video_encode.codec` field. The edge resolves Auto on flow start
against the host's probed capabilities and the requested
chroma + bit-depth, picking the cheapest backend that handles the
combination. The resolver chain is:

| Family + chroma + bit-depth | Resolver chain (head → tail) |
|---|---|
| H.264 + 4:2:0 + 8-bit (the dominant distribution path) | RKMPP (Rockchip) ≻ NVENC ≻ QSV ≻ VAAPI ≻ libx264 |
| H.264 + anything else | libx264 (no HW H.264 supports 4:2:2 / 10-bit / 4:4:4) |
| HEVC + 4:2:0 + 8-bit | RKMPP (Rockchip) ≻ NVENC ≻ QSV ≻ VAAPI ≻ libx265 |
| HEVC + 4:2:0 + 10-bit | NVENC ≻ VAAPI ≻ QSV ≻ libx265 |
| HEVC + 4:2:2 + 8-bit | VAAPI (Intel iHD) ≻ libx265 |
| HEVC + 4:2:2 + 10-bit | VAAPI (Intel iHD) ≻ libx265 |
| HEVC + 4:4:4 + any | libx265 (HW backends reject NV24 today) |

Operators who need wire-level reproducibility (e.g. for compliance
deployments) pick an explicit backend and the manager UI cross-validates
the chroma + bit-depth combo before flow start.

## Video encode — pixel-format / bit-depth matrix

| Backend | 4:2:0 / 8 | 4:2:2 / 8 | 4:2:0 / 10 | 4:2:2 / 10 | 4:4:4 |
|---|:-:|:-:|:-:|:-:|:-:|
| **libx264** (CPU, `video-encoder-x264`) | ✓ | ✓ | ✓ | ✓ | ✓ |
| **libx265** (CPU, `video-encoder-x265`) | ✓ | ✓ | ✓ | ✓ | ✓ |
| **h264_nvenc** (NVIDIA, `video-encoder-nvenc`) | ✓ | ✗ | ✗ | ✗ | ✗ |
| **hevc_nvenc** (NVIDIA, `video-encoder-nvenc`) | ✓ | ✗ | ✓ | ✗ | ✗ |
| **h264_qsv** (Intel, `video-encoder-qsv`) | ✓ | ✗ | ✗ | ✗ | ✗ |
| **hevc_qsv** (Intel, `video-encoder-qsv`) | ✓ | ✗ | ✓ | ✗ | ✗ |
| **h264_vaapi** (Linux, `video-encoder-vaapi`) | ✓ | ✗ | ✗ | ✗ | ✗ |
| **hevc_vaapi** (Intel iHD Tiger Lake+) | ✓ | ✓ | ✓ | ✓ | ✗ (NV24 deferred) |
| **hevc_vaapi** (AMD radeonsi) | ✓ | usually ✗ | ✓ | usually ✗ | ✗ |
| **h264_rkmpp** (ARM Rockchip RK3568/RK3588, `video-encoder-rkmpp`) | ✓ | ✗ | ✗ | ✗ | ✗ |
| **hevc_rkmpp** (ARM Rockchip RK3568/RK3588) | ✓ | ✗ | ✗ | ✗ | ✗ |

**Implication for broadcast 4:2:2 contribution:** on NVIDIA-only and
AMD-only hosts there is no GPU path for 4:2:2 10-bit; libx265 is the
fallback. Intel Tiger Lake+ iGPUs have the full broadcast HEVC matrix
through VAAPI.

Static rejection happens at config validation (`config/validation.rs`)
**and** at encoder open (`video_engine/src/video_encoder.rs`) so an
operator who bypasses the manager UI still gets a precise error before
any frame is encoded.

## Video decode — coverage by path

| Backend | Display output (KMS) | TS → TS transcode (input decode) | Notes |
|---|:-:|:-:|---|
| **libavcodec** (CPU) | ✓ (fallback) | ✓ (the universal path) | Every format, every bit-depth |
| **NVDEC** (`video-decoder-nvdec`) | ✓ zero-copy scanout | ✓ (Auto resolves it on NVIDIA hosts) | x86_64; 4:2:0 only |
| **QSV-decode** (`video-decoder-qsv`) | ✓ | ✓ (Auto resolves it on Intel iGPU hosts) | x86_64; 4:2:0 only |
| **VAAPI-decode** (`video-decoder-vaapi`) | ✓ zero-copy DMA-BUF | ✓ (Auto preferred on Intel iHD / AMD radeonsi) | Linux; Intel iHD does 4:2:2 + Main10 |
| **RKMPP-decode** (`video-decoder-rkmpp`) | ✓ zero-copy DRM_PRIME | ✓ (Auto resolves it on Rockchip hosts) | aarch64 Rockchip RK3568 / RK3588 only. **8-bit 4:2:0 only** — the DRM hwcontext RKMPP rides on reports `sw_format` for `DRM_FORMAT_NV12` and nothing else (mainline libdrm has no `DRM_FORMAT_NV12_10`), so a 10-bit stream cannot be downloaded to sysmem and the output demotes to CPU decode. **No MPEG-2**: the vendored rkmpp FFmpeg fork registers no MPEG-2 decoder, so `(Rkmpp, Mpeg2)` maps to `None` and MPEG-2 is pinned to CPU. Shipped enabled in the `*-aarch64-linux-rockchip` artefact. |

**Auto resolution priority** (display + transcode share the same
priority via [`resolve_display_decoder`] and [`resolve_transcode_decoder`]):

```
VAAPI ≻ NVDEC ≻ QSV ≻ RKMPP ≻ CPU
```

RKMPP sits second-to-last but is never actually contending: it only ever
compiles on ARM Rockchip, where VAAPI / NVDEC / QSV do not exist, so on
those boards it is the only hardware option ahead of the CPU last resort.

The display path also relies on KMS atomic-commit zero-copy (VAAPI →
DRM PRIME); the transcode path doesn't get the same fast path but
benefits from offloading decode to dedicated silicon.

## Audio codec matrix

| Codec | Encode backend | Decode backend | Sample rates exposed in UI | Channels | Notes |
|---|---|---|---|---|---|
| **AAC-LC** | FDK-AAC in-process (`fdk-aac`) | FDK-AAC | 8 k–48 k | 1–6, 8 (mono–5.1, 7.1; 7 is refused) | Production AAC; lowest latency. 7.1 goes out as channel configuration 0 with a program_config_element; decoded, 7.1 is eight channels (fdk-aac's default downmix to six is switched off) |
| **HE-AAC v1** | FDK-AAC in-process | FDK-AAC | 8 k–48 k | 1–2 | SBR adds chroma-bandwidth dependency |
| **HE-AAC v2** | FDK-AAC in-process | FDK-AAC | 8 k–48 k | 2 (stereo only) | Parametric Stereo — manager UI hard-filters mono |
| **Opus** | libopus via libavcodec in-process (`media-codecs`); ffmpeg-subprocess `-c:a libopus` fallback when `media-codecs` off | libopus via libavcodec | 48 k | 1–2 | Encode surface is WebRTC only (MPEG-TS has no standard Opus mapping). Decode wired (transcode-from-Opus-on-TS works). Opus-in-TS reaches a WebRTC output without either: passed through packet for packet when no `audio_encode` is set (mono / stereo single-stream only) |
| **MP2** | libavcodec | libavcodec | 32 k / 48 k | 1–2 | DVB-T / SD broadcast |
| **AC-3** | libavcodec | libavcodec | 32 k / 44.1 k / 48 k | 1–6 (5.1) | ATSC / Blu-ray |
| **E-AC-3** | (passthrough only) | libavcodec | — | 1–7.1 | UHD ATSC 3.0 |
| **PCM (ST 2110-30 / -31)** | passthrough | passthrough | 48 k / 96 k | 1–16 | Hardcoded sample-rate in config; auto-detect deferred |
| **SMPTE 302M** | inline mux | inline demux | matches input | matches input | `transport_mode: audio_302m` on SRT / UDP / `rtp_audio` |

## Cross-architecture build matrix

| Host class | What `video-encoders-full` ships | What runtime probe activates |
|---|---|---|
| x86_64 NVIDIA Linux | x264 + x265 + NVENC + QSV + VAAPI + (NVDEC + QSV-dec + VAAPI-dec) | NVENC + NVDEC + (x264 / x265) |
| x86_64 AMD Linux | same | VAAPI encode + decode + (x264 / x265) |
| x86_64 Intel iGPU Linux | same | QSV + VAAPI (encode + decode) + (x264 / x265) |
| aarch64 NVIDIA (Jetson) | x264 + x265 + NVENC + NVDEC + VAAPI + VAAPI-dec (no QSV — Intel iGPU is x86_64-only) | NVENC + NVDEC + (x264 / x265) |
| aarch64 AMD APU SBC | same | VAAPI + (x264 / x265) |
| aarch64 Rockchip (RK3568 / RK3588) | x264 + x265 + **RKMPP** (no NVENC / QSV / VAAPI — none exist on Rockchip) | RKMPP + (x264 / x265) |
| Apple Silicon (`aarch64-apple-darwin`) | VideoToolbox compiles cleanly via `cfg(target_os = "macos")` but is not in the release matrix today | (n/a) |

The aarch64-no-QSV decision is correct (Intel iGPU is x86-only).
Apple Silicon CI is a planned artefact channel.

**Rockchip (RKMPP).** `h264_rkmpp` / `hevc_rkmpp` (present in upstream FFmpeg
since 8.1) are **8-bit 4:2:0 only** — the RK3568 / RK3588 VEPU has no 4:2:2,
no 4:4:4, and no 10-bit encode path (10-bit on RK3588 is a *decode*-only
capability, which the VPU also does but bilbycast doesn't yet select). A
10-bit or 4:2:2 request on a Rockchip box therefore falls back to libx265
(SW) — the `h264_auto` / `hevc_auto` resolver places `rkmpp` first in the
4:2:0-8-bit chains only, so it can never be picked for a format it can't do.
`video-encoder-rkmpp` links `librockchip_mpp` >= 1.3.8 via pkg-config, so it
builds on **any aarch64 host that has the Rockchip MPP userspace dev package**
(`librockchip-mpp-dev`) — the VPU / `/dev/mpp_service` is a *runtime* dependency
only and is **not** needed to compile. There is no `rockchip_mpp` on x86_64, so
it is excluded from the x86_64 `video-encoders-full` composite. The release
matrix ships it as a dedicated **`aarch64-linux-rockchip`** artefact (built on a
stock `ubuntu-24.04-arm` runner with `librockchip-mpp-dev` from
`ppa:jjriek/rockchip-multimedia`); the generic `aarch64-linux-full` build omits
it because `librockchip_mpp` links **dynamically** and its `NEEDED` entry would
otherwise break the binary on non-Rockchip ARM hosts. An edge compiled with
rkmpp reports upgrade variant `rockchip` and auto-selects that artefact. Runtime
needs a Rockchip BSP kernel exposing the MPP driver (`/dev/mpp_service`), the
BSP's `librockchip_mpp.so`, and the running user in the `video` group.

**Known RKMPP limitation — on-demand forced IDR.** The seamless-input-switch
path, a WebRTC viewer's keyframe request (PLI / FIR) and CMAF's GOP tiling ask
the encoder for an immediate keyframe (`force_next_keyframe()` →
`AVFrame.pict_type = AV_PICTURE_TYPE_I`). libx264, libx265, NVENC, QSV and
VAAPI code it as an IDR. NVENC, QSV and libx265 do so only since
ffmpeg-video-rs#7, which opens them with their wrapper's `forced-idr`
(`forced_idr` on QSV) option set and libx265 closed-GOP. Before it NVENC coded
a forced intra picture (`NV_ENC_PIC_FLAG_FORCEINTRA`) and QSV a non-IDR I
frame, neither flagged a keyframe, so each resynced on its next natural IDR.
libx265 coded a non-IDR `TRAIL` I picture, not flagged a keyframe, when the
request came within x265's `min-keyint` of the last keyframe (min(fps, GOP /
10) frames: 5 at the default two-second GOP at 25 fps), and past it a CRA: a
random-access point flagged a keyframe, whose leading pictures still reference
the pictures before it. At that default most forced frames were CRAs already,
and its natural keyframes after the first were CRAs too. (Measured on an
Arrow Lake iGPU for QSV and with x265 4.1; NVENC from the issue, on a GTX
1080 Ti.) libx265 needs both settings: the option makes a request inside
`min-keyint` a keyframe, and the closed GOP makes every keyframe, forced or
natural, an IDR rather than a CRA. The Rockchip MPP encoders do **not** honour the
request — upstream `rkmppenc.c` has no input-side forced-IDR path (it needs the
out-of-band `MPP_ENC_SET_IDR_FRAME` control call). So on RKMPP an input switch
resyncs on the encoder's next GOP IDR instead of instantly. Mitigation: keep `gop_size`
modest on Rockchip flows that switch inputs often. A vendored `rkmppenc`
patch to wire the forced-IDR control is tracked as a hardware-verified
follow-up.

## Capability strings on `HealthPayload.capabilities`

Edges advertise the following strings when the matching feature is
compiled in AND the runtime probe finds the underlying driver / GPU
usable. The manager UI keys per-output codec dropdown options off
these strings — anything that's missing is disabled in the UI with a
tooltip.

| Capability | Source | Meaning |
|---|---|---|
| `video-encode` | `video-encoder-{x264,x265,nvenc,qsv,rkmpp}` (any) | Edge can re-encode video |
| `video-encoder-x264` | `video-encoder-x264` | libx264 available |
| `video-encoder-x265` | `video-encoder-x265` | libx265 available |
| `video-encoder-nvenc` | `video-encoder-nvenc` | h264_nvenc / hevc_nvenc available |
| `video-encoder-qsv` | `video-encoder-qsv` | h264_qsv / hevc_qsv available |
| `video-encoder-vaapi` | `video-encoder-vaapi` | h264_vaapi / hevc_vaapi available |
| `video-encoder-rkmpp` | `video-encoder-rkmpp` + runtime probe | h264_rkmpp / hevc_rkmpp available (Rockchip RK3568/RK3588) |
| `video-decoder-nvdec` | `video-decoder-nvdec` + runtime probe | NVDEC decode available (transcode + display) |
| `video-decoder-qsv` | `video-decoder-qsv` + runtime probe | QSV decode available |
| `video-decoder-vaapi` | `video-decoder-vaapi` + runtime probe | VAAPI decode available |
| `video-decoder-rkmpp` | `video-decoder-rkmpp` + runtime probe | RKMPP decode available (Rockchip RK3568/RK3588); shipped in the `*-aarch64-linux-rockchip` artefact |
| `display` | `display` + ≥ 1 KMS connector enumerated | Local-display output usable |
| `mv-compositor` | `multiviewer` + one of `video-encoder-{x264,x265,nvenc,qsv}` | Mosaic compositor (multiviewer wall) usable. Only those four satisfy the gate — a build whose only encoder is VAAPI or RKMPP advertises nothing |
| `sdi-decklink` | `sdi-decklink` + boot probe reached the SDK + ≥ 1 card in the status poller's cache | SDI capture / playout usable. Card presence comes from the poller, so it tracks hot-plug in both directions rather than freezing the boot enumeration — except that under the packaged systemd unit a card's device nodes created after the service started stay denied until a restart ([sdi.md](sdi.md#checklist-c--grant-the-device-nodes-under-systemd), Checklist C) |
| `fdk-aac` | `fdk-aac` | In-process AAC family |
| `media-codecs` | `media-codecs` (default on) | libavcodec for video decode + Opus / MP2 / AC-3 audio decode |
| `webrtc` | `webrtc` (default on) | WHIP / WHEP supported |
| `tls` | `tls` (default on) | HTTPS + RTMPS |
| `replay` | `replay` (default on) | Recording + clip playback |
| `pid_bus_switch_clocks` | always (after 0.117.0) | The legs of a flow-assembly Switch slot may be on different clocks, as long as the whole program follows every Take. An older edge refuses such a plan (`pid_bus_master_clock_mismatch`) |
| `pid_bus_pcr_feed` | always (after 0.118.0) | An assembled program carries the PCR its input sends on a PID of its own, which no slot reads, on its `PCR_PID`, and a Take or a plan swap to such an input waits for that PCR. An older edge sends such a program with no PCR, and a Take to it holds the program off air (`pid_bus_take_no_pcr`) |
| `hitless_leg_hot_add` | always (after 0.119.0) | `add_input` of an input the running flow assembly reads as a Hitless slot's leg starts it, and the slot takes it in place, its leg list unchanged. An older edge refuses it (`hitless_leg_change_requires_restart`) |

The `resource_budget.hw_encoder_chroma` block on the same payload
carries the per-(codec, chroma, bit-depth) matrix with one boolean per
cell — that is the source of truth the manager UI reads when graying
out 4:2:2 chroma against NVENC, etc.

## Cost model — pixel-rate awareness

Per-flow cost units are computed by
[`engine::hardware_probe::compute_flow_cost_units`] off a
`FlowCostPlan` precomputed by [`engine::flow::derive_cost_plan`]. The
**video encode** units scale with pixel rate:

```
units = base × (width × height × fps) / (1920 × 1080 × 30)
        × 1.5    if bit_depth == 10
        × 1.33   if chroma == yuv422p
        × 2.0    if chroma == yuv444p
```

`base` is **100** for HW backends and **500** for SW. Floored at the
per-output baseline so a 240p test pattern stays at the per-output
weight; ceilinged at 100 000 to keep a misconfigured 16K120 flow from
overflowing the running total.

| Profile | Approx units (cost helper) |
|---|---|
| 1080p25 H.264 4:2:0 8-bit on NVENC | ~83 (clamped to 100 baseline) |
| 1080p50 H.264 4:2:0 8-bit on NVENC (3G-SDI tier-1 baseline) | 167 |
| 1080p59.94 H.264 4:2:0 8-bit on NVENC | 200 |
| 1080p50 HEVC 4:2:2 10-bit on NVENC (broadcast contribution) | 313 |
| 4K30 H.264 4:2:0 8-bit on NVENC | 400 |
| 4K50 HEVC 4:2:2 10-bit on libx265 (broadcast contribution) | ~6 650 |
| 4K59.94 HEVC 4:2:2 10-bit on libx265 (broadcast contribution) | ~7 980 |
| 1080p50 H.264 4:2:0 8-bit on libx264 | 833 |
| 4K59.94 HEVC 4:2:0 8-bit on libx265 | 4 800 |

Tier-1 production reference rates: **1080p50 ≈ 2.07 Gbps RFC 4175
YUV422 10-bit**, **1080p59.94 ≈ 2.48 Gbps**, **2160p50 ≈ 8.28 Gbps**.
720p was tier-2 in the legacy SDI era and is not exercised in the
broadcast-grade test matrix today.

The total per-host budget is `1000 + 200 × physical_cores`, so a 4-core
edge gets 1800 units (one 4K30 NVENC flow + headroom), a 32-core EPYC
gets 7400 (which fits the 4K60 4:2:2 contribution profile but only with
no other transcoding work).

## Verification commands per host class

End-to-end sanity check on each host class:

1. **Pixel-format probe truth** — start the edge and curl
   `/api/v1/stats/health`. Confirm:
   * Tiger Lake+ Intel iHD: `hw_encoder_chroma.hevc_vaapi_yuv422_10bit = true`
   * AMD radeonsi: `hw_encoder_chroma.hevc_vaapi_yuv422_10bit = false`
   * Anywhere with NVENC: every `hevc_nvenc_yuv422_*` cell is `false`.

2. **Auto resolution lands on the right backend.** Create a flow with
   `video_encode.codec = "h264_auto"`, chroma `yuv420p`, 8-bit. Watch
   the edge logs: the line
   `video_encode auto-resolved 'h264_auto' → <backend>` confirms the
   resolver picked the expected one for the host (NVENC on NVIDIA, QSV
   on Intel without VAAPI preference, VAAPI on AMD).

3. **4:2:2 10-bit transcode rejects on AMD, accepts on Intel iHD.**
   Create a flow with `video_encode.codec = "h264_nvenc"`, chroma
   `yuv422p`. Manager preflight returns HTTP 422 +
   `error_code: encoder_chroma_not_supported` before the WS round-trip.
   Switch the codec to `hevc_auto` — flow starts with `hevc_vaapi` on
   Intel iHD, `libx265` on AMD.

4. **HW transcode decode activates** when `video_encode.hw_decode =
   "auto"` (or unset — Auto is the default). Edge logs
   `ts_video_replace: opened HW decoder (backend=Vaapi)` (or NVDEC /
   QSV). Run `perf top` against the edge process and confirm
   `av_hwframe_transfer_data` is in the hot path (sysmem download) but
   `libavcodec_decode` is not (the source decode runs on the GPU).

5. **HDR-on-SDR-panel warning** — connect a non-HDR HDMI panel, route
   an HDR10 source through a `display` output. The manager Events tab
   should surface the
   `category: display, error_code: display_hdr_tonemap_active`
   warning exactly once per flow start.

6. **Resource impact tile reflects pixel rate.** Start one 1080p50 H.264
   4:2:0 8-bit on NVENC and one 4K59.94 HEVC 4:2:2 10-bit on libx265 on
   the same host. The Resources card should show roughly a 167 : 7980
   unit ratio between the two flows.

7. **Cost-budget oversubscription warning fires** when the second
   instance of `h264_nvenc` exceeds the probed
   `nvenc_max_sessions`. Manager event:
   `category: system_resources, error_code: hw_encoder_oversubscribed`.

## Build channels

The release workflow ships three artefacts per tag, all of them **full**
builds (every video codec backend the edge knows about, bundled — with HW
decoders for both display and transcode use). Combined work is AGPL with
GPL terms on the GPL portions (see shipped `NOTICE.full`):

* **`*-x86_64-linux-full`** (`cargo build --release --features
  video-encoders-full`) — x264 + x265 + NVENC + QSV + VAAPI encoders and
  NVDEC + QSV + VAAPI decoders.
* **`*-aarch64-linux-full`** (explicit feature list) — same set **minus
  QSV** (Intel iGPU is x86_64-only).
* **`*-aarch64-linux-rockchip`** — the aarch64 full set plus RKMPP
  (`h264_rkmpp` / `hevc_rkmpp`, 8-bit 4:2:0) encode + decode and the RGA
  DMA-buf transfer path (`rga-transfer`), for RK3568 / RK3588.

There is no default-only (`*-linux`, AGPL-without-encoders) artefact in the
matrix — the plain `cargo build --release` default feature set (no software
video encoders) is still buildable from source, it is just not published as
a download. SDI (`sdi-decklink`) is compiled into the `-full` / `-rockchip`
artefacts when the `DECKLINK_SDK_TOKEN` secret is present; if it is absent
the workflow strips the feature and the build continues, so a full artefact
may ship without SDI.
