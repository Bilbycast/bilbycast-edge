# CMAF / CMAF-LL Output

A deep reference for the bilbycast-edge CMAF output type. The short
per-field schema lives in [`docs/configuration-guide.md`](configuration-guide.md#cmaf--cmaf-ll-output);
this document covers architecture, performance characteristics, ingest
compatibility, and DRM workflow.

## Overview

The CMAF output publishes fragmented-MP4 segments (ISO/IEC 23000-19 CMAF
media profile) to an operator-supplied HTTP push ingest. One edge flow
can emit both HLS (`.m3u8`) and DASH (`.mpd`) manifests against the same
segments, so a single CMAF flow reaches Apple and Android/Widevine
players without transcoding twice. Supports:

- **Video**: H.264 or HEVC passthrough, or re-encode with explicit GoP
  alignment via one of ten named backends — `x264`, `x265`,
  `h264_nvenc`, `hevc_nvenc`, `h264_qsv`, `hevc_qsv`, `h264_vaapi`,
  `hevc_vaapi`, `h264_rkmpp`, `hevc_rkmpp` — subject to the matching
  `video-encoder-*` Cargo feature. **`h264_auto` / `hevc_auto` / `auto`
  are refused at config load on a CMAF output**, where the generic
  validator would accept them and resolve per host at flow start: the
  CMAF re-encoder resolves no `*_auto` alias, so accepting one used to
  load and then leave the re-encoder unset at flow start — publishing the
  source encoding under a config that says it is being re-encoded.
- **Audio**: AAC-LC / HE-AACv1 / HE-AACv2 passthrough, or re-encode via
  the in-process fdk-aac backend. A re-encode's samples are raw access
  units, the encoder's ADTS header taken off, and its `esds` names what
  that header does — for HE-AAC its core (24 kHz for a 48 kHz target, v2's
  mono), SBR / PS implicit, the core's rate also the track timescale, as a
  passed-through HE-AAC source's track says. Before edge#210 every sample
  kept its ADTS header inside the `mdat` and the track announced the
  target rate under AAC-LC. A PCE-signalled source (channel configuration
  0, ISDB-T 1seg) gets a track only once a frame carrying its
  program_config_element has arrived, and that PCE goes into the `esds`
  (Warning `aac_channel_layout_missing` after five seconds without one); a
  7.1 target's `esds` carries the PCE of its layout. See
  [transcoding.md](transcoding.md#aac-channel-layouts-the-header-does-not-name).
  Audio is **muxed into the same
  fragment as the video** — one `moof` addressing both tracks — so a
  browser needs a single MSE SourceBuffer and there is no second
  timeline to keep aligned. The audio run in a fragment tiles the audio
  grid exactly: its last sample runs to the next audio frame's own DTS,
  so audio may end up to one AAC frame (21 ms at 48 kHz) *after* the
  video cut. That is deliberate and matches ffmpeg's muxer — truncating
  the last sample to the video cut leaves a hole before the next
  fragment, and Chrome's MSE answers a hole with a discontinuity on the
  shared SourceBuffer, dropping the *picture* to the next IDR while the
  audio plays on (edge #149). Two configurations are **video-only**, and
  both say so at startup: `low_latency: true` (a chunk carries one
  track) and `encryption` (CENC covers video only). See Limitations.
- **Delivery**: whole-segment HTTP PUT (`low_latency: false`) or
  chunked-transfer streaming PUT (`low_latency: true`, LL-CMAF) with
  per-segment `moof + mdat` chunks emitted every `chunk_duration_ms`
  and advertised via HLS `#EXT-X-PART` and DASH
  `availabilityTimeOffset`.
- **Encryption**: ISO/IEC 23001-7 Common Encryption — `cenc` (AES-128
  CTR) and `cbcs` (AES-128 CBC, 1:9 block pattern; FairPlay) with
  ClearKey PSSH plus verbatim passthrough of operator-supplied Widevine
  / PlayReady / FairPlay PSSH boxes.

The CMAF subsystem lives under `src/engine/cmaf/` as the sibling of
`src/engine/output_hls.rs` — both are HTTP-push segmented outputs, but
HLS emits MPEG-TS `.ts` segments and CMAF emits `.mp4` / `.m4s`.

## Threading and performance

CMAF is designed to never block the broadcast subscriber, matching the
project-wide "never block the data path" invariant.

- **The intake** (`intake.rs`) is a task of its own per output that does
  nothing but move packets from the flow's broadcast into a queue for the
  output's loop. The loop awaits the origin in places — the low-latency
  segment close (`finish()`), the init and playlist PUTs — and while it
  waits nothing else reads the broadcast, whose ring is sized in packets:
  16,384 on a standard flow, about 2.4 s of an SDI feed when it broadcast
  one 188-byte TS packet per message (until edge#166; seven to a message
  since, about 17 s). A longer wait used to come back as
  `Lagged`, a hole in every rendition (bilby-voyager, 2026-10-22: every
  output of five sessions lagged in the same millisecond, 3–4 s at a time).
  With the intake, a waiting output falls behind and catches up instead.
  - **Its budget is memory, 32 MiB per output** (`INTAKE_BUDGET_BYTES`),
    held only while the output is behind. Each packet is charged its payload
    plus its overhead — the queue slot holding the packet and its arrival
    time, the shared header of its `Bytes`, the allocator's own — because a
    188-byte packet is no bigger than those together. In time that is about
    15 s of a 10 Mbit/s feed of 188-byte messages and 24 s of 1316-byte
    datagrams — SDI's shape since edge#166 — at the same rate.
  - **And 256 MiB between every intake on the node** (`NODE_INTAKES`,
    `NODE_INTAKE_BUDGET_BYTES`), because the per-output budget alone bounds
    nothing node-wide: the renditions of a flow share one origin
    connection, so a stall that fills one fills them all, and a node carries
    as many outputs as are configured. Five DVR sessions of two renditions
    each could hold 320 MiB at once without it; through such a stall those
    ten now get 25.6 MiB each, about 11 s of a 10 Mbit/s SDI feed, against
    the 3–4 s stalls voyager lost packets to. Eight outputs' full budgets;
    a node with more outputs stalled, or a longer stall, drops sooner. The
    charge is a bound, not what is resident: a flow's renditions queue clones
    of one payload, which is held once. Not shared with the recorders' node
    budget (see `docs/replay.md`): a disk and an origin fail independently.
  - **Except each intake's floor, which is its own** and charges the node
    nothing. The outputs on one node can push to different origins, and
    while every byte went through the node's budget, eight outputs stalled
    on one origin held all of it and a ninth, pushing to a healthy origin,
    dropped every packet it was handed until they recovered. Only what an
    intake holds past its floor competes for the 256 MiB. An output that
    keeps up still waits on its origin at every segment close — the
    segment's PUT, then the playlists' — and holds its feed's rate times
    that wait, so the floor is sized from the rate the intake measures: a
    segment and a second of it (`intake::Floor::for_segments`), between
    4 MiB (`INTAKE_FLOOR_MIN_BYTES`, an eighth of the budget, where it
    starts) and 16 MiB (`INTAKE_FLOOR_MAX_BYTES`, about 1.8 s of a
    60 Mbit/s feed). The rate is the whole flow's broadcast — the intake
    carries it ahead of any program filter or transcode — measured over every
    packet offered, kept or dropped; it rises to a faster second at once and
    falls a quarter of the way to a slower one each second. A fixed 4 MiB held
    about 30 Mbit of 1316-byte datagrams (17 Mbit of an SDI feed's one TS
    packet per message), which a 40 Mbit/s output outgrew at every close of a
    segment its uplink took 0.9 s to PUT. So the isolation holds while an
    output's segment-close wait times its flow's rate fits that floor; an
    output that waits longer than a segment and a second, or holds more than
    16 MiB through its wait, competes for the node budget like any other.
    Each packet carries the node share it was charged and gives back exactly
    that as it leaves, however the floor has moved meanwhile.
  - **Past either budget it drops**, and reports the loss in order as the
    broadcast would (`Lagged(n)`), so the `packets_dropped` stat and the
    `broadcast lag` warning cover all three. An output stopped with a
    backlog gives its charge back to the node as it goes.
  - **The real worst case**, for the queues that let a consumer fall behind:
    `min(32 MiB × CMAF outputs, 256 MiB + each intake's floor)` in intakes
    plus `min(32 MiB × recording flows, 256 MiB + 4 MiB × recording flows)`
    in recorder queues — at most 512 MiB plus 16 MiB per CMAF output and
    4 MiB per recording flow, beyond each flow's own broadcast ring, reached
    only when an origin stall and a disk stall each hold 256 MiB past their
    floors at once (about ten queues each at the 4 MiB floor, since each
    then holds 28 MiB on the node), and freed as the consumers catch up. A
    queued message still in its flow's ring is not held twice.
  - **A backlog never reaches the published dates.** The intake records when
    it took each packet off the broadcast, and a segment is dated as of the
    arrival of the packet that closed it — see [The close-time sample is
    taken before the upload](#the-close-time-sample-is-taken-before-the-upload).
  - It cannot help if the whole runtime stalls; it is a task like any other.
    It turns a slow origin into latency instead of loss.
- The output's loop receives `RtpPacket`s from the intake, demuxes
  MPEG-TS, accumulates samples per track, and cuts segments on random-access
  points. All of this is synchronous and in-memory.
- Video / audio re-encoding (Phase 3) runs inside
  `tokio::task::block_in_place` wrapped around `VideoDecoder` /
  `VideoEncoder` (`bilbycast-ffmpeg-video-rs`) and `AacDecoder` /
  `AudioEncoder` (`bilbycast-fdk-aac-rs`). The subscriber task retains
  ordering with the other outputs while the runtime pre-empts other
  tasks onto free workers.
- HTTP uploads use `reqwest` with a process-wide shared `Client` behind
  a `OnceLock` so TLS handshakes are amortised across segments. Its
  deadline, 30 s for the whole exchange, body included, is every upload's
  but a clip's ([replay.md](replay.md)), a low-latency segment's (see
  [LL-CMAF](#ll-cmaf)) and a finished segment's, which has as long as the
  segment ran and 30 s more (`upload::segment_put_deadline`; 32 s at a
  two-second segment). Under 30 s a minute the [open-segment
  cap](#a-segment-no-random-access-point-closes) closes needed an uplink of
  twice the source's bitrate to be published at all; it needs two thirds of
  it now, and a long GOP's segment likewise.
- LL-CMAF uses `reqwest::Body::wrap_stream` over a bounded
  `tokio::sync::mpsc` channel per segment, sized at two segments' worth of
  chunks and never fewer than eight (`ll_chunk_queue_depth`). Chunks are
  pushed with `try_send`; if the channel is full (ingest is too slow) the
  PUT is aborted, a Warning event is emitted (once per aborted segment — it
  is the origin-closed case, not this one, that is held to one Warning per
  failure episode), and the current segment is discarded — the output's loop
  is **never blocked** on it. It was a fixed eight, which live was room to
  spare, but an output catching up on a backlog cuts a whole segment's
  chunks in milliseconds — a hundred at 10 s segments of 100 ms chunks — so
  every caught-up segment past its eighth chunk was abandoned. Two segments'
  worth, because a segment runs to the IDR at or past its target.

Under 60 s of 15 Mbps 1080p30 H.264+AAC passthrough, peak edge CPU
measured 3 % with zero broadcast lag events
(`testbed/scripts/cmaf_load_test.sh`).

## Segment boundary model

CMAF segments must begin with a random-access point (RAP): on passthrough an
H.264 IDR, an H.264 intra picture carrying a recovery point with
`recovery_frame_cnt` 0, or an HEVC IRAP (see [Random-access
points](#random-access-points)); a re-encode's IDRs. The segmenter:

1. Tracks the media-timeline decode time of the first sample of the
   current segment (`segment_base_dts`): the source's unwrapped 90 kHz PTS
   less the picture's composition offset (see "Decode order"), and its
   presentation time beside it (`segment_base_pts`).
2. On each arriving RAP, checks whether the segment has reached
   the target — within a frame of it: `dts - base + frame >
   target_duration_90k`, `frame` the median step between the segment's
   samples. If yes, closes the current segment and opens a new one at this
   sample. The frame of tolerance is for a source whose timeline lost part
   of one (a `media_player` loop splice came 20 ms short of
   frame-contiguous): the re-encode's tiling IDR landed just under the
   target and the segment ran on to the next one — 3.98 s, two GOPs, at a
   29.97 fps loop. An IDR a whole frame or more short still does not cut.
3. Samples before the first RAP are dropped (can't start decoding
   mid-GoP).

The actual segment duration is therefore determined by **both** the
target and the source GoP cadence. For passthrough video, the source
must emit a RAP at least every `segment_duration_secs`; otherwise
segments run long — up to a GOP longer than the target — and each row's
`EXTINF` says so. `#EXT-X-TARGETDURATION` is derived from the longest row in
the window rather than from the config precisely so that stays legal; see
[Target duration](#target-duration-ext-x-targetduration) for what it costs
(a reload cadence and a low-latency hold-back sized for the longest segment
the flow has produced).

For re-encoded video (`video_encode` block set), the operator's `gop_size`
is honoured and segment boundaries land on that GOP's IDRs, so a set one
should divide `segment_duration_secs * fps`. Unset, the GOP **tiles the
segment** at the rate the encoder opens at (`cmaf_default_gop`): the fewest
GOPs of at most 2 s that cover `segment_duration_secs`, each rounded up to a
whole frame — 50 frames for 2 s segments at 25 fps, 60 at 29.97 and 30, three
2 s GOPs in a 6 s segment. The segmenter cuts on the first IDR at or after the
target, so the last GOP of a segment ending at or just past it closes the
segment on time (29.97 fps: 2.002 s). An IDR is forced on every GOP boundary
of the encoded-frame count (a set `gop_size` too), because x264 restarts its
GOP count at every scene-cut IDR: without it the next natural IDR, and the
segment boundary, landed a partial GOP late — 3.2 s segments among the 2 s
ones on Sky Sports. It used to force 60 frames whatever the
rate — 2.4 s at 25 fps, so every 2 s segment ran 2.4 s. The encoder opens at
the source's measured frame rate unless `fps_num` / `fps_den` pin one (it used
to open at 30/1 — see [`transcoding.md`](transcoding.md), *Frame rate*), and
every re-encoded sample carries **its own picture's** source PTS, as the
decoder propagated it: samples used to be stamped with the access unit being
fed when the encoder handed them back — a pipeline's depth late, and out of
order on a source with B-frames. A picture whose PES carried no PTS (a source
stamping only its I pictures) is stamped from the one before it plus a frame
— it used to carry 0 — the frame measured from the spans between the
pictures that carried one (the encoder's rate only until a span is known),
so the stamps never overrun the next real PTS. `video_encode.bframes` is pinned to 0 on this path
(warning `cmaf_bframes_unsupported`): the re-encoder hands back no decode
times, so its samples go in with no composition offset (passthrough keeps the
source's own — see [Decode order](#decode-order)). (`gop_size: 1` is how the
DVR proxy asks for all-intra; see [the proxy section](#why-the-proxy-rendition-is-x264-on-nvidia-hosts).)

### Random-access points

A passthrough segment starts on the source's own random-access points, and
what counts as one depends on the codec:

- **HEVC**: any IRAP picture — IDR, CRA or BLA — as the demuxer flags it.
- **H.264**: an IDR, as the demuxer flags it, and since edge#212 an intra
  picture carrying a recovery-point SEI whose `recovery_frame_cnt` is 0
  (`nalu::h264_recovery_frame_cnt`, on `nalu::h264_is_sei_recovery_point`'s
  rule: the message ahead of the access unit's first picture, every slice of
  that picture I or SI). An H.264 source need not send an IDR at all, and an
  IDR-less DVB feed does not: its random-access points are exactly these.
  Such a source used to publish `init.mp4` and no segment, ever, without a
  word — DVR main renditions included.

A recovery point of count 0 is an open-GOP I picture: it and every picture
presenting after it decode from it, and only its leading pictures — decoded
after it, presented before it — may reference the GOP before. That is stream
access point type 3 (ISO/IEC 14496-12 Annex I), an HEVC CRA's kind, and it
is taken exactly as a CRA is: the [parameter-set rule](#every-parameter-set-by-id)
(the first random-access point of a new coded sequence cuts the table down to
what that sequence sent), the check for a changed set that opens a
new [init generation](#init-generations), the segment it may start (at or
past the target, or at once on a rotation), and its sample's sync flag
(`first_sample_flags` 0x02000000 when it opens the fragment). A count above 0
is gradual decoding refresh: the pictures after it, in output order, are not
right until the count runs out, so no segment starts there — nor on a
recovery point on a P or B picture, an intra-refresh encoder's. The RTMP output
keys a recovery point of any count (edge#211), since there a keyframe flag
only re-sends the sequence header; CMAF does not, because a segment is where a
player starts.

What follows from starting on an open-GOP picture, as it always has for an
HEVC source with CRAs:

- **Leading pictures.** The two (typically) B pictures after the I picture in
  decode order go into its segment, presenting before it. A player that
  starts or seeks to that segment has no previous GOP for them and drops or
  conceals them; one playing on through the boundary decodes them — except
  at the new source's first random-access point after an input switch,
  whose leading pictures are dropped (see [After an input
  switch](#after-an-input-switch)): the GOP before them was never sent. Both
  playlists still describe every segment as independent
  (`#EXT-X-INDEPENDENT-SEGMENTS`, and `startWithSAP="1"` on DASH), which for
  such a segment is strictly SAP type 3 — see [Known
  limitations](#known-limitations).
- **Dates and renditions.** A segment's base is its first sample's decode and
  presentation times, here the I picture's, as for an IDR, so the flow clock
  dates and matches it across renditions on the same rule (`base_pts_90k`).
  The DVR proxy rendition re-encodes: its decoder opens on the SPS, not on an
  IDR, and its segments start on its own encoder's IDRs, so this change does
  not touch it.
- **Clip export.** The whole-segment path (init plus every segment the
  window overlaps) starts its clip on a recovery point, whose leading
  pictures a player of the clip cannot decode. The exact cut reads the replay
  recording, which indexes the transport stream's `random_access_indicator`
  — set on these pictures by a DVB multiplexer — not the NAL type, and is
  not changed.

A source that still gives the segmenter nowhere to start or close a
segment — gradual decoding refresh alone (an intra-refresh encoder, whether
joined after its one IDR or caught at it), intra pictures with no recovery
point, or no parameter sets at all — publishes no segment at all, or none
after the one its last random-access point opened, which the [open-segment
cap](#a-segment-no-random-access-point-closes) closes and publishes a
minute in. A source whose random-access points are
further apart than the wait below does publish segments: each random-access
point at or past the target closes the open one, so its segments are as long
as its GOP, longer than `segment_duration_secs`, up to the cap. What changed
is that both are reported.

Each passthrough output times a **wait**: the video that has arrived since
the last random-access point the segmenter took, or since the output
started. A random-access point that a [seam](#decode-order)'s wait drops,
only because it does not yet lie past the media the seam left, ends a wait
not yet reported as one taken does: the source sent it, and a seam on a
long-GOP source is not a source that has sent none. It does not end a wait
already reported, which runs on to a random-access point the segmenter
takes: it starts no segment, and the source may send no other. It counts
the time over which access units arrived, by the
intake's arrival clock (so a backlog in the intake, or an upload the output
is waiting on, does not count), each step between two access units counted
up to 1 s, so an input that stops sending for a while — a caller
reconnecting, a source stalling before a switch — is not taken for video
with no random-access point in it. A stream discontinuity (an input switch:
the new source must bring its own) starts the wait again when it began at a
random-access point of the old source; a wait that did not, or that has
been reported, carries on, so a flow switching between two such sources
faster than the threshold is still reported. Past **max(10 s, 3 ×
`segment_duration_secs`)** the wait raises a Warning
`cmaf_no_random_access`, once, whose `reason` says which case it is —
`no_parameter_sets` both where no track can be built and where, after a
stream discontinuity, the source's random-access points came without the
parameter sets a decoder starts from, which the wait drops (the message
counts them; it said the source had sent no IDR) — and
whose `segment_open` whether a segment is open that no random-access point
has closed (the source's own after its last random-access point, which the
cap below closes, or the old source's after an input switch, which waits
for the new source's, or for the cap) or none has started; the
random-access point that ends a reported wait raises Info
`cmaf_random_access_found`. Both are in
[`events-and-alarms.md`](events-and-alarms.md#cmaf). After a reported wait
has ended, no other is reported until a discontinuity, or until the source
has shown five minutes of video in waits that each ended within the
threshold (a wait past it meanwhile, reported or not, starts the five
minutes again). So a source whose random-access points are a little further
apart than the threshold raises the pair once, not at every one, while one
that recovers and later loses random access — an encoder switched to
periodic intra refresh under the same connection and PMT, which brings no
discontinuity — raises it again. An output with `video_encode` is not
watched: its segments start on its own encoder's IDRs.

### A segment no random-access point closes

A passthrough segment is closed at the next random-access point at or past
the target, however far that is. One that has run **60 s** of decode time,
or holds **48 MiB** (each sample charged its bytes and 64 more), with none
to close on is closed regardless, the **open-segment cap**
(`segmenter::OPEN_SEGMENT_CAP_90K` / `OPEN_SEGMENT_CAP_BYTES`, edge#212):

- It closes at the first picture presenting after every picture in it, so
  on a source with B-frames the segment presents frame after frame with no
  hole; finding none within 2 s or 8 MiB more, it closes at whatever picture
  is there. Its video is at most 56 MiB, which with its audio stays under
  the 64 MiB a bilbycast-relay origin takes in one object. It is published
  at the length it ran — `#EXTINF:60.000`, and a low-latency output closes
  its PUT and publishes its playlist then, the closed row with no open row
  after it.
- From that picture on, the source's video is dropped until a random-access
  point (one whose parameter sets are complete, as after a switch), and
  nothing is held meanwhile. That point opens the next segment, with its
  leading pictures dropped, as after a switch; the segment's row carries
  `#EXT-X-DISCONTINUITY` (open and closed, on a low-latency output, whose
  first part is still `INDEPENDENT=YES`), and a muxed output's audio from
  the dropped stretch is dropped with it — what was buffered when the point
  came, and what arrives after it stamped before it, as a multiplexer sends
  a picture ahead of the audio presenting with it — so the fragment's audio
  starts with its first picture. A parameter-set change waiting for that
  point is applied there, under the same tag. Every published segment still
  starts on a sync sample.
- The wait gives way to nothing else: not an H.264 gradual-refresh recovery
  point, nor a limit, as a [seam](#decode-order)'s does. So an intra-refresh
  encoder caught at its one IDR publishes that segment, a minute of it, and
  nothing after it until it sends a random-access point — and holds nothing
  meanwhile, where it used to hold its segment, unpublished, growing at its
  bitrate for as long as it ran (about 3.6 GB an hour at 8 Mb/s), and a
  low-latency output listed every part of it in a playlist growing without
  end, until the origin's object limit or the PUT's deadline cut it and
  nothing more was published. A source like that needs `video_encode`.
- A segment held open while the output drops what the source sends — the
  old source's after an [input switch](#after-an-input-switch), waiting for
  the new source's first random-access point, or one a
  [seam](#decode-order) holds, waiting for one past the old source's newest
  picture — is closed the same way once what is dropped has run 60 s past
  the segment's start, its last picture held to there (nothing is added to
  it meanwhile, so bytes do not count); the wait goes on as the cap's, and
  the segment its random-access point opens carries the tag. It stayed
  open, unpublished, for as long as the wait ran, and was published as long
  as that.
- A random-access point the next GOP would take past 48 MiB, if it is as big
  as the last, cuts the segment there, short of the target, so a source with
  random-access points reaches the byte cap only with a GOP bigger than
  that, and is cut at its random-access points rather than dropped.
- 60 s is six times x264's default GOP (250 frames, 10 s at 25 fps), so a
  250-frame GOP is cut only below about 4.2 fps, and past the 30 s `cmaf_no_random_access` waits at most, so that
  Warning comes first; 48 MiB is not always past it: a source above about
  13 Mbit/s (40 Mbit/s at the 10 s threshold) reaches it first, and the
  Warning that follows, the segment closed and published and its video
  dropped, says no segment can start, with `segment_open` false. The cap itself raises no event; a log line
  says each close, at most once a minute (see
  [`events-and-alarms.md`](events-and-alarms.md#cmaf--cmaf-ll-output-cmaf)).
- Passthrough only. A `video_encode` output's encoder sends a random-access
  point every `gop_size` frames, which the operator set, and is not capped.

Audio follows it. A muxed output buffers each segment's audio until its
video closes; it sheds that audio only past the longest a capped segment
runs and a segment more (64 s at a 2 s target), so a long GOP's segment
carries all of its audio, where until edge#212 the buffer was shed at four
segments (8 s at a 2 s target) and a 10 s GOP's segment lost most of its
audio. The output's first segment starts its audio with its first picture,
as the segment after a gap does (the cap's, or a
[restart](#decode-order)'s): the audio buffered before it, up to that bound
since the source's first audio, and the audio arriving after it stamped
before it are dropped, where the first fragment carried them ahead of its
video. A video-only output — low latency, encryption, or audio found
after the init — buffers none at all.

What it costs is under [Known limitations](#known-limitations).

### After an input switch

An input switch reaches the output as a stream discontinuity: the PMT
version bump `TsContinuityFixer` makes on every switch, which the TS demuxer
reports as `DemuxedFrame::Discontinuity` (a PMT version change the source
makes itself, or the program moving to another PMT PID, is taken the same
way). Since edge#212 it is a clean cut, and nothing of the new source is
published until a decoder could start on it:

- **The demuxer cuts at the PMT.** Every frame before the discontinuity is
  the old source's and every frame after it the new one's. An access unit
  the old source had in flight comes out before it when it is provably
  whole — its PES reached its `PES_packet_length`, or its last packet ended
  in adaptation-field stuffing, as a muxer pads a PES's last packet — and is
  dropped otherwise. The new source's packets continuing a PES it began
  before the switch are dropped until its first PES start. Before, the old
  source's last access unit came out after the discontinuity, completed by
  the new source's first PES: on a feed cut at a packet boundary rather than
  an access-unit one, one picture made of both sources.
- **One discontinuity per switch.** The fixer stamps the new input's own PAT
  and PMT with the version its switch injected, so a switch is one version
  change downstream, not two (see
  [architecture.md](architecture.md#input-switching--ts-continuity)).
- **Passthrough waits for the new source's first random-access point**
  (`VideoSegmenter::await_random_access`). Every access unit before it is
  dropped: it references the new source's own earlier pictures, which the
  output never had, and appended to the segment the old source opened it
  decoded against the old source's pictures — garbage until the next
  random-access point. A random-access point ends the wait only once the new
  source's parameter sets are complete in the table, which the discontinuity
  started again; sets sent ahead of it, in access units the wait drops,
  count. A random-access point with no PTS of its own does not end it.
- **The segment is cut there**, whatever its length and even when the new
  source's sets are the old one's (no new generation then); the segment it
  closes holds the old source's pictures alone, its last one running up to
  the cut. A change of sets opens a new [init
  generation](#init-generations) there, as anywhere.
- **Its leading pictures are dropped**: every picture after it presenting
  before it, until the next random-access point — HEVC RASL and RADL
  pictures, H.264 open-GOP B pictures ahead of a recovery-point I. The GOP
  they reference was never sent, or was the old source's. A picture
  presenting more than 2 s from the point either way (the furthest a
  picture presents after it decodes) ends the rule too: after it no
  leading picture can follow, and before it the source has jumped back. So
  a source that sends no other random-access point (an intra-refresh
  encoder after its one IDR) does not keep the rule for good, to lose every
  picture within 2 s before the point once a lap of the 33-bit clock
  (26.5 h) brings its timestamps round to it again. An H.264 leading
  picture that is a reference picture (the middle B of a B-pyramid) goes
  too, leaving a gap in `frame_num` that a decoder fills with "non-existing"
  frames, as it does at the recovery point itself, whose `frame_num`
  follows nothing the old source sent; nothing presenting at or after a
  recovery point of count 0 references a leading picture.
- **A random-access point that steps back is a seam, and the new source
  wins** (see [Decode order](#decode-order)). A switch to a feed whose video
  lead is shorter than the old one's — by under a second, which the
  [timeline](#one-media-timeline-whatever-the-source-does) keeps where it is
  — brings a first random-access point presenting behind the old source's
  newest picture. The old source's pictures from the first one decoding or
  presenting at or after it are dropped, the segment is cut at it, and the
  new source runs from it at its own times. Where that would reach the
  segment before (the point lies behind the open segment's first picture)
  or a part already published, the wait goes on instead, for a
  random-access point past the old source's newest picture, which the old
  source's last picture is held to. Those pictures used to be held a tick
  past the old source's last decode time: runs of 1-tick samples.
- **The wait is watched.** Every access unit dropped still counts towards
  the [wait for a random-access point](#random-access-points), which the
  discontinuity may start again, so a new source with none is reported as
  before, with `segment_open: true`: the old source's segment stays open,
  and nothing more is added to it, until the [open-segment
  cap](#a-segment-no-random-access-point-closes) closes it 60 s from its
  start. A random-access point that a seam's wait drops, only because it
  does not yet lie past the old source's newest picture, ends the watch's
  wait as one taken, when that wait has not been reported: the source sent
  it. A reported wait runs on to a random-access point taken.
- **`video_encode`** (the re-encode, the DVR proxy rendition included): the
  re-encoder decodes and encodes the old source's pictures its decoder still
  holds, closes the decoder, and drops access units until the new source's
  first random-access point whose parameter sets have all arrived (an MPEG-2
  I picture with a sequence header), where a decoder opens afresh — for
  another source codec too, which used to fail every access unit until the
  flow restarted. That point's leading pictures are dropped. An H.264
  gradual-refresh recovery point (on a P or B picture, or with a count above
  0) ends the wait too, since an intra-refresh encoder sends nothing else
  after its first IDR: the decoder starts there and its pictures come right
  as the refresh runs. A new source with neither — an HEVC intra-refresh
  encoder, one sending no recovery-point messages — has its decoder opened
  once the wait has run max(10 s, 3 × `segment_duration_secs`), as at the
  output's start, on the next access unit with its parameter sets complete,
  with a Warning log line; the decoder brings pictures out from wherever they
  decode. Waited on for a random-access point alone, such a source's video
  stopped for good. The parameter sets held from access units the wait
  dropped go in ahead of the opening one's slices, VPS, SPS then PPS, in
  place of its own copies. The encoder runs on, so its GOP and the segments
  it feeds are not cut. A decoded picture presenting at or behind the last
  one encoded — the new source's video lead shorter — is dropped before the
  encoder, so the rendition runs from the old source's newest picture to the
  new source's first past it.
- **The audio** is the new source's from where it lands: it replaces the
  old source's unpublished audio, and a segment cut at the new source's
  first random-access point before that audio comes leaves it room, for a
  second of the new source's video at most, and none where the segment ends
  an init generation — see [At an input switch the new source's audio
  wins](#at-an-input-switch-the-new-sources-audio-wins).

A log line, not an event, says how many access units each wait dropped. The
cost is the new source's pictures up to its first random-access point, as
long as its GOP: the player holds the old source's last picture meanwhile. On
the low-latency path no part is published during the wait.

**A PMT version change the source makes itself costs the same.** The
demuxer cannot tell it from a switch: an encoder that adds an audio track
or an SCTE-35 PID, or bumps its PMT for any reason, is cut there too. Every
output reading the flow through the TS demuxer — CMAF, RTMP, WebRTC, the
display and SDI outputs, the thumbnails — loses what each PID had in flight
at the PMT unless it was provably whole, usually one picture and one audio
frame. Passthrough video here then waits for the source's next
random-access point, up to a GOP of it frozen, as the display and SDI
outputs wait for its next keyframe and the thumbnails for its next anchor
(or, once that wait has run 10 s, an access unit carrying parameter sets):
the thumbnail ring is cleared and the warm decoder dropped, to open afresh
there (`takes_after_discontinuity`), and the last thumbnail stays up
meanwhile, flagged `frozen` once it has stayed up 30 s. A WebRTC
passthrough, which does not wait, decodes with artefacts until the next
random-access point, the lost picture having been a reference. A source
that changes its PMT more often than it sends random-access points
publishes no passthrough video at
all. Before edge#212 the demuxer carried on across such a change and lost
nothing, which is also how, at a switch, it completed the old source's last
picture with the new source's bytes. Such changes are rare on contribution
feeds; a flow that has switched passes them on, each under a fresh version
(see [architecture.md](architecture.md#input-switching--ts-continuity)). A
PMT announcing the table the source will apply next
(`current_next_indicator` 0), which a source may repeat beside the one in
force ahead of a change, is not a change: the demuxer ignores it, as
ffmpeg's does, and the change is the source applying it. Read as the
table's version, the two alternated at every repetition and every one was
cut, so such a source published next to no passthrough video, switch or
none. A PAT so announced is ignored alike: one naming another PMT PID for
the program moved the demuxer there and back at every repetition.

### One media timeline, whatever the source does

Every source timestamp goes through the output's timeline
(`cmaf::timeline::CmafTimeline`) before anything else sees it — the
re-encoders, the silence fill, the segmenters. It is the source's timestamp
plus an offset, 0 until the source first jumps, so a clean source is
published exactly as before. A timestamp is taken as it is when it is
continuous with its own track (within 1 s of the newest the track has had,
either way — a B-frame source's decode-order PTS included) or within 3 s of
the other track's newest where the offsets and the other track allow it (see
**The cross window is directed** below; a track that paused while the other
ran on and came back on the programme's clock is a gap, kept, in sync).
Otherwise the offsets
already in use are tried — the other track may have met the same jump first,
or the source may be coming back from a short excursion — and only when none
makes it continuous does a new offset place it one step (the track's
smallest recent step) after the track's newest timestamp. Audio arriving at
or before what is already buffered — a source coming back over audio sent
during an excursion — is dropped rather than given a zero duration, except
just after an input switch, where the new source's audio wins (see [At an
input switch the new source's audio
wins](#at-an-input-switch-the-new-sources-audio-wins)).

**A video track's newest is where its pictures went.** It counts the
pictures whose PES carried no timestamp, each a frame past the one before
it, as the segmenter places them — by the frame the span to the next stamp
shows over them where that is 5–200 ms a picture, else the one last shown
(see [Decode order](#decode-order)) — so the next stamp is judged against
the last of them. Spans and frames are of decode times, the PTS less the
composition offset the PES gave, as the segmenter learns them: in decode
order a B-frame source's presentation times step by two frames and more
(an IBP source's f, 3f, 2f, 5f, 4f), so two stamped pictures in a row,
taken by their PTS, taught two frames, and such a source that then stopped
stamping every picture as its clock jumped had its pictures placed two
frames apart and its audio and video 2–7 s apart for good. (An MPEG-2
source's PES give no decode time the demuxer surfaces, so its frame is
still learned from its PTS.) A span can hide a jump, though: three source
seconds over fifty pictures is a plausible 60 ms a picture. So a frame
that would move the pictures half a window (0.5 s) or more off the frame
already learned (from earlier spans, or from two stamped pictures in a
row) is taken only where the audio shows the source ran on — the stamp,
on the video's offset, keeps its relation to the audio's newest within the
timeline's own 1 s window — or there is no audio, or it has gone quiet, or
it has stopped: no audio timestamp since the last video one, and the
pictures handed out since the audio's last timestamp, stamped or not, at
the frame already learned, run past the own window. Otherwise the pictures
are placed by the frame already learned and the stamp is judged as a step
against them, so the video takes the jump the audio takes. Taking every
plausible span as frames, a source stamping only its random-access points
that jumped 1.2 s to several seconds mid-GOP had the jump stretched or
squashed into its GOP's pictures and kept on the video's offset, while the
audio, stamped every frame, took it as a jump: A/V apart by the jump for
good. Gone quiet is judged on the stamps, three seconds of them past the
audio's last, which a source stamping only its 2 s random-access points
reaches a GOP late: a switch to a video-only such feed at another frame
rate had its first GOP's frame refused by the old source's stopped audio,
that GOP published at half or double speed, and the video 2 s off its
clock for good. Left as it is: a fully stamped source that, at the moment
its clock jumps forward 1–2.5 s, also goes over to stamping only the
random-access points of GOPs of 2 s or more at a frame rate higher by
half or more (at less than twice its rate 3–4 s GOPs only; a B-frame
source's 1 s GOPs too at 2.4 times its rate and more), its video at or
ahead of its audio in the mux, keeps the frame it stamped at, and its
video stays apart from its audio. Judged against the last stamp
alone, a source stamping only its random-access points had every stamp a
step past its own window, closed a frame on a video-only output, and one
stepping back under a second behind that stamp — three seconds behind its
pictures — kept on its offset (edge#212).

**The audio is asked about the relation it still has.** A stamp's relation
to the audio's newest is kept for the next span only where the video stayed
on its offset or the audio is on it too, and not against audio gone quiet or
stopped; and the audio having left the video's offset since the video's last
stamp — it met a jump the span hides — refuses the span's frame by itself.
Kept across two offsets where the video had just moved off the audio's, it
put a failover's next span out of relation once the audio followed the
video, and the backup's frame was refused (A/V 2 s apart); kept against
audio that had stopped, a jump of 2–3 s hidden in a span during an audio
dropout was taken as frames (A/V 1.2–1.9 s apart).

**An input switch starts the video's frame afresh.** At the stream
discontinuity every input switch brings (the PMT version bump,
`DemuxedFrame::Discontinuity`) the video's frame, the decode time of its
last stamp and its relation to the audio are dropped
(`CmafTimeline::note_discontinuity`): they are the old source's, and the
span from its last stamp to the new source's first is no frame of either.
The pictures handed out since the old source's last stamp stay where the
segmenter put them, a frame apart past it. After the switch, a stamp after
pictures without one goes onto the audio's offset where the audio has had a
timestamp since and the stamp lands within 3 s of the audio's newest and no
more than 1 s behind the video's: the new source's own A/V relation. Judged
by the old source's frame, a switch to a feed at another frame rate stamping
one picture in 35 had its first stamp taken for a small step back and A/V
1.1 s apart for good; a switch between two feeds on one clock whose mux
carries the audio 1.1 s behind its pictures on the old and with them on the
new had the audio's step taken for a jump the span hid, and A/V 2 s apart.
The new source's pictures before its first stamp are not counted — on a
passthrough output they are the pictures dropped before its first
random-access point — so that stamp, forward of the old source's pictures
by more than 1 s on the video's offset, is where they ran to: a gap, not a
step, where the audio has had no timestamp since and the stamp is no more
than the pictures since at the old source's frame (3 003 ticks at least)
and 1 s, or, on an output that has had audio, no more than 3 s on; or where
the audio has had one since, on that offset, and the stamp lands within 3 s
of it. An output that never had audio has nothing to read a longer step
against, so its clock jumping up to 3 s ahead across a switch is closed a
frame on, as a lone track's is: read as the gap, a video-only feed stamping
one picture in three, switched to on a clock 2 s ahead, published its video
2 s ahead of the timeline it had been on. Judged otherwise, a switch
landing 1.9 s before the first random-access point of a video-only feed
stamping only those was put in doubt by the old source's stopped audio: the
stamp went a frame past the old pictures, the next back onto the clock, and
the first GOP was published at half speed from 1.9 s early — on a
low-latency output the next GOP's first part at that speed too, and every
segment after it 1.8 s ahead of its clock, a picture short, for over a
minute. A 4 s-GOP feed whose mux carries its audio 1.1 s behind its
pictures, on a clock 0.5 s ahead, had its first GOP run 1.8 times slow the
same way.

**A new offset after pictures without a timestamp continues their decode
times** — a frame apart past the last stamp's decode time, and the stamped
picture's own composition offset past that — not a frame past the newest
presentation time, which on a B-frame source is a mini-GOP ahead of them: a
video-only IBBP source stamping one picture in three left a hole of three
frames, and one stretched GOP, at every jump of its clock.

Left as they are, each on a source stamping one picture in a few, where the
timeline before edge#212's work kept A/V together:

- **A switch the output is not told of** — no stream discontinuity, the
  PMT version unchanged — onto a feed stamping one picture in a few: its
  first spans are judged by the old feed's frame and A/V relation, and a
  feed at another frame rate, on another clock, or whose mux carries its
  audio a second later or earlier than the old one's can end with A/V
  apart for good — 1–2 s (between two feeds stamping only their
  random-access points on one clock, the audio 1.1 s behind its pictures on
  the old and with them on the new, 2 s), and 4–6 s, with the GOP across
  the switch published at the old frame rate, where the frame rate changes
  too: 24 or 25 fps to 59.94 fps stamping only its 4 s random-access
  points, its mux moving the audio 1.1–1.4 s against its pictures either
  way (from 0.3 s ahead to 1.1 s behind, the audio cannot step back 1.4 s
  and opens an offset of its own, and the video's span across the switch is
  then taken at the old frame). Told of it, as every switch the continuity
  fixer makes is, those stay together.
- **A switch from such a feed** (audio 1.1 s behind) **to one stamping every
  0.7 s at another frame rate on a clock 2 s behind**: the new feed's first
  stamp lands more than a second behind the pictures placed since the old
  feed's last, too far to join the audio's offset, and A/V end 1.5 s apart.
- **A clock stepping back 1.2–3 s during an audio dropout of about as
  long** (and, more rarely, forward): the audio, continuous across its gap,
  shows no step, while the video's next stamp lands seconds behind its
  pictures and opens an offset of its own — A/V apart by the step.

**One timeline per flow, not per output.** The offsets are shared by every
CMAF output of the flow (`CmafTimeline::for_flow`), as the wall-clock epoch
is ([flow clock](#a-re-anchor-is-declared-not-absorbed)). A DVR session's
main and all-intra proxy, or any two CMAF outputs of one flow, must publish
one media timeline, and with an offset per output they did not once one was
restarted: a config edit to its bitrate restarts that output alone, and after
a source jump (an input switch to a backup on an unrelated clock) the
restarted output began again at offset 0 — the source's raw timestamps —
while its sibling kept the offset it had absorbed, hours apart. Both fed the
one flow clock, so each rendition's implied epoch re-anchored the other on
every segment: `#EXT-X-DISCONTINUITY` on every row, alternating dates and the
"re-anchoring repeatedly" warning, and main / proxy jog positions that no
longer lined up. A track's first timestamp now takes the offset the flow's
*programme* is on — the one the output furthest along the (common) output
timeline last moved **both** its tracks onto (its only track, on a
single-track output) — so a restarted output lands where its siblings are, a
sibling a few frames behind, still meeting an old excursion, does not steer
it, and neither does one track's excursion of its own: an output restarted
while a sibling's audio sat on a loop's 60 s-back excursion took that audio's
offset for its first picture and published its video 60 s off the sibling —
the same epoch fight as above. A track whose sibling has gone quiet — no
timestamp while this track came 3 s, the audio of a switch to a video-only
backup — moves the programme alone. The flow's offset used to stay where
both tracks were last together, so after that video met a jump on its own,
an output started then (a bitrate edit, a DVR proxy provisioned beside an
existing main) published the same video hours off its sibling. A move is
stamped with where the output is, the furthest of its tracks, and the flow
takes the furthest move: stamped with the sample that made it, the audio
bringing the programme back onto a main feed whose video leads by 1.1 s sat
1.1 s behind the picture that had moved it onto a video-only backup, was
taken for an older move, and the flow's offset stayed on the backup's clock
— every output started afterwards published the main feed 15 h off its
sibling (49 of 820 backup-and-back scenarios: leads −0.5 to 2 s, backups of
2 to 10 s, the backup between 3 s and 3 s plus the lead; none now). A second
track whose first timestamp the programme's offset does not put within 3 s
of its sibling (audio stamped 60 s back, met by an output started inside
that excursion) takes the offset that does, as its siblings did. A jump one
output meets first is taken up by the others as the same offset. A flow
whose CMAF outputs have all stopped starts over at 0.

**The cross window is directed.** Within its own 1 s window a track keeps
its offset stepping back: that is a B-frame source's presentation order (the
video is mapped by PTS in decode order), and on audio an overlap the output
drops, keeping the A/V relation. Past that window:

- **Onto the other track's offset**, from another — the other met this jump
  first, or this track is coming back from an excursion — a track may step
  forwards (a gap in it), and the audio backwards too: audio stamped 60 s
  back returns to the video's clock behind the audio just published, and a
  single picture (or half a second of audio) stamped 2 s back returns with
  the next sample on the source's clock. The other track's offset is tried
  before a step of the track's own: when both tracks jumped 2–4 s forward
  with the video ahead in the mux (the witness encoder's 1.1 s lead), the
  video's step past the cross window opened an offset, and the audio's own
  step, still within 3 s of the video, used to keep its gap — A/V 2–4 s
  apart for good. Which offset is "its own" is decided by offsets, not by
  which output opened one: of a DVR main and proxy meeting one audio
  excursion, the rendition that found the excursion's offset rather than
  opening it used to open a bogus offset of its own, its audio 1.03 s off
  its own video and off its sibling, for good.
- **The video never steps back past its own window.** Nothing drops a
  picture, and one behind a picture already published is a zero-length
  sample and an overlapping `tfdt`. An input switch the audio met first,
  from a feed whose video ran 1.1 s ahead of its audio to a level feed on an
  unrelated clock, stepped the video back 1.04 s onto the offset the audio
  had opened. The video now takes a new offset instead; with both tracks off
  the programme on different offsets, the track behind joins the other (a
  gap in the audio), so the new feed is published in its own A/V relation.
- **On the programme's offset**, a step forwards within 3 s of the other
  track is a gap when the other track ran through it (a pause of this
  track) or leapt too (a jump both meet). Both are looked for over the
  track's last *two* timestamps: the demuxer hands a picture over when the
  next picture's PES begins, so the audio that ran through a gap in the
  video — the looping VH1 clip's 1.2 s of audio before its first picture —
  is mapped before the picture ahead of the gap. Looked for since the last
  timestamp alone, the audio had not run through the video's 1.3 s step at
  each loop, and the loop's first picture was placed in doubt, one step on
  and 1.3 s early, before the next confirmed the step (measured on the rig,
  below). Anything else is *in doubt*: one
  picture or half a second of audio stamped 2 s ahead (a source glitch the
  ingress rewriter passes as it came) and a jump of the source's that the
  other track has yet to meet — an outage of both, a switch to a feed on
  the same clock with another video lead — look alike until the track's
  next timestamps. The video places such a picture one step on, and goes on
  with the gap only when its next picture lands on as that one did (with
  the audio still on that offset); the audio takes the gap, and steps back
  to where it was when the source does, in the relation to the video it
  had, with the video still on the offset (the overlap is dropped as above).
  A stray timestamp 2 s ahead used to be taken as a gap, and its track
  published 2 s off the other for good. The audio's doubt lasts while it
  stays on the offset, and a return the video cannot follow is undone: when
  the video then meets the same step back past its own window and opens an
  offset, the return was a switch both met, and the audio goes on on the
  video's offset, in the new feed's relation. A switch 1.25 s forward to a
  feed whose video trails its audio by 0.5 s (the video's own step inside
  its window) left the doubt armed for as long as that feed lasted — minutes,
  on a switcher flow — and a switch back found the old relation within
  reach: the audio stepped back 1.25 s alone, 1.25 s of it dropped as
  overlap, while the video opened an offset, the two 1.25 s apart for good.
  Ending the doubt instead — once the video leaps, or after 3 s of audio —
  or asking the return for the old relation within 0.25 s each cost more
  scenarios than it saved (2 256, 1 100 and 2 404 of the three-feed sweep
  below, against 144, 52 and 156): where the video's step back stays inside
  its window, the return is what keeps both tracks on one offset.
- **A step back on the other track's offset past the own window is a source
  jump**: both tracks of a switch to a feed 1.5 s behind, or a 2 s clip
  looping from its start, used to pass as "within 3 s of the other track"
  and publish 1.5–2 s backwards on both tracks — a zero-length sample, a
  segment 1.5 s long, a `tfdt` overlapping the segment before, 1.5 s of
  audio dropped as overlap. The first track to see such a step now opens an
  offset and the other track takes it: both run on, in their relation.

A track goes on from where a move lands it, so a return more than a frame
past its own window is measured from the return, not from the excursion's
newest (it used to open another offset one sample later). A synchronised
step back of *less* than 1 s still passes as before (the video cannot tell
it from reordering at that sample), and so does a video landing less than
1 s behind its newest on the offset the audio met a switch on. Such a step
reaches the segmenter as it is: at a random-access point it is a seam, where
the new source wins (see [Decode order](#decode-order)), and `video_encode`
drops the decoded pictures behind the last one it encoded. A video step back
of 1 s or more never reaches the segmenter, since the video takes an offset
that continues it one step on. That is why, before edge#212, a 25 fps source
spliced at its IDRs to step back 1 s — the IDR after the splice landing
0.96 s behind the newest picture — was published as runs of 1-tick samples
and one stepped back 2 s was not, although the segmenter held a step back of
up to 3 s: only a composition offset reaches past the timeline's second.

Measured against the rules before this change on 4 346 generated scenarios
(switches between feeds with different video leads, 0.5–4 s apart or on
unrelated clocks, the audio or the video first; outages; two switches in a
row; stray timestamps; pauses; B-frame sources; each through two outputs of
one flow, in lockstep and twelve timestamps behind), none comes out worse
and 690 come out right that did not — no picture now steps back past its
own window in any of them (it did in the switch the audio met first), and
two renditions no longer part (they did in 40 of the two-switch scenarios).
The same scenarios handed over in the demuxer's order (a picture when the
next picture's PES arrives): none worse, 512 right that were not. On the
edge, the looping VH1 clip through two CMAF outputs of one flow (140 s, two
loops) comes out identical to the timeline before this change in every
measure the rig takes: no offset opened at either loop; the passthrough's
video on the source's clock and its audio 0 ms off it wherever the capture
holds the frame; every re-encoded fragment's `tfdt` continuous, the same
segment and sample durations, no playlist discontinuity, no decode error.
What still goes wrong, as before: a switch on which the video lands more
than 1 s behind the picture before while the audio does not (a feed behind
the old one, or one whose video lead is over 1 s shorter) leaves the tracks
apart by the difference, because the video cannot step back to meet the
audio; the mirror of it — the audio stepping back past its window and the
video inside its own, 1.5 s and 0.96 s — leaves them apart by the audio's
continuation offset; and three or more pictures stamped 1–3 s ahead are
taken as the source's step, the video published that far off the audio.

That sweep switched once, and its "none worse" did not hold for two switches
in a row. Three feeds (480 000 scenarios: each feed's video lead −0.5, 0, 0.5
or 1.1 s; the second feed ±3 s from the first in 0.25 s steps and 0.4, 1.5
or 6 s long; the third ±3 s from the first; wire and demuxer order, either
track first) found 5 815 in sync at the end under the rules before those
above and apart under them, every one with the video lead changing between
feeds. 3 441 were the audio's doubt returning where the video could not
follow: with the return undone they come out right, and none of the
480 000 comes out worse. Of the 1 148 in sync at the end of every feed
before those rules, with a 6 s middle feed, and apart at the end under
them, none remains. The other 2 374 still end apart where the rules before
them ended together; in all but 3 those rules had the tracks apart at the
end of an earlier feed (in 642 stepping a picture back past its window as
well). The three (a 2.75 s step, a 0.4 s
middle feed, the video first) are the audio finding, through the list of
offsets, the one a picture sits on in doubt. The same sweep from B-frame
sources (129 792 scenarios): none worse, 1 337 right that were not. The
one-switch scenarios and the rig's captured VH1 flow, replayed in the
demuxer's order through two outputs of one flow, come out as before.

It used to take the source's timestamps as they came. At a `media_player`
loop of the 29.97 fps VH1 clip the flow carried a second of audio stamped
60 s back and the loop's first picture 16 543 s back; the output published a
video sample 16 543.6 s long, an IDR repeating the previous frame's PTS, an
audio sample 58.9 s long (v0.111.0 did the same at every loop) and a 3.98 s
segment with two IDRs, with no `#EXT-X-DISCONTINUITY` to excuse any of it — a
fragment carrying both sides of a jump cannot be described by a tag that
applies between segments. Measured on the same clip across two loops
(`runs/p4r-cmaf-vh1-r2`): every re-encoded segment 1.969–2.035 s, `tfdt`
continuous on both tracks, the longest video sample 33.4 ms and audio 61 ms,
ffmpeg decoding the whole window with no error — two warnings remain, one per
loop, where the splice put a picture 13 ms after the one before it (the
source's timeline across the loop is 20 ms short of frame-contiguous).

A new offset is a seam: the content on either side is joined end to end, so
a real gap in the source across a discontinuity is closed on the media
timeline. The published dates still carry it: the flow clock sees the wall
clock move on where the media timeline did not, re-anchors, and the row is
tagged `#EXT-X-DISCONTINUITY` (see [A re-anchor is declared, not
absorbed](#a-re-anchor-is-declared-not-absorbed)). A loop or a
wrong-clock excursion — the timeline jumping where the wall clock did not —
is absorbed, and no longer re-anchors the dates.

An MPEG-2 video source is decoded and re-encoded with `video_encode`
(`VideoReencoder::encode_mpeg2`; the decoder takes the ES as the PES carried
it). It used to be dropped whatever the config said, so an MPEG-2 source
published nothing at all — its audio shed for want of a video segment to carry
it. Without `video_encode` the output says so once (Warning
`codec_needs_encode`, output-scoped from edge 0.113.0). A non-AAC audio
source (MP2 / AC-3 / E-AC-3 / AAC-LATM) reaches CMAF only through
`audio_encode`; without it the audio is dropped, and — edge 0.113.0+ — the
same Warning says so once, naming `audio_encode`.

### At an input switch the new source's audio wins

The new source's timestamps are mapped in their own relation, audio to
picture. Two sources whose audio leads its picture by different amounts — an
ffmpeg-muxed file's ~0.5 s against a broadcast mux's ~0.1 s — put the new
source's first audio behind what the output has buffered of the old one, by
up to the second the timeline keeps on one offset. That audio used to be
dropped as a step back (passthrough), or held back by the encoder's input
clock (`audio_encode`, a frame more than the 22 ms slack behind the
encoder's input): the new source's first 0.1–0.9 s went missing while the
old source's last went out in its place, and a re-encode then submitted the
rest at the encoder's input position, up to 22 ms off its own time and its
picture.

Now the stream discontinuity that comes with every input switch (the PMT
version bump `TsContinuityFixer` makes, `DemuxedFrame::Discontinuity`) arms
the rule, and the new source's audio wins over the old one's tail:

- **Passthrough.** The first new frame to land behind what is buffered trims
  the old source's audio from its time on (`AudioSegmenter::trim_from`) and
  goes in at its own time; the old frame before it is stated short to it, an
  overlap of up to a frame, never a gap. The new frames after it follow as
  usual, so the new source plays from its first frame, in its own relation to
  its picture.
- **Audio already published is not withdrawn.** The trim reaches back only
  as far as the end of the audio already handed out for a fragment. A new
  frame behind that is dropped, and the first that can follow joins: the
  first at or past the end where old audio is still pending, a step forward
  of less than a frame; where none is, the first past the last frame
  published, which can start up to a frame before that frame's stated end —
  an overlap of under a frame, as any frame after a fragment can make. No
  player reads either as a discontinuity. So a switch just after a segment
  closed loses the part of the new source's head that overlaps the
  published audio, no more — where the two sources' audio leads differ by
  most of a second, most of a second of it (619 ms at one switch of
  edge#212's H.264 soak, 285 ms and 93 ms at two of its HEVC one). Audio is
  not held back from every fragment to leave room for it: every segment of
  every flow with a second input would carry its audio short of its video.
- **A segment closing before the new audio comes leaves it room.** The new
  source's first random-access point can be demuxed ahead of its first
  audio frame — and passthrough cuts the segment there (see [After an input
  switch](#after-an-input-switch)) — and its picture can lead its audio by
  more than the old source's did, so a segment closed there has a boundary
  past the old audio's whole tail. Until the new source's audio has gone
  into the track — trimmed in, joined past the published end, or buffered
  ahead of the old; a frame dropped behind what is published has not — a
  fragment stops short of the second behind where the audio was at the
  switch — the frame that second begins in — which is as far back as the
  new audio can land; the next fragment carries the rest. Taken whole, the
  fragment published the tail and the new audio was dropped up to its end.
  The new source's frames dropped behind audio already published (a switch
  soon after a segment closed) do not end the wait, so a cut before its
  first frame that can follow leaves the old audio from there unpublished
  and the new source joins where it would have before the switch, not past
  an old tail that cut published.
- **That wait is bounded on the new source's video**: once its video has
  run a second of its own decode time from its first access unit after the
  switch (`SWITCH_AUDIO_WAIT_90K`, every access unit counted, published or
  dropped awaiting the random-access point) without its audio, the source
  is taken to have none, and the next fragment publishes the tail; audio
  that comes later joins at the published end, as above. Media time, not
  arrival: fragments are taken only at video's segment closes, so the same
  stream ends the wait at the same picture however the host keeps up or
  the input bursts; and the new source's own video, not the old's, whose
  times it can lie a second either side of. Silence `silent_fallback` lays
  meanwhile is not the new source's audio and keeps the fragment short; the
  trim takes it with the old tail. Such a fragment's audio can end a second
  or more before its video, or be absent where the audio published already
  reached into that second (a fragment with no audio run, as at an output's
  start); the next fragment's audio carries on from where it ended, so over
  the two the audio is whole. The wait ends for good once the new audio has
  gone in or that second has run, and only a switch starts one, so a segment
  in steady state carries all the audio buffered for it as before. Only the muxed segments
  of a standard output carry audio — the low-latency and encrypted paths
  publish video alone (see [Known limitations](#known-limitations)) — so
  nothing else waits.
- **Not where the segment ends an init generation.** When the new source's
  random-access point brings other parameter sets, the segment it closes is
  the old generation's last, and the next goes out under a new init behind
  an `#EXT-X-DISCONTINUITY` (see [Init generations](#init-generations)),
  where a player starts its timeline again. That segment takes its audio to
  its end, whatever the wait — the old source's tail, and under
  `audio_encode` the run-out past where the partner would land — and the
  new source's audio behind what it published is dropped, joining past it,
  as before the rule. Held short of the second behind the switch, the old
  tail went out in the new generation's first segment, ahead of its first
  picture by that second and more, and the old generation's last segment's
  audio ended that much before its video: a hole either side of the
  discontinuity.
- **`audio_encode`.** The re-encoder is told of the switch
  (`AudioReencoder::note_switch`) and re-anchors on new audio behind its
  input instead of holding it back
  (`audio_encode::EncoderInputClock::place_after_switch`; the RTMP and
  WebRTC outputs and the TS replacer place as before). The encoder runs out
  what it holds of the old timeline first — stamped past the old tail —
  then emits the new audio's overlap partner, the frame before it, and the
  new audio at its own stamps; the trim above then removes the run-out from the
  partner on, so the new source's first frame decodes whole at its own time.
  A source within the 22 ms slack is still placed at the input, contiguous.
  It re-anchors only as far back as that trim reaches — the partner no more
  than a second behind where the audio was at the switch, and not before the
  end of what has been published, as the arm and each fragment since tell
  it. The partner is taken where the encoder stamps it
  (`AudioEncoder::anchor_lead_90k`): one frame, the codec delay's remainder
  past whole frames and the resampler's delay before the new audio — for
  AAC-LC one frame, for HE-AAC 2048 + 962 samples, which a fixed frame and
  slack would not cover at 32 kHz, or at 44.1 kHz from a 48 kHz source. New
  audio further back is held back as it always was, and the first frame
  within reach re-anchors: a partner landing outside the trim would be
  dropped and the new source's first frame would decode garbled, where held
  back it decodes whole. The re-encoder is told of the switch only when the
  rule arms (with audio buffered) and settles with it. Between the re-anchor
  and the partner — which comes a source frame or more later, the encoder's
  delay (two to five for HE-AAC) — a fragment closing stops short of the
  frame the partner lands in, which the next fragment carries, so the trim
  can still cut there. A second switch before that partner is out waits for its own:
  the first partner, run out of the encoder by the second re-anchor, trims
  in, but neither ends that wait nor settles the switch — also where the
  second partner comes out of the encoder with it, in one batch, as it does
  for a source whose PES carries several frames (MP2, AC-3, E-AC-3): the
  switch settles once the batch is in, so the second partner, later in it,
  still trims.
  A switch that also changes the source rate rebuilds the encoder (`encode::Splice`),
  and that junction gives way the same way: the retired encoder's run-out
  goes out whole and the new encoder's partner at its own stamp, where the
  rebuild's own rule dropped every new frame at or before the run-out's end,
  the partner among them.
- **Only a switch arms it.** Audio behind what is buffered with no
  discontinuity before it — a stray stamp, a loop's overlap — is dropped as
  before. The rule settles once the new audio has landed (trimmed in, or
  joined past the published end), or after a second of audio forward of
  where the audio was at the switch — judged as each batch of audio is
  buffered, and not while a re-anchor's partner is still to come, since the
  run-out ahead of it can be what crosses the second; a second switch before
  then arms afresh.

What a switch did is logged once, at Info, as it settles — how far behind
what was buffered the new source's first audio frame came, how much of the
old source's unpublished audio it replaced and how much of its own was lost
behind the published end, dropped there or, under `audio_encode`, held back
by the re-encoder — at most once every 10 s, with the count of switches
whose new audio landed behind or was held back. Counted on what reached the
segmenter alone, it said a re-encoded switch that lost 619 ms had landed
139 ms behind — the first frame let through — and dropped nothing, and a
switch that only held audio back said nothing at all. Under `audio_encode`
the step is measured from the end of the audio fed to the re-encoder, not
from the frames it has handed back, which trail that by what its codec still
holds (about 43 ms for AAC-LC at 48 kHz); and only what the re-encoder held
back while the switch was open, for lying behind what the segmenter can trim,
counts as lost — a stray frame held back once the new audio has been
re-anchored on is no loss of the switch's. There is no event, statistic or
setting for it.

A fragment's last frame with nothing after it to say runs the middle
spacing of the frames in it (`AudioSegmenter::frame_stride`), no longer the
smallest: a junction — the trimmed frame above, or a rate rebuild's — states
its frame short, and copied onto the last frame that left a hole as long
before the next fragment, which Chrome's MSE reads as a discontinuity once it
is more than the frame's stated duration.

## Playlist window (`dvr_window_secs`)

By default the playlist lists the last `max_segments` segments — a live
window, a handful of segments deep. `dvr_window_secs` replaces that
with a **duration**, and the playlist is trimmed to
`ceil(dvr_window_secs / segment_duration_secs)` segments instead
(capped at 21 600, which is 12 hours of 2 s segments).

That is what makes a browser able to seek backwards: `video.seekable`
is derived from what the playlist lists, so a 5-segment live window
gives a viewer 10 seconds of history no matter how much the origin
still holds.

Two things have to agree, and neither is derived from the other:

- **The edge's playlist** must not list segments the origin has already
  evicted, or a seek into them 404s mid-playback.
- **The origin's retention** must not be shorter than the window the
  playlist advertises. On bilbycast-relay this is
  `origin_retention_secs`, or a per-stream override pushed by the
  manager.

Size the origin's retention to the advertised window **plus headroom** —
a viewer parked mid-window must not have the segment under them deleted
while they are watching it.

The playlist also stops declaring `#EXT-X-PLAYLIST-TYPE:EVENT`, which it
previously did unconditionally. `EVENT` promises a playlist that only
ever grows (RFC 8216 §4.3.3.5); a trimmed playlist is not one, and
hls.js computed a seekable range that included segments already dropped.

## A restart keeps the published window

A CMAF output starts with an empty playlist. Left there, a restart republishes
a manifest covering only what it has produced *since* — while the origin still
holds the previous hour. Every viewer's DVR history disappears, and in the
browser player marks grey out, because reachability is read from the playlist.
The window then refills only in real time.

So on start the output reads back the manifest the origin is already serving
and seeds its window from those rows, each keeping its own
`EXT-X-PROGRAM-DATE-TIME`. Three things fall out of that:

* **Segment numbering continues** past the highest sequence in the restored
  playlist. Restarting at zero would overwrite the very segments just restored
  — which is what a restart used to do, leaving orphaned high-numbered segments
  on the origin until retention swept them.
* **The join is a discontinuity.** `base_dts` restarts with the process and the
  flow clock is process-global, so it cannot know the timeline broke. The first
  row published after a restore carries `EXT-X-DISCONTINUITY` regardless.
* **Never more than the configured window.** Restoring more rows than the
  output advertises would claim a window the retention policy does not keep.
* **Discontinuities inside the window come back with it.** Both the per-row
  `EXT-X-DISCONTINUITY` tags and the `EXT-X-DISCONTINUITY-SEQUENCE` count of the
  ones that have already aged out. Dropping the tags asserted one continuous
  timeline across a real re-anchor whose post-jump dates *were* restored;
  resetting the count to zero made the discontinuity sequence go backwards on a
  playlist whose media sequence carried on normally, which RFC 8216 makes
  an incompatible playlist change.
* **The init has to still describe the restored rows.** The restored rows
  were published under the previous run's track list, sample entries and
  parameter sets, and nothing used to compare them with this run's. Any track
  or parameter change across a restart — toggling `low_latency`, adding or
  removing `audio_encode`, an `h264`→`h265` edit, a resolution change,
  enabling encryption, or the audio-detection race latching differently on
  two runs of the same config — therefore left the whole restored history
  described by an init that cannot decode it. MSE answers that by
  initialising the declared track and then waiting for ever: nothing wrong
  on the wire, nothing wrong in the manifest, no error anywhere (#130).

  So each manifest carries a private `#EXT-X-BILBYCAST-INIT:<hash>` naming the
  init it was published under — a tag players must ignore (RFC 8216 requires a
  client to skip any tag it does not recognise), and one the relay origin
  copies through untouched. On a mismatch this run's init is published as a
  **new generation** (`init-{n}.mp4`, see [Init generations](#init-generations))
  and the restored rows are **kept**, still naming the init they decode
  against; a Warning event says the tracks changed and the join is a
  discontinuity. The first version dropped the restored rows instead, because
  `init.mp4` was one fixed object about to be overwritten. The sequence number
  is kept either way, because renumbering would overwrite segments the origin
  still holds, and so is the generation: a run that finds rows naming
  `init-3.mp4` continues at 3. A manifest written before the tag existed says
  nothing, but the init object its rows name does: every init the restored
  rows name is read back at restore anyway (the republish needs the bytes),
  so with no tag the served object is fingerprinted and compared in the tag's
  place, and the comparison covers that window too. Only when that read-back
  also failed — the GET erred, or the two-second budget ran out — is there
  nothing to compare, and the restore proceeds as a match: the rows are kept
  either way, and refusing it would cost the window on no evidence.

Best-effort throughout: a fresh stream 404s, and an origin that cannot be
reached is not a reason to refuse to start. The cost of failing here is no
output at all; the cost of the restore not happening is a shorter window.

**It has a three-second budget and is raced against the cancel token.** The
read-back sits between subscribing and entering the packet loop, so every
second it spends is a second the output falls behind its feed. The intake keeps
the broadcast drained meanwhile, but its budget is finite — about fifteen
seconds of a 10 Mbit/s SDI feed — and past it the output opens on a `Lagged`
and the window gains a hole at exactly the join the restore exists to make
seamless; well before that, the backlog is latency on every viewer's live
edge. A connect that never completes was already
bounded at five seconds, but an origin that accepts the connection and then
stalls held the clip client's whole 60 s request timeout, which is sized for
pulling segments rather than for a startup preflight.

**Only a failure that is not a 404 is reported.** A fresh stream answering 404
is the ordinary case and says nothing; anything else means the window this
output was publishing is about to be replaced by an empty one, and the run will
renumber from `seg-00000` over segments the origin still holds and still serves.
That used to be silent — the only log line was on the success path.

**It assumes an origin that prunes its served manifest to what it still
holds.** The restored rows are re-advertised without probing that their `.m4s`
objects still exist. The shipped relay origin satisfies this at PUT time —
`trim_unbacked_head` head-trims every `.m3u8` against the segments the store
currently holds — so the first manifest published after a restore drops any row
the relay has since evicted, and a viewer never receives one it cannot fetch.
An origin whose object retention is scoped to `seg-*` while keeping manifests
indefinitely would not, and would already have been advertising unfetchable
rows before any restart.

**HLS only.** The read-back is of `manifest.m3u8`, which is published only when
`manifests` includes `"hls"`. A `manifests: ["dash"]` output — the documented
shape for HEVC — 404s on every restart and starts from an empty window,
renumbering from zero. DVR sessions are unaffected: the manager hard-codes
`"manifests": ["hls"]` for both renditions it provisions.

Measured on the rig: 1800 segments and sequence `seg-04097` before a restart,
1800 segments and `seg-04115` after, with one discontinuity at the join.

This is the mirror of the relay-side failure where the origin holds *less* than
the edge advertises — see `bilbycast-relay/docs/distribution.md`.

## Init generations

The video track is built as soon as the source has sent a complete set of
parameter sets — every one it has sent by then, by id (see [Every parameter
set, by id](#every-parameter-set-by-id) below); the samples before its first
random-access point are dropped — and it used to stay that way for life — which is true right up until the encoder upstream changes
underneath: an operator pinning a codec, `h264_auto` falling between NVENC
and x264, a contribution encoder rebooting into a different profile. Every
sample after that decodes against different parameter sets from the ones in
`init.mp4`, and browsers reject it outright — `bufferAppendError`, five
frames decoded, then nothing, with `buffered` filling normally the whole time
and zero errors reported by the pipeline (edge #150).

So the parameter sets are re-checked **on every IDR** — on every
[random-access point](#random-access-points), an HEVC IRAP or an H.264
recovery point of count 0 included (only there: that is where new sets take
effect, and a source that re-sends a differing PPS between them must not
rotate on every frame). When the source has sent, by that random-access
point, a set the track does not hold — a new id, or an id whose bytes differ
(an id first sent between random-access points counts at the next one, since
the table keeps it; see [Every parameter set, by id](#every-parameter-set-by-id)):

- The segment open at that IDR is **cut first**, whatever the elapsed time
  says, so no segment ever carries samples from both sides of the change. A
  short segment is legal; one whose second half needs a different SPS is not
  decodable. Its audio runs to its end, input switch or not (see [At an
  input switch the new source's audio wins](#at-an-input-switch-the-new-sources-audio-wins)):
  the next segment starts the player's timeline again.
- A change found at a random-access point the segmenter then drops — a
  [seam](#decode-order)'s gate, or a wait for a random-access point that
  one does not end (a point carrying no timestamp of its own) — waits for
  the next, and is **judged again there**: the new generation takes the
  sets of the point it opens at, and a point bringing the init's own sets
  withdraws the change. Applied at the next whatever that brought, the
  dropped point's sets would put a new source's first GOP after an input
  switch under another source's SPS and PPS, undecodable until its next
  random-access point opened yet another generation.
- The IDR opens a new **generation**. Generation 0 is `init.mp4`; each change
  past that publishes `init-{n}.mp4` — a *new* object, never an overwrite,
  because the rows already in the window decode against the old one and a
  viewer seeking back into them needs it. Rows written from here name the
  new init with their own `#EXT-X-MAP` (RFC 8216 §4.4.4.5 allows the tag more
  than once; each applies to the rows that follow), and the playlist's head
  map is whatever its *first* row needs, since the window slides.
- The first row of a new generation carries `#EXT-X-DISCONTINUITY` whatever
  the clock says: different parameter sets are a break in the decode chain,
  and a player that carries its decoder across one gets garbage.
- Nothing is advertised under the new init until it is on the origin — the
  manifest publish waits for the PUT, and on the low-latency path so does
  chunk emission: the samples queue in the segmenter meanwhile, and a
  segment that closes before its init landed is written whole at the
  close, as one chunk. A segment the origin did not take is not advertised,
  as on the plain path.
- The 30 s republish covers **every generation the window still names**,
  not just the current one, and forgets a generation only when the last
  row naming it leaves the window — never at the rotation itself, where
  the retired generation's last segment is the one still being written.
- Across a restart the generation is continued from the restored playlist
  — the highest of what the rows name and what the stamp says (`#EXT-X-BILBYCAST-INIT:<hash>,gen=<n>`),
  because the manifest published in the segment after a rotation names the
  old generation on every row while its stamp already describes the new
  init — and a mismatching init opens a new one; see the restore section
  above. The older inits the restored rows name are read back from the
  origin at restore (a few kilobytes each, two-second budget) so the
  republish covers them too.

### Every parameter set, by id

A decoder keeps parameter sets by id, and each slice names the PPS it decodes
against (which names its SPS, which in HEVC names its VPS). An `avc1` / `hvc1`
sample entry carries them out of band only — the samples are stripped of
theirs — so the init's `avcC` / `hvcC` holds **every** SPS and PPS (and HEVC
VPS) the source has sent, one entry per id, in id order. ISO/IEC 14496-15
allows up to 31 SPS and 255 PPS in an `avcC`, and an `hvcC` array counts in
sixteen bits. A source past either `avcC` limit never gets a count that
wraps: a new id in a full list takes the place of the one sent longest ago,
so the newest set always goes in, and one access unit carrying more than fit
keeps the first that fit — the lowest, sent in id order.

It used to carry one of each kind, the last one the demuxer had seen. A source
whose random-access points carry more than one PPS — the 770_H capture sends
VPS0, SPS0, PPS0, PPS1, PPS2 at every IRAP, and its slices name PPS0 and PPS1,
never PPS2 — got an init holding PPS2 alone, and every frame failed to decode
with "PPS id out of range" (bilbycast-edge#204). That cache was also read after
the whole datagram had been demuxed, so the sets it held could belong to a
picture later in the batch than the one being handled; the table is now fed
one access unit at a time, before that access unit is checked or segmented.

The table (`engine/cmaf/param_sets.rs`) follows one rule, the **sequence
epoch**: an id leaves only where the source starts a new coded sequence, or
where the table starts again (or, in a full `avcC` list, to make room for a
new id, as above).

- **Every access unit merges its sets in by id**, a random-access point or
  not, the last of an id winning. A set replaced under its id with new bytes
  always wins, and a random-access point's own sets — the latest in decode
  order — win over what was sent before it.
- **An access unit bringing an SPS or VPS the table does not hold byte for
  byte** — a new id, or other bytes under a held one — starts a new coded
  sequence where it is a random-access point, or where it replaces, with
  other bytes, a set the table holds under that id (the SPS or VPS itself,
  or a PPS beside it), and from there the table records which ids of each
  kind arrive. One bringing only new ids between random-access points,
  replacing nothing, starts nothing: its sets are merged in like a PPS sent
  there, so a source that adds an SPS id mid-stream, or sends two each
  riding pictures in turn, keeps every one. While a sequence waits for its
  random-access point, another access unit that would start one starts it
  again only if it replaces, with other bytes, a set of any kind that the
  sequence sent; otherwise it joins it. So a random-access point bringing a
  new SPS or VPS with no sequence open leaves each kind it carries at
  exactly its own sets, as every random-access point carrying a kind did
  before edge#212, and a source whose changed sets come ahead of its IDR,
  set by set, is one sequence, the IDR adding its own.
- **At the first random-access point** (one a segment can start on, as
  [Random-access points](#random-access-points) says) at or after that start,
  each kind the new sequence has sent is cut down to exactly the ids it sent,
  and the recording ends. Kinds it sent nothing of are left as they were.
  When the new SPS rides the random-access point itself — the normal case —
  each kind the point carries holds exactly what it carried. The cut comes
  before the point's own sets go in, so the room it frees in a full `avcC`
  list is theirs.
- **A stream discontinuity** the demuxer reports — the PMT version bump each
  operator switch makes — starts the table again (as does a change of codec).

A decoder keeps every set it was sent until it is replaced, so a set's
absence from a random-access point, or a stretch in which no slice names it,
is no evidence that it is dead. A new SPS or VPS is where an encoder
changed, and the old PPSs may no longer parse against it, so that is where
its predecessor's extra ids go. So:

- The table always holds the last set seen of every kind, with its bytes —
  never less than the single-slot cache the track used to be built from
  (unless one access unit carries more of a kind than an `avcC` can hold).
- A source that sends the same sets at every random-access point holds one
  stable table and never rotates.
- A random-access point that **leaves out** an id the track carries is not a
  change: the track keeps it. Rotation is on a set the track does not hold,
  so an encoder that re-sends a varying subset does not churn generations.
- **An id first sent between random-access points reaches the init at the
  next one**, as a new [generation](#init-generations), and stays in it — and
  in every later generation, whatever else rotates — until the source starts
  a new sequence or the table starts again. The lab's `BTS204.ts` (PID 0x111)
  sends PPS1 only so, its IDRs carrying SPS0 and PPS0. Until edge#212 the
  table dropped such an id at the next random-access point, before the
  rotation check saw it, so the init kept SPS0 + PPS0 for the life of the
  output and every picture naming PPS1 failed to decode. The pictures naming
  it before that point still decode against an init without it: see
  [Known limitations](#known-limitations).
- A source that changes underneath drops its predecessor's extra ids at its
  first random-access point, whether its new sets ride that point or come in
  an access unit ahead of it replacing a set the table holds — as they do
  from an encoder that numbers its sets from 0 like its predecessor. A new
  source whose SPS (and VPS) is byte for byte the old one's is the same
  sequence: the old extra ids stay, and parse against that same SPS. New
  sets sent ahead of the random-access point under ids none of the old sets
  have, replacing nothing, are merged in beside them, since nothing tells
  them from one source adding an SPS id: the old extra ids stay, as they did
  before edge#212, when a random-access point carrying no sets cut nothing.
- Every stream discontinuity the demuxer reports — the PMT version bump each
  operator switch makes — starts the table again, dropping what the old
  source sent before the switch. Until the next sets arrive the table is
  incomplete and the track stays as it is, and nothing of the new source is
  published (see [After an input switch](#after-an-input-switch)). It is a
  clean cut: the old source's last picture comes out before the
  discontinuity or not at all, so none of its sets reach the new table,
  which holds the new source's alone, whether they ride its first
  random-access point or come ahead of it. Before edge#212 it came out after
  the reset, and its sets went into the new table: a new source sending its
  sets only outside a random-access point merged them in beside the old
  picture's, so an extra PPS of the old source's could reach the next init.

A parameter set is stored under the id it names. One that names none — cut
short (a PES truncated by loss can end on a one-byte NAL), an id out of the
codec's range, or an HEVC set for a layer other than the base layer — is
ignored, never stored: it could not be matched to a slice, and in an init it
is a record a strict decoder may refuse whole. So is one over 65 535 bytes,
which a configuration record's 16-bit length cannot describe (a real one is a
few hundred bytes at most).

The `avcC` profile / compatibility / level bytes, the track's dimensions and
the DASH `@codecs` string are read from the **lowest-id SPS**. That is the
only SPS on almost every source; see [Known limitations](#known-limitations)
for a source with several.

The **`hvcC` header** describes every set the record carries, as ISO/IEC
14496-15 asks and FFmpeg's `hvcc_parse_vps` does: the highest tier and the
highest level within it, the highest profile, the AND of the compatibility
and constraint flags, the largest chroma format, bit depths and temporal
sub-layer count, nested only if every SPS is — each read from the SPS's (and
VPS's) RBSP, emulation-prevention bytes removed. For one SPS the header is
FFmpeg's. Until edge#211 it was read off the raw SPS at fixed offsets, one
byte early and ahead of the emulation-prevention bytes, with 4:2:0 at 8 bits
written whatever the source: 770_H's Main 10, level 4.1 went out as profile
byte 0x01, compatibility 0x02200000, level 0. FFmpeg skips those bytes; a
player that reads them was told wrong. The same record builder writes the
RTMP output's `SequenceStart` (with no array marked complete, since RTMP
keeps the sets in-band) and the replay MP4 export's `hvcC`.

A single-set H.264 source writes the init it always wrote, byte for byte (a
test pins the SHA-256 of each init against the builder before this change),
so an upgrade opens no new generation on a running stream. A multi-set
source's init differs, so its first run on the new edge opens one, with
`#EXT-X-DISCONTINUITY` at the join; the rows restored from before it keep
the init they name, which never decoded.

Every **HEVC** output — passthrough or `video_encode` — writes a different
init at its first start after the edge#211 upgrade: the 22 bytes of the
`hvcC` header and nothing else (the same test puts the old bytes back and
gets the old hash). So it opens one new init generation there: a running
DVR stream sees one `#EXT-X-DISCONTINUITY`, rows on each side naming their
own init with a per-row `#EXT-X-MAP`, and a DVR clip whose window straddles
it is cut exactly from the recording, or refused on the whole-segment
fallback, which cannot span two inits.

What it does not cover:

- **The audio track.** An AAC configuration change under a running
  passthrough output (sample rate, channels, object type, layout) is still
  described by the original init: the track list is committed at the first
  init and never widened, and a generation opens only at a video IDR, so
  audio of the new configuration buffered ahead of it would still go out
  under the old init. The output says so, once per change: Warning
  `aac_config_changed`, naming both configurations; a restart builds the
  track from the new one. A re-encode (`audio_encode`) follows the change:
  its decoder is rebuilt and its track, the encoder's, stays valid.
- **A codec-family change.** H.264 ↔ HEVC is a new sample entry, not new
  parameter sets, and MSE needs `changeType()` for it, which no playlist
  tag asks for. The comparison refuses to rotate across one: the new
  family's samples are not published, a Warning event names the restart,
  and the limitation in [Known limitations](#known-limitations) stands.
- **DASH.** One `SegmentTemplate` names one `initialization`, so the MPD
  follows the newest generation. Its `@startNumber` addresses only the
  live edge (see [DASH manifest](#dash-manifest)), so there is no seeking
  back through it at all; the one MPD revision published when the last
  old-generation segment closes lists that segment under the new init,
  reachable only by a player whose live delay still reaches it. HLS is
  the DVR path; a Period per generation is the DASH answer (#144).
- **Clip export from whole segments.** The fallback that concatenates
  segments fetches the init those segments name; a window straddling a
  change is refused as settled rather than retried, because the two halves
  cannot share a file without re-encoding — which the exact-cut path does.

## Target duration (`#EXT-X-TARGETDURATION`)

The tag is derived from the **rows** — the longest one in the window, held as a
high-water mark — not from `segment_duration_secs`.

RFC 8216 §4.3.3.1 puts the constraint on the rows: every `EXTINF`, rounded to
the *nearest* integer, must be no greater than the advertised target. Nearest,
not up — a 2.4 s row is 2 against a target of 2, and only 2.5 s needs 3. The
configured target is kept as a floor, because segments cut at or past it and a
window that has not yet seen a long segment should still advertise the familiar
number.

This matters because the segmenter cuts on the first IDR **at or past** the
target, so a GOP that does not divide it produces rows longer than it — 5 s rows
against a 2 s target for a 5 s GOP. Rows carry their real length (see [A segment
is dated by the length it actually ran](#a-segment-is-dated-by-the-length-it-actually-ran)),
so deriving the tag from the config published `#EXT-X-TARGETDURATION:2` over
three `#EXTINF:5.000` rows. Apple's `mediastreamvalidator` errors on that, and
on a low-latency playlist it took `HOLD-BACK` down with it: three times the
*configured* target is `6.000` s against 5 s segments — 1.2 segments of
hold-back, where the tag's own definition requires three target durations, so a
player started inside a segment the origin had not finished writing. `HOLD-BACK`
is now three times the target that was actually published.

**The published value is a high-water mark**, held per output in
`CmafState::target_duration_published`. It rises the moment a longer row enters
the window; it does not fall when that row is trimmed. A player reads this once
and sizes its reload cadence, its buffer and — in low-latency mode — the point
it starts playing from against it, so a value that shrinks between reloads
retracts a decision it has already acted on — the spec's model is a playlist a
server appends to and trims, not one whose declared bounds move under a player.
A source alternating GOP lengths would otherwise move the tag on every trim. The cost of holding the high
mark is a reload interval sized for the longest segment the flow has produced,
which is the conservative direction; the cost of oscillating it is a player
re-planning mid-session.

Be aware how far that cost reaches. The mark is only ever raised — not on a
re-anchor, not on a source restart — so **one IDR-starved segment sets it for
the life of the output**, and because `HOLD-BACK` is three times the published
tag, a single 15 s segment pins `HOLD-BACK` at 45 s and triples the distance
back from the live edge at which a non-low-latency player starts. Legal, and in
the safe direction, but it is start latency and it does not come back. It does
reset on a flow restart, which builds a fresh `CmafState` — the one path where
the no-shrink property does not hold, and harmless only because the playlist is
empty at that moment anyway.

Operators who want the tag to sit exactly on the configured value should set
`segment_duration_secs` to a multiple of the encoder's GOP.

## Absolute time on the playlist (`#EXT-X-PROGRAM-DATE-TIME`)

Each playlist row carries the wall clock of its own first sample, and **every**
row emits its own `#EXT-X-PROGRAM-DATE-TIME`.

The clock is per row rather than once per stream on purpose. The playlist is a
rolling window: the first row changes as the oldest are trimmed, and a tag
anchored to when the *stream* started would go on naming a segment that is no
longer listed, with the error growing without bound for as long as the session
runs. Nothing would report it.

### The date comes from the media timeline, not from the clock at publish

`program_date_time` was `Utc::now() - segment_duration`, sampled as each
segment closed. That records when the edge got round to writing the segment,
not when the content happened, so the tag carried whatever scheduling and
pipeline delay sat between the two.

It is derived now: `seg.base_dts_90k` — the first sample's decode time on the
source's own 90 kHz clock, which no unwrapper rebases — placed against a
wall-clock epoch consulted **once per flow**. The decode time, because that is
where a player anchors the tag: hls.js takes a fragment's start from its
`tfdt` and dates a picture as the tag plus (PTS − start). `FLOW_EPOCHS` is
keyed on the flow rather than the output precisely so that two renditions of
one source, which see the same RTP packets, date every picture *identically* —
subject to one qualification about the 33-bit PTS wrap, below. A segment is
recognised across the two by its first presentation time (`base_pts_90k`),
since with B-frames the first decode time differs between a passthrough
rendition and its all-intra proxy. A sample implying an epoch
more than ten seconds from the held one is a source restart or a PTS
discontinuity rather than jitter, so it re-anchors, logs, and declares itself on
the playlist.

Measured on the demo rig, before and after:

| | before | after |
|---|---|---|
| wander within a rendition | 27 ms (main), 67 ms (proxy) | **0 ms** over 96 segments |
| same segment, the two renditions apart | 31–81 ms, moving ~50 ms per sample | **0 ms** over 96 segments |

Why it mattered: ~68 ms is 1.7 frames at 25 fps, and the DVR player relates its
two renditions through these dates in order to lay a full-resolution still over
a low-resolution picture. The still measured two frames late, differently each
time — which a viewer describes as the picture jumping to a different moment.

**One tag was also not enough.** It is spec-legal, and a player derives the
rest by accumulating `EXTINF` — but that hangs the whole window off a value
belonging to whichever segment is currently first, so the derived timeline
shifts every time the window slides, and a consumer accumulates straight
through a discontinuity with no way to see it. On a 2h30m window that is
several thousand additions resting on one number. A tag per row costs ~50 bytes
against a segment of a couple of megabytes.

### The epoch is steered, because a media timeline is not a wall clock

Deriving the date from the media timeline removes the jitter, but pins wall
clock to a single sample. Measured on the demo rig over 16 minutes, the source
publishes **960.00 s of media in 960.39 s of real time — 407 ppm slow**,
steadily. Held, that is **3.7 s** of walk in the operator's time-of-day readout
across a 2h30m session.

So the epoch tracks it, through a small control loop with three parts. Each
matters, and the middle one was learned the hard way.

**Filter the sample.** `implied` — the wall clock this segment's publish time
suggests for the epoch — carries the publish jitter. It is low-passed into
`FlowClock::filtered` at a gain of 0.02, roughly a 200 s time constant at 2 s
segments.

**Steer towards the filtered value, not the raw one.** This is the part that
was wrong first time round. The correction is a clamp, and publish jitter is
larger than the clamp, so comparing against the raw sample made the clamp bind
on nearly every segment: the loop moved its full step toward whichever side
the noise fell, and only the *imbalance* between those excursions corrected
the drift. It was chasing noise, and it recovered only about three quarters of
the error. Filtered first, the clamp bounds how fast the epoch may move rather
than deciding how far.

**Clamp the step to 5 ms per segment.** That covers a source up to 2500 ppm
out, while no single date moves more than an eighth of a frame — against the
27-67 ms of noise that re-sampling the wall clock produced, and monotonic
rather than random.

**Two renditions must still agree exactly**, and steering threatens that: they
date the same segment at different instants, so the second would otherwise see
an epoch that had already moved. `FlowClock` therefore remembers the epoch in
force for each of the last sixteen segments, and a second caller for the same
`base_dts_90k` reproduces the first answer rather than recomputing it.

Verified on the rig: renditions **0 ms apart over 41 shared segments**, wander
within a rendition **5 ms** — the clamp, by design.

| | drift | walk across 2h30m |
|---|---|---|
| epoch pinned | 407 ppm | 3.7 s |
| clamped against the raw sample | 102 ppm | 0.9 s |
| filtered, then clamped | **89 ppm** | **0.8 s** |

**The filter did not deliver what the theory predicted, and that is unresolved.**
With a gain of 0.02 the filtered estimate should lag the ramp by about 40 ms
and then track it exactly, leaving the epoch moving at the source's own rate
and the residual near zero. Measured, it recovers 78 % of the drift and the
remainder is steady — the lag grew 27, 10, 26 and 22 ms across four
four-minute intervals, with no sign of converging further. So there is a term
here that this model does not account for; it has not been chased, because the
constant below is four times larger and swamps it.

If a future source is genuinely clock-locked, the loop simply never has
anything to do; the clamp only caps how fast it may correct.

#### Testing this: the endpoint is not enough

A tracking test that checks only where the clock ends up **does not fail when
the loop chases noise**. It still arrives in roughly the right place; it gets
there by bouncing. Steering from the raw sample survived exactly such a test.

The tell is in the *steps*: raw-sample steering makes consecutive published
dates differ from a clean segment-length step by the full clamp, every
segment. Assert that, over a run long enough for the filter to settle, and the
fault is unmissable.

### Reading the clock is not the same as steering it

A low-latency output publishes a row for the segment it is *currently writing*,
and republishes it on every chunk emission — four times a segment at the default
500 ms chunk against a 2 s segment, ten times at 200 ms. Those calls may only
read the clock.

Dating an open segment with the close-time arithmetic — which is what
`publish_ll_hls` did — feeds the loop a sample resting on an assumption that is
false. `implied = now - segment_duration - media_secs` says "this segment closed
about now"; the segment has in fact only just started. The sample lands
`segment_duration - chunk_duration` early, so the epoch does, and so does every
date the flow publishes: **1.5 s early at the defaults**, 1.8 s at 200 ms
chunks. It is wrong from segment zero rather than converging, because the first
such call is the one that *founds* the flow's epoch — and because the biased
call also remembered the segment, the honest sample taken when it genuinely
closed hit the per-segment cache and was discarded. Both renditions of a flow
share the epoch, so a plain sibling doing everything right was dragged with it:
the two agreed exactly, and both were wrong by twenty to seventy times the
wander this whole mechanism exists to remove.

`FlowClock::date_open_segment` is therefore read-only. It looks the position up
in the per-segment history, falls back to the current epoch, and writes nothing
back. It returns `None` — no `#EXT-X-PROGRAM-DATE-TIME` on that row at all —
when the flow has not closed a segment yet, or when the position sits on a
timeline the held epoch does not describe. So a low-latency output's opening
playlist carries no date for about one segment. The tag is optional (RFC 8216
§4.3.2.6); a date wrong by most of a segment is not the better trade. Seeding
the epoch from the open segment was the alternative, and it founds the flow's
clock — and its sibling's — on a sample taken at an arbitrary instant inside a
segment, carrying whatever the pipeline delay was at that moment, in exchange
for one segment's worth of tag.

The suite was green through all of this, because every date test called the
close path.

**And the first two tests written for the fix did not close that hole either.**
`the_low_latency_path_publishes_open_segments_on_wall_time` drives the real
sequence — open, ten chunk publishes, close — and
`a_low_latency_rendition_does_not_drag_its_plain_sibling` asserts against wall
clock rather than against the sibling, which is what catches a flow where both
renditions are wrong together. But both call `open_segment_date` themselves, so
they pin the *arithmetic* and not the *wiring*, and the fix is a wiring change:
one call site choosing the read-only function. Reverting exactly that line, with
`FlowClock` untouched, put the flow epoch back to 1.8 s early and left every one
of those tests passing. The only thing that noticed was `dead_code` under
`-D warnings`, which is a lint, not a test.

The seam that closes it is `ll_playlist_entries`. `publish_ll_hls` cannot be
called from a test — it takes a `CmafState` holding a live chunked-PUT handle
and ends in an HTTP request — so the row-building was lifted out of it into a
pure function taking an `OpenSegmentRow` (sequence number, URI, parts, base
DTS) instead of the `LlSegment` that owns the socket.
`a_low_latency_playlist_never_founds_the_flow_clock` asserts that publishing an
in-progress row on a flow that has closed nothing leaves `FLOW_EPOCHS` without
an entry at all, and
`publishing_a_low_latency_playlist_does_not_drag_the_flow_epoch` drives thirty
segments of the real publish sequence through the same functions the output
calls. Under the revert the first fails on the founding call and the second
fails on segment 0, chunk 1, at −1800 ms.

### A segment is dated by the length it actually ran

The segmenter cuts on the first IDR **at or past** the target, so a segment is
as long as its last GOP made it: equal to the target only when the GOP divides
it, and up to a GOP longer when it does not. A 1.5 s GOP against a 2 s target
produces 3 s segments; a 5 s GOP against the same target produces 5 s ones.

The plain path has always passed the closed segment's real
`duration_90k / 90 000` to the flow clock. The low-latency close passed
`config.segment_duration_secs` — the configured target. That tells the clock the
segment ended `actual − nominal` earlier than it did, so `implied` lands late by
exactly that, and so does the epoch it founds: **+1000 ms** in the 1.5 s-GOP
example, **+3000 ms** for a 5 s GOP against a 2 s target. It does not converge,
because every sample says the same wrong thing — there is no error for the slew
to correct against.

It is the open-segment bug one magnitude down, and it spreads the same way.
Both renditions share the epoch and the per-segment cache makes the second
reproduce the first's answer, so whichever dates first decides for both — and
the low-latency output usually did, because it had only its PUT's tail
outstanding at the close while the plain path was still pushing a whole segment
body. Both paths now sample the clock *before* their upload rather than after it
(see [The close-time sample is taken before the
upload](#the-close-time-sample-is-taken-before-the-upload)), so that race is
down to scheduling — but the sharing is unchanged, and so is the rule that a
biased sample poisons the flow rather than one output of it.

The real length is already in hand at the close: `push()` runs in
`handle_video`, before `handle_ll_cmaf`, so the segmenter has already opened the
next segment and `open_segment_base_dts_90k()` reports where the closed one
ended. `closed_ll_entry` takes that as `next_base_dts_90k` and uses the
difference for both the date and the row's `EXTINF`, falling back to the nominal
figure only when there is no next segment to measure against. Leaving `EXTINF`
nominal while the date came from the real length would have been worse than
either: the playlist would then state a 2.000 s step between two rows dated 3 s
apart.

That derivation is a *call site*, and call sites are where every bug in this
area has shipped. `closed_ll_entry` takes the next segment's base as an
argument, so a test can hand it a literal and prove nothing about where the
output gets it; the derivation itself is
`CmafState::closed_segment_end_dts_90k`, pinned by
`the_closed_row_takes_its_length_from_the_segmenter`, which drives a real
`VideoSegmenter` and fails when the derivation is reverted to `None`. The
identity it rests on — after a segment-closing `push`, the open segment begins
exactly where the closed one ended — is pinned in the segmenter's own tests by
`the_open_segment_begins_where_the_closed_one_ended`.

Rows carrying their real length is also why `#EXT-X-TARGETDURATION` had to stop
coming from the config — see [Target duration](#target-duration-ext-x-targetduration).

### One flow, one lap of the PTS clock

The epoch is keyed on the flow because two renditions see the same RTP packets
and no unwrapper rebases, so a picture sits at the same media position in
both. That holds only while both outputs have counted the same 33-bit PTS
wraps, and the unwrappers live in the segmenter (`PtsUnwrap` for audio,
`NearestLapUnwrap` for video) — one per output *and* per track, counting from
whenever that output started.

An MPEG-TS PTS wraps every 2^33 ticks: **26 h 30 m** at 90 kHz. Add a second
rendition to a 24/7 channel after that, or let an `UpdateFlow` restart one, and
the new instance reports the same content 2^33 ticks — 95 443.7 s — below its
sibling. Each then implies an epoch more than a day from the other's, so each
re-anchors the other: `recent` is cleared on every segment and the two can never
agree, the epoch collapses back to `now - segment_duration` (the per-segment
sampling this mechanism replaced), and the node logs a source restart twice a
segment forever, naming a cause that never happened.

`FlowClock::align` corrects it where it is only a presentation detail: an
incoming position is moved by whole laps until it lands within half a lap of the
flow's last one. A wrap *inside* one output is already counted by that output's
own unwrapper and passes through untouched; a genuine restart moves by minutes
or hours, nowhere near the 13-hour half-lap, and reaches the re-anchor test
unchanged.

**Rebasing inside `PtsUnwrap` itself (returning `pts - first_pts`) would fix it
at the source, and must not be done.** Video and audio hold separate
`PtsUnwrap` instances whose first samples are different frames, while
`build_muxed_segment` writes both tracks' `base_media_decode_time` into one
`moof` and relies on them sharing the source's absolute timeline. Rebasing each
independently would offset audio from video by the gap between their first
samples — permanently, on every flow, on the one path a browser decodes.

### A re-anchor is declared, not absorbed

Two things move the published dates discontinuously, and neither is a fault to
be removed:

* **A source restart or PTS discontinuity** — once it reaches the flow clock.
  The implied epoch moves by the whole elapsed time, crosses
  `EPOCH_REANCHOR_SECS` (10 s), and the clock re-anchors on the new sample.
  Since the output keeps one media timeline (see [One media timeline,
  whatever the source does](#one-media-timeline-whatever-the-source-does)) a
  jump in the source's timestamps reaches the clock only as the wall-clock
  gap it came with: a source that was away for minutes re-anchors, a loop or
  an excursion on a wrong clock does not.
* **A source outside the slew band.** The epoch corrects by at most 5 ms per
  segment — about 2500 ppm at 2 s segments — so a source further out than that
  falls behind until the error crosses the same 10 s and snaps. Simulated, a
  4000 ppm source snaps ten seconds every ~110 minutes and a 10 000 ppm source
  every ~22 minutes, indefinitely.

**The re-anchor test runs before the per-segment cache, not after it.** The
other way round — which is how it shipped — a source coming back at PTS 0 while
`0` was still one of the sixteen remembered positions was answered out of the
cache with the epoch from an hour earlier: the re-anchor branch unreachable,
`recent` never cleared, no log line, nothing on the Events page. Sixteen entries
is about 32 s of a 2 s-segment flow, which is exactly when a flapping source
comes back. The cache exists to make two renditions agree about one segment; it
does not get to outvote the discontinuity detector.

The log escalates with the shape of the fault. One re-anchor is news and goes
out at INFO. A *run* of them — three or more inside a minute of each other — is
reported at WARN, and then once every hundred, because a re-anchor loop reading
as routine news is what made the PTS-wrap case above so hard to see.

And the playlist says so. `date_closed_segment` reports whether it re-anchored,
the flag rides on the playlist row, and `build_hls_playlist` writes
`#EXT-X-DISCONTINUITY` immediately before that row's date. Without it the window
carries the contradiction in silence: on `dvr_window_secs: 9000` that is 4499
rows on the old epoch and one on the new, every one advertising a clean
`#EXTINF:2.000` step from its neighbour — which RFC 8216 §6.2.1 makes the
server's job to signal.

`#EXT-X-DISCONTINUITY-SEQUENCE` carries the count of tagged rows that have
already been trimmed off the front of the window. It is counted as they leave
(`CmafState::trim_playlist`) rather than derived from what remains — once the
row is gone the playlist holds no trace of it, and a player reloading across
that trim would see its own count go backwards. It is omitted while the count is
zero, which an absent tag already means, so a stream that never re-anchors
writes exactly the playlist it always did.

**Both renditions carry the tag, or the count they publish diverges.** A
re-anchor is discovered exactly once — by whichever rendition closes the segment
first. The sibling closing that same segment lands within tens of milliseconds
of the epoch that was just re-anchored to, so it never trips the ten-second test
itself; it is answered out of the per-segment cache. That cache remembered the
epoch and returned a hard-coded `false` for the flag, so the second rendition
published the *identical* hour-long jump with a clean `#EXTINF:2.000` step and
no `#EXT-X-DISCONTINUITY` at all — and from then on the two disagreed about
`#EXT-X-DISCONTINUITY-SEQUENCE`, which RFC 8216 §4.3.3.3 makes a number a player
carries with it across a rendition switch. `recent` therefore holds
`(base_pts_90k, epoch, discontinuity)`, keyed on the first presentation time
that both renditions share: the sibling reproduces both, exactly, or
neither.

The low-latency in-progress row never *declares* a discontinuity — one is
discovered by the sample that re-anchors the clock, and the open-segment path
takes no sample. It does reproduce one a sibling has already found under that
segment, for the same reason: the re-anchor has already moved the date the row
is about to publish, and a moved date with no tag is the contradiction the tag
exists to close.

#### Both renditions carry the tag only while their skew is under one segment

"Both renditions tag the same row" is conditional, and the condition is how far
apart in wall time the two renditions close the *same* segment. The bound is one
segment duration.

Modelled against a restart on segment 20 of a 2 s-segment flow: 45 ms, 0.5 s,
1.5 s and 1.9 s of skew produce identical dates and identical flags on both
renditions, and one tag each. At 2.5 s — one segment — the leader tags rows 20
and 21 while the laggard tags 19 and 21: two date disagreements and two flag
disagreements, and `#EXT-X-DISCONTINUITY-SEQUENCE` diverges as soon as the
window rolls past row 19. At 8 s of skew it is six of each.

The mechanism is `reanchor`'s `recent.clear()`. A rendition still holding a
*pre*-restart segment to close when the leader re-anchors finds the per-segment
cache empty, takes a sample of its own implying the old epoch, and re-anchors
back — after which the two take turns re-anchoring each other for as long as the
skew lasts. `FlowClock`'s own comment assumes the renditions run "within a
segment or two of each other"; this is what that assumption is worth, and the
`recent` field says so where the cross-rendition invariant is claimed.

**The clear is load-bearing, which is why the bound is not simply widened.** A
source restarting at PTS 0 re-uses `base_dts` values the cache is still holding,
and the lookup returns the *oldest* match, so keeping the entries across a
re-anchor would answer the next post-restart segment out of the pre-restart
epoch — an hour-stale date published with no tag at all, which is strictly worse
than a skewed rendition disagreeing. Widening it means letting the cache be
consulted before the re-anchor test (the reverse of the ordering [a previous
fix](#a-re-anchor-is-declared-not-absorbed) established) with an entry honoured
only when the fresh sample agrees with it to within `EPOCH_REANCHOR_SECS`. That
is a change to the detector's contract on both dating paths, and it is not worth
making blind: the mechanism that could realistically push two renditions of one
flow seconds apart was the origin, and that one is closed below.

The failure is at least reported rather than silent — a run of three re-anchors
inside a minute escalates to the WARN that names this exact cause ("either two
outputs of this flow disagree about the timeline, or the source restarts on
every segment").

### The close-time sample is taken before the upload

`date_closed_segment` reads its `now` as the instant the segment closed: it
subtracts the segment's length and its media position from it to imply the
flow's epoch. The segment closes in `push()`. Both publish paths used to sample
the clock *after* the upload returned — after `http_put` on the plain path,
after the chunked PUT's `finish()` on the low-latency one — so the origin's
response time was inside every sample.

The upload client's request timeout is 30 s. A slow-but-**successful** PUT could
therefore hand the clock a close-time sample past `EPOCH_REANCHOR_SECS` and
re-anchor a timeline that never moved: modelled, 5.0 s and 9.9 s stalls produce
no tag, while 10.1 s, 15 s and 29 s stalls each produce two — the stalled
segment and the one after it — before the clock settles again. Both renditions
took the tag from the cache, so they stayed in agreement, and the dates really
had jumped, so the tag was not dishonest. It was still a discontinuity caused by
a busy origin rather than by the source.

Sampling before the upload removes the origin from the sample entirely. It also
takes the origin's latency out of every *ordinary* sample, where the filter had
been absorbing it, stops two renditions publishing to different origins
disagreeing by the difference in their response times, and shrinks the skew that
the bound above depends on to encode and scheduling jitter — tens of
milliseconds, measured.

**And the sample is as of the closing packet's arrival, not its processing.**
The [intake](#threading-and-performance) brought the origin's latency back by
another route: a wait on the origin now leaves the output behind its feed rather
than short of packets, and a segment closed from that backlog was dated as if
its packets had just arrived — the stall above, through a queue instead of an
upload. Its reach was the intake's: up to about fifteen seconds of a 10 Mbit/s
SDI feed, where the broadcast ring had capped it at 2.4 s, so a wait on the
origin past ten seconds re-anchored the flow, and a rendition that stayed that
far behind its sibling would have re-anchored the two against each other on
every segment. So the intake records when it took each packet off the
broadcast, and both close sites, and the low-latency open row, date by
`CmafState::arrival_now`: now, less the time the packet that closed the segment
waited in the intake. While an output keeps up that is microseconds, and the
sample is what it always was. The pieces are pinned by
`a_backlog_in_the_intake_is_dated_by_arrival`; the wiring by
`engine::cmaf::arrival_tests`, which runs the whole output — plain and
low-latency — against a local HTTP origin that holds one segment's PUT for
12 s, longer than a 64-message broadcast ring holds the feed many times over,
and checks that no packet is lost, every segment is published, no playlist
declares a discontinuity, the flow's epoch never re-anchors, every row after
the first carries a date, and every date sits within −500 to +750 ms of when
that segment's first frame was published — a bound loose enough for a loaded
test run that still catches the backlog's eleven seconds, not a measure of how
accurate the dates are. Each of the three `arrival_now()`
call sites edited back to `Utc::now()` fails it, and so does an intake too
small to ride the stall. What it does not cover: the feed is synthetic H.264
(real parameter sets, filler slices — a default build has no H.264 encoder, and
passthrough never decodes a picture), so no re-encode; no audio, so no muxed
fragments; no DASH, no encryption; one rendition and one stall; and it takes
about 25 s of real time per path, since the dating it checks is wall-clock
dating. Nor is it the field measurement: that a real origin's stalls on
bilby-voyager stay within the budget is still to be measured there.

### A re-anchor reaches HLS only, not DASH

`build_dash_mpd` has no discontinuity input, and `availability_start_unix` is
latched at the first segment and never re-anchored, yet is still fed to the MPD
after a restart has moved every date. An output configured
`manifests: ["hls", "dash"]` therefore declares the re-anchor to HLS players and
hides the same jump from DASH players. This asymmetry is **new** — it was
created by adding the HLS tag.

Re-anchoring `availabilityStartTime` would not fix it and would make things
worse: it is the anchor from which the availability of every segment in a
dynamic MPD is computed, including segments already delivered, so moving it
retroactively redefines the timeline rather than declaring a break in it. DASH's
signal for a discontinuity is a new `Period`, with `Period@start` at the break
and the new Period's own `SegmentTemplate` anchoring.

That cannot be bolted on to this MPD as it stands. `write_segment_template` sets
`@startNumber` to the *newest* segment on every publish, so segment N maps to
presentation time 0 in the current Period and the mapping between number and
presentation time moves on every MPD update — a Period boundary placed on that
timeline would carry no information. Fixing the discontinuity signal means
fixing DASH segment addressing first (a stable `@startNumber` plus
`@presentationTimeOffset`, or `SegmentTimeline` with explicit `S@t`), which
wants a `dashif-conformance` run before it lands. Tracked as
[bilbycast-edge#144](https://github.com/Bilbycast/bilbycast-edge/issues/144);
until it is closed, an output that needs the signal should publish HLS.

### What this does *not* fix: the constant

The live edge sits **~1.6 s behind wall clock**. That is pipeline delay, baked
into the epoch's founding sample and then held. The old implementation hid it
by *defining* the date as publish time — the readout then showed ~0 s behind
while claiming the content happened when the edge finished writing it, rather
than when it was captured.

Neither knows the true capture time, because this input cannot supply it.
**SRT/MPEG-TS carries no absolute clock**: PCR is relative and there is no
RTCP sender-report path. So absolute accuracy is bounded by that constant
whatever the loop does, and the drift figures above sit inside it.

Closing it needs a source of real time. Two exist in principle:

* **Native SDI.** The edge already extracts SMPTE 12M timecode from VANC
  (bilbycast-edge#59) — but on the `sdi_io` input path, not on an SRT ingest
  of an SDI feed. A flow taking SDI directly could date segments from the
  source's own time of day.
* **A source that embeds time** in the transport — an ID3 or KLV timestamp, or
  SCTE-35 with a real `pts_adjustment` reference.

Until one of those is wired in, treat the published time of day as accurate to
about a second in absolute terms, and exact in relative terms — which is what
the DVR player actually depends on.

This is what lets a browser relate a position on its own timeline to a moment in
the real world — hls.js zeroes its timeline at whichever fragment it happened to
load first, so `currentTime` means nothing across sessions. The scrub-preview
index below depends on it, and so does any "what time was that?" surface.

## Why the proxy rendition is x264 on NVIDIA hosts

On any node that does not advertise `h264_vaapi` or `h264_rkmpp` — which is
every NVIDIA host — the DVR proxy is `x264`, on the CPU, even with a working
NVENC. That is a deliberate choice and it has been measured; this section
exists so it is not "fixed" by somebody reading the CPU graph.

### NVENC cannot express all-intra directly

This is not a new finding: `manager-core`'s `dvr_provision.rs` already keeps an
`ALL_INTRA_CAPABLE` allowlist of `h264_vaapi` and `h264_rkmpp`, with the note
that *"NVENC's absence is the load-bearing one: it is the encoder a
well-specified node is most likely to have, and picking it would break the
feature on exactly the hardware an operator would expect to work best."* What
follows is the edge-side confirmation and the numbers behind the trade, so the
same question does not get re-opened from scratch on this side of the wire.

The proxy must be all-intra — that is the whole reason it exists, so a jog
lands on a frame without decoding from a keyframe. `gop_size: 1` is how that is
asked for, and **NVENC refuses it**:

```
[h264_nvenc] InitializeEncoder failed: invalid param (8):
             Gop Length should be greater than number of B frames + 1
```

With `bf = 0` the check still demands `gop >= 2`. NVENC's own all-intra mode
is FFmpeg's `gop_size = 0` (`frameIntervalP = 0`, "intra-only" in the
vendored `nvenc.c`), which bilbycast cannot express: `validate_video_encode`
floors `gop_size` at 1 and the wrapper passes the value straight to
`avctx->gop_size`. Reaching it would be a per-backend sanitiser in the
wrapper's open (`gop_size: 1` → `avctx.gop_size = 0` on the NVENC backends
only — not a 0 accepted in validation, which resolves before the backend is
known and means something different on every other encoder), and it is
unverified on hardware. Forcing an IDR per frame is the other route, and it
was closed until ffmpeg-video-rs#7: `VideoEncoder::force_next_keyframe` sets
`AVFrame.pict_type = AV_PICTURE_TYPE_I`, which NVENC treats as a forced
*intra* picture (`NV_ENC_PIC_FLAG_FORCEINTRA`), not an IDR, unless the
encoder's `forced-idr` private option is set. Only an IDR gets
`AV_PKT_FLAG_KEY`, so every such frame reported `keyframe = false` (1 keyframe
in 75 forced frames on the z440), and the segmenter, which marks sync samples
on IDRs, saw NVENC's natural IDR cadence alone. The wrapper now opens NVENC
with `forced-idr` set, so a forced frame is an IDR; but nothing in the edge
forces one on every frame of a long-GOP NVENC encode — CMAF forces one per GOP
boundary of the configured `gop_size`, and `gop_size: 1`, which would make that
every frame, is the open NVENC refuses — so the route would still have to be
built, and it is unmeasured as a proxy. Either way: anything that silently
accepted `gop_size: 1` on NVENC and produced a long-GOP stream would give a
rendition that plays perfectly and cannot be jogged, which is the failure the
manager's DVR page exists to make visible — it shows the proxy encoder each
session actually got (`proxy_codec`, also returned by
`POST /api/v1/dvr/sessions/{id}/activate`).

### The encode is not where the cost is

Measured on the z440 (Xeon E5-1650 v3, GTX 1080 Ti), 30 s of 1080p25 scaled to
640x360:

| pipeline | CPU |
|---|---|
| decode + scale only | 9.42 s |
| decode + scale + x264 all-intra | 12.93 s |
| decode + scale + NVENC forced-IDR | 10.06 s |
| NVDEC + `scale_cuda` + NVENC | **0.39 s** |

So the encode is **3.51 s of 12.93 s** — about a quarter. Moving only it to the
GPU saves ~2.9 s per 30 s, roughly a tenth of one core. The decode and scale are
the other three quarters, and they are what a GPU pipeline actually collapses:
33x for the whole chain.

### And it costs bitrate

On the same 30 s synthetic clip as the table above, with a 3000 kbps target
that neither encoder came near (the content is near-static, so rate control
was not binding), NVENC all-intra produced **1.10 MB** where x264 produced
**0.72 MB** for identical content — 53% larger, i.e. NVENC needs about half
as many bits again for the same all-intra picture. The provisioned proxy is
CBR at 3000 kbps, where both emit the same number of bytes by construction,
so there it is the picture that pays. The proxy is what `balanced` mode
streams and what a tablet pulls, and it has to stay readable frame by frame,
so quality per bit is not a spare resource here. (Not re-measured at the
provisioned CBR rate.)

### The decode is the part worth moving, and only if it stays on the GPU

Measured on real SDI content — a 10 s recorded segment of the live 1080p25
feed, not a synthetic pattern — scaled to 640x360 and encoded all-intra:

| pipeline | CPU | vs software |
|---|---|---|
| all software | 6.06 s | — |
| **NVDEC decode, CPU scale, x264** | **2.96 s** | **-51%** |
| NVDEC decode, `scale_cuda`, download, x264 | 7.61 s | **+26%** |
| full GPU: NVDEC, `scale_cuda`, NVENC | 0.66 s | -89% |

Two things to take from that.

**The obvious middle path is a pessimisation.** Decoding and scaling on the
GPU and then encoding on the CPU is *worse than doing nothing at all*, because
the frames have to be pulled back across PCIe and that download costs more
than the scale saves. A GPU pipeline is only cheap while the frames never
leave the GPU.

**NVDEC alone is the good trade.** Letting the hardware decode and handing
frames straight back for a software scale and x264 encode halves the CPU while
keeping everything x264 gives us: native all-intra with `gop_size: 1`, and the
bitrate efficiency the proxy needs. It costs none of the NVENC compromises
above.

The full GPU chain is cheaper again, but it buys the last 38 points by taking
on the forced-IDR work, the 53% bitrate penalty, and a hard dependency on the
NVIDIA stack for a rendition that is meant to be the *reliable* one.

**Whatever is done here needs a runtime fallback, not a probe.** On 2026-09-15
the boot-time capability probe on the z440 had opened eight real NVENC
sessions and reported `nvenc encoder 1080p session capacity probed: 8`; by
the afternoon a driver/userspace mismatch made every `OpenEncodeSessionEx`
fail, and nothing re-probes. A design that trusts the probe would have
produced a DVR that silently stopped working. `output_display`'s
`open_video_decoder_with_retry` (retry, then demote to `Cpu`) and
`st2110_video_io`'s "HW decoder open failed — falling back to threaded
software decode" are the patterns to copy. The CMAF path has neither — and
unlike the transcode outputs' `h264_auto` resolver, whose chain on this host
is `["h264_nvenc", "x264"]`, the CMAF re-encoder pins a single backend
(`ScaledVideoEncoder::new` is a one-element chain, and `*_auto` is refused on
CMAF outputs), so an encoder that will not open is a re-open attempt and a
warning on every frame and an empty rendition, never a fall-through. That is
reachable today: the manager provisions `h264_vaapi` / `h264_rkmpp` off the
boot-time probe bit on hosts that advertise them.

### Where that leaves it

Moving the encode alone is not worth a tenth of a core against 53% more
bitrate, encoder-level work, and a hard dependency on a GPU driver. A full GPU
pipeline — NVDEC decode, CUDA scale, NVENC encode — is worth considering,
because the decode is the real cost. It needs `hw_decode` plumbing the CMAF
path does not have: `video_encode.hw_decode` is *accepted* on a CMAF output,
because the block is the shared `VideoEncodeConfig`, but `VideoReencoder`
ignores it and always opens a CPU decoder — setting it is a silent no-op
today. And it would tie the DVR to the NVIDIA stack on every host that runs
one.

## Thumbnail track (`thumbnails`)

Sprite sheets plus a WebVTT index, PUT to the same ingest as the media so they
age out with it. Off unless configured.

```json
"thumbnails": { "interval_secs": 2, "frames_per_sheet": 20, "width": 160, "height": 90 }
```

**What it is for.** Dragging a scrub bar issues ~20 seeks a second. A seek into
buffered media is immediate; every other position costs a media segment fetch.
Measured with `requestVideoFrameCallback` on a live 1080p feed, 40 seeks over
2 s on spans the player had not visited presented **0–1 frames** — at LAN speed,
at 25 Mbit/s and at 8 Mbit/s alike, and identically on a low-resolution
all-intra rendition, because the cost is the fetch and not the decode. One
sprite sheet is about the size of one media segment and covers a hundred
positions.

**Sizing.** `frames_per_sheet` bounds the *lag*, not the object count: a sheet
only exists once it is full, so the newest `interval_secs × frames_per_sheet` of
the window has no preview. At 100 frames that was the newest 200 s, which on a
300 s window is most of the bar. See #138.

**Layout.** Ten frames wide, not one strip. A hundred 160 px frames in a row is
16 000 px, past the maximum texture size on plenty of Android hardware — and a
browser that refuses the image shows no preview at all, with no error. The
validator refuses a frame width that would cross 4096 px at push time rather
than leaving it to be found on a tablet.

**The index is a rolling window.** Sheets are dropped from it by **age**, so a
sheet leaves no later than the origin evicts it. Pruning by a count derived from
the window is how this was first written, and the arithmetic erred one sheet
long — which meant the oldest stretch of the bar was permanently blank while the
index insisted it was covered.

Cue times are offsets from a UTC epoch written into the file's own header
(`X-BILBYCAST-EPOCH`), and that epoch moves with the window as sheets age out.
Held at the first sheet ever published, every cue would drift further from the
picture it names for as long as the session ran.

Decoding reuses `replay::filmstrip` — a sibling broadcast subscriber that drops
on `Lagged` and never blocks the data path. A failure here costs a preview and
never the media. Reusing it is also why **the thumbnail track needs the
`replay` Cargo feature** (on by default): without it the capture and JPEG
encode it calls do not exist, and a build that has `thumbnails` configured
raises a Warning `config` event naming the rebuild rather than publishing
nothing silently.

Cue times come from each frame's own capture instant, not from
`interval_secs x i`. Captures are skipped rather than padded when a tick yields
no frame, so a derived cadence pulled every cue after a drop earlier by the
length of the gap, accumulating across the sheet. Each cue now runs to the next
frame's real instant, so a gap is covered by the frame before it instead of
becoming a stretch of bar with no preview at all.

## LL-CMAF

LL-CMAF trades compatibility for latency. Enable it with:

```json
{
  "low_latency": true,
  "chunk_duration_ms": 500
}
```

Per segment, the edge:

1. Opens one chunked-transfer PUT request to `{ingest_url}/seg-NNNNN.m4s`.
   The first CMAF chunk carries the `styp` box; subsequent chunks omit
   it (spec-compliant).
2. Every `chunk_duration_ms` of accumulated media, emits one
   `moof + mdat` chunk into the PUT's body stream.
3. Updates `manifest.m3u8` with `#EXT-X-PART:DURATION=0.500,URI="seg-NNNNN.m4s?part=N"[,INDEPENDENT=YES]`
   advertising the part. DASH `manifest.mpd` carries
   `availabilityTimeOffset` on the `SegmentTemplate`. The in-progress row
   carries `#EXT-X-PROGRAM-DATE-TIME` only once the flow has closed its first
   segment — see [Reading the clock is not the same as steering
   it](#reading-the-clock-is-not-the-same-as-steering-it) — and its `#EXTINF`
   is the greater of the configured target and the parts already listed under
   it, since the segment's real length is not settled until the IDR that ends
   it arrives. Pinned at the target, a 5 s GOP against a 2 s target published
   `#EXTINF:2.000` above twenty-five `#EXT-X-PART:DURATION=0.200` rows
   accounting for 5 s, in the same playlist.
4. On the next segment boundary (next IDR at / past target), closes the
   current PUT and opens the next. The row the closed segment contributes is
   dated — and given its `EXTINF` — by how long it *actually* ran, which is the
   next segment's base DTS minus its own; see [A segment is dated by the length
   it actually ran](#a-segment-is-dated-by-the-length-it-actually-ran). At the
   [open-segment cap](#a-segment-no-random-access-point-closes) it closes the
   PUT and opens none until the next random-access point, publishing the
   playlist and MPD then, so the closed row is listed at once.

A segment's PUT is open for as long as the segment is, so it runs under a
deadline of its own: the longest a passthrough segment runs (62 s, the cap
and the 2 s it may look for a clean picture past it) and 30 s more, where
every other upload has the client's 30 s. Under that 30 s, as before
edge#212, every segment longer than 30 s — a GOP past it, or one the cap
closes — was cut part-way (57 parts of 500 ms) and never listed. A
`video_encode` output's GOP is the operator's, and one longer than 62 s is
still cut. The close waits for the origin's response at most 30 s from the
close, whatever the segment ran (`ChunkedPutHandle::finish`), and the
output loop waits with it; under the 92 s alone an origin that took a
two-second segment and never answered held the loop 90 s at every close.

**Ingest requirements.** The ingest endpoint must support HTTP/1.1
chunked transfer encoding on PUT requests with indefinite body length.
Every major CDN (AWS MediaStore, Fastly, Akamai MSL, Wowza, nimble)
supports this natively; static HTTP servers like nginx/apache do not.

**Part URIs end with `?part=N`** — ingests that strip query strings or
treat `?part=` as a cache buster will break LL-HLS part playback. All
mainstream LL-HLS ingests handle this correctly.

## DASH manifest

The DASH writer emits a dynamic MPD conforming to
`urn:mpeg:dash:profile:cmaf:2019` plus
`urn:mpeg:dash:profile:isoff-live:2011`. Key attributes:

- `type="dynamic"` — signals live stream.
- `availabilityStartTime` — Unix epoch of the first emitted segment.
- `minimumUpdatePeriod` — one segment duration; clients re-fetch the
  MPD on that cadence.
- `timeShiftBufferDepth` — `available_segments × segment_duration`, floored at 30 s.
- `SegmentTemplate` with `$Number%05d$`. The video `AdaptationSet`
  addresses the same `seg-NNNNN.m4s` objects the HLS playlist lists.
  The audio `AdaptationSet` does not: whenever this output has built an
  audio track (a source with audio, or `silent_fallback`),
  `write_segment_template` writes it against `aud-$Number%05d$.m4s` — a
  name this output never publishes (see [File naming](#file-naming)).
  Where audio is carried at all it is muxed into `seg-NNNNN.m4s`; on
  the low-latency and encrypted paths it is not carried and `init.mp4`
  declares no audio track, yet the `AdaptationSet` is emitted just the
  same, because both MPD publish sites key it on the audio segmenter's
  existence rather than on the latched `audio_muxing` decision. A DASH
  player that selects the audio representation fetches objects that do
  not exist. Known gap: DASH is a consistent path only for an output
  that has built no audio track; HLS is the path for a source with
  audio.
- `@codecs` — derived from SPS / AudioSpecificConfig:
  - H.264 → `avc1.{profile_idc:02X}{constraint:02X}{level_idc:02X}`
  - HEVC → `hvc1.{profile}.{compat_hex}.{L|H}{level}`
  - AAC → `mp4a.40.{aot}`
- `availabilityTimeOffset` — set to `segment_duration - chunk_duration`
  when `low_latency: true`.

DASH consumers tested: Shaka Player (ClearKey + Widevine), ExoPlayer,
dash.js 4.x. Edge cases:

- `<AdaptationSet>` is a single-adaptation per content type; for ABR
  (multiple renditions of the same content) operators should run
  multiple CMAF outputs and merge the MPDs at their origin (typical
  practice — one edge is one rendition).
- **One `Period`, and no discontinuity signal.** A media-timeline re-anchor —
  a source restart, a PTS discontinuity, or a snap outside the slew band — is
  written to the HLS playlist as `#EXT-X-DISCONTINUITY` and is invisible here.
  See [A re-anchor reaches HLS only, not
  DASH](#a-re-anchor-reaches-hls-only-not-dash) for why the answer is a new
  `Period` and not a moved `availabilityStartTime`
  ([bilbycast-edge#144](https://github.com/Bilbycast/bilbycast-edge/issues/144)).
- `@startNumber` is set to the newest segment on every publish, so the MPD
  addresses the live edge rather than the rolling window that
  `timeShiftBufferDepth` advertises. Browser DVR is served over HLS today.
- **Segment times assume the target length.** The `$Number$` template with a
  fixed `duration` puts segment `n` at `n ×` the target, so a segment longer
  than the target (a long GOP, one the [open-segment
  cap](#a-segment-no-random-access-point-closes) closes) and the gap the cap,
  or a [restart](#decode-order), leaves before the next put the template's
  times off the media. The gap gets no signal here — HLS has its
  `#EXT-X-DISCONTINUITY` — for the reason above: one `Period`. `startWithSAP="1"` stays true, since every segment
  still starts on a sync sample.

## HEVC `hvc1` vs `hev1`

The init segment emits `hvc1` sample entries — parameter sets (VPS /
SPS / PPS) live only in the init, never in-band: each `hvcC` array carries
every set of its kind the source has sent, one entry per id, and declares
itself complete (`array_completeness` = 1), as `hvc1` requires. See [Every
parameter set, by id](#every-parameter-set-by-id). Rationale:

- iOS Safari **requires** `hvc1` and rejects `hev1`.
- Modern Chrome / Edge / Shaka accept both.
- ExoPlayer historically preferred `hev1` but has supported `hvc1`
  since 2.12.x.

If your deployment specifically needs `hev1` (parameter sets in-band
on every IDR), open an issue; the codebase is set up to toggle.

## ClearKey CENC workflow

The default encryption experience uses W3C EME ClearKey — the simplest
DRM and universally supported by Shaka, hls.js, and dash.js.

```json
"encryption": {
  "scheme": "cenc",
  "key_id": "0123456789abcdef0123456789abcdef",
  "key": "fedcba9876543210fedcba9876543210",
  "pssh_boxes": []
}
```

1. The edge emits an `encv` (or `enca`) sample entry in the init that
   wraps `avc1`/`hvc1`/`mp4a` with a `sinf/frma/schm/schi/tenc` chain.
2. Each video sample is subsample-encrypted: NAL length prefix + NAL
   header + ~32 bytes of slice header are left clear; the remainder of
   the VCL NAL is encrypted. Parameter-set NALs stay fully clear.
3. For `cbcs`, the encrypted span is rounded down to a multiple of 16
   bytes (AES block size).
4. AAC samples *would be* whole-encrypted with no subsample split —
   `encrypt_audio_sample` implements it, but nothing calls it. **An
   encrypted output is video-only** (see Limitations), so no audio
   sample reaches this path at all today.
5. `senc` / `saio` / `saiz` boxes with byte-accurate offsets are
   emitted in every `traf`.
6. A version-1 ClearKey `pssh` box is added to `moov` carrying the
   `key_id`.

Clients fetch the clear key via the standard W3C EME ClearKey license
flow — operators return `{keys: [{kty: "oct", kid, k}]}` in JSON from
their `licenseUrl` response. bilbycast-edge does **not** run the
license server — that is operator-managed and lives outside the edge.

### Commercial DRM (Widevine / PlayReady / FairPlay)

The edge does not integrate directly with Widevine / PlayReady license
servers. Instead, operators:

1. Register the content key with their DRM provider (e.g. Google
   Widevine, Microsoft PlayReady, EZDRM, BuyDRM KeyOS, Axinom, Nagra).
   The provider returns a pre-built `pssh` box per system.
2. Paste the hex-encoded box bytes into `pssh_boxes` — one line per
   system:

   ```json
   "pssh_boxes": [
     "00000034707373680000000 ... (Widevine)",
     "00000088707373680000000 ... (PlayReady)"
   ]
   ```

3. The edge wraps each entry verbatim into `moov` alongside the
   ClearKey PSSH. Players pick the system matching their CDM.

**Security note.** The content key itself still lives in the edge
config (`encryption.key`). Operators are responsible for protecting
the node config. There is no rotation flow for this key — the root
`CLAUDE.md`'s secret rotation (`POST /api/v1/nodes/{id}/rotate-secret`)
covers only the node's manager-auth secret — so rotating it is an edit
to the output's `encryption` block, which the edge applies by stopping
and restarting that one output (`remove_output` + `add_output`; the
flow keeps running, and the encryptor is built once at output start).
Rotate `key_id` together with `key`: the init segment carries only the
key ID (`tenc.default_KID` and the ClearKey `pssh`), never the key, so
a new `key_id` changes the init and the restart opens a new init
generation at the join (see [Init generations](#init-generations)),
whereas a change to `key` alone leaves the init byte-identical — the
restored window's rows, encrypted under the old key, stay advertised
under the same `default_KID` as the new ones.

### FairPlay (cbcs only)

Apple FairPlay requires `cbcs` scheme with a 1:9 block pattern and a
constant all-zero IV. Use:

```json
"encryption": {
  "scheme": "cbcs",
  "key_id": "...",
  "key": "...",
  "pssh_boxes": ["<FairPlay KSM PSSH hex>"]
}
```

The edge emits a `tenc` with `default_crypt_byte_block=1`,
`default_skip_byte_block=9`, `default_Per_Sample_IV_Size=0`, and a
16-byte `default_constant_IV` of zeros. Verified against Safari's
native FairPlay EME path.

## Ingest compatibility

Observed behavior against common production ingests:

| Ingest | Standard CMAF | LL-CMAF | ClearKey | Notes |
|--------|---------------|---------|----------|-------|
| AWS MediaStore (HTTP) | ✓ | ✓ | ✓ | Default Content-Type `video/mp4`, `application/vnd.apple.mpegurl`, `application/dash+xml` work. |
| Fastly OA (CMAF Live) | ✓ | ✓ | ✓ | Requires `Authorization: Bearer` — set `auth_token`. |
| Akamai MSL | ✓ | ✓ | ✓ | MSL requires specific URL layout; `ingest_url` should include the MSL path. |
| nimble / Wowza | ✓ | ✓ | ✓ | |
| static nginx | ✓ (whole-segment) | ✗ | ✓ | nginx by default buffers chunked requests in memory; LL breaks. |

If your ingest rejects the default `application/dash+xml` content type
for `.mpd`, the edge has no override today — open an issue.

## File naming

The edge uses the following filenames under `{ingest_url}`:

- `init.mp4` — init segment (ftyp + moov). **Re-PUT every 30 s for the
  life of the flow**, and retried at 1 s while an upload is failing, so
  an origin that lost it self-heals instead of staying broken until the
  flow restarts; budget the PUT rate and size origin cache TTLs for that.
  The track list it declares is still latched the first time the init is
  built — before the PUT, so a failed first upload does not reopen it —
  and never widened; see [Known limitations](#known-limitations).
- `init-N.mp4` — the init for generation N, published when the source's
  parameter sets change under a running output (see
  [Init generations](#init-generations)). A new object each time, never
  an overwrite; the republish covers every generation the window still
  names. An origin that keeps objects by name keeps these until the flow
  is torn down — the relay's origin holds them for the stream's life.
- `seg-NNNNN.m4s` — video / muxed media segment (5-digit zero-padded
  sequence number).
- `aud-NNNNN.m4s` — audio-only media segment. **Reserved and not
  emitted**: when a source has audio it is muxed into `seg-NNNNN.m4s`
  alongside the video, so a separate audio object never appears.
- `thumbs-NNNNN.jpg` — scrub-preview sprite sheet (see below). Only when
  `thumbnails` is configured.
- `thumbs.vtt` — the WebVTT index describing those sheets.
- `manifest.m3u8` — HLS playlist.
- `manifest.mpd` — DASH manifest.
- `seg-NNNNN.m4s?part=K` — LL-HLS part URI (query string distinguishes
  parts within the same segment PUT).

File names are fixed in Phase 5; operators who need custom naming
should set up a URL-rewriting reverse proxy in front of their ingest.

## Testing

- **Unit tests** (`cargo test cmaf::`): 156 tests covering `BoxWriter`
  round-trips, `avcC` / `hvcC` / `esds` shape (every parameter set, one entry
  per id, the `hvcC` header read from the RBSP, and a single-set init pinned
  byte for byte to the builder before edge#204 — HEVC's but for that
  header), the parameter-set table and its id parsers (`param_sets`, and
  `param_set_tests`, which drives the 770_H case and source switches through
  the segmenter), the random-access points of an IDR-less H.264 source and
  the wait for one (`random_access`, and `random_access_tests`, which drives
  the whole output from a broadcast to a local origin), SPS resolution
  parsing,
  m3u8 and MPD golden files, media-segment `data_offset` patching,
  `tfdt` base DTS, AES-CTR / AES-CBC round-trips, CENC subsample
  splitter, PTS 33-bit unwrap, IDR-cut segmenter, HLS part rows, the
  target-duration derivation, the thumbnail index, and the flow clock — the
  last of which takes `now` as an argument, so the low-latency open-segment
  sequence, a restart onto a remembered position, a rendition added across a
  PTS wrap, a snap outside the slew band and two renditions skewed across a
  re-anchor are all driven without a wall clock.

  They are *not* driven without `FLOW_EPOCHS`: only two of the twenty-three
  construct a `FlowClock` directly, and the rest reach it through
  `segment_date_marking` / `open_segment_date`, which take the process-global
  lock. That is deliberate — the bugs here were call sites, so the tests go
  through the same door the output does — but it means the map is shared state
  the suite never clears, and the tests are isolated only by each using a flow
  id of its own. A new test that reuses another's id inherits its epoch and
  will fail somewhere far from the cause.

  Nine of the twenty-three flow-clock tests cover the low-latency path
  specifically, and the rule they follow is that **every bug that has shipped here was a call site**, so a
  test which calls the arithmetic directly proves nothing about the output. The
  open path is driven through `ll_playlist_entries`, which is why
  `OpenSegmentRow` exists at all: `LlSegment` owns a live chunked-PUT handle and
  cannot be built without a socket. The close path was *not* — `closed_ll_entry`
  takes the next segment's base as a parameter and both tests that drove it
  handed it a literal `Some(base + ticks)`, so the derivation the output
  actually uses had no test caller and reverting it to `None` restored the whole
  bug with the suite green. It now runs through
  `CmafState::closed_segment_end_dts_90k`, pinned by
  `the_closed_row_takes_its_length_from_the_segmenter` (a real `VideoSegmenter`,
  pushed until it cuts) and by the segmenter's own
  `the_open_segment_begins_where_the_closed_one_ended`, which pins the identity
  underneath it. Verified by mutation: reverting the derivation to `None` fails
  exactly that one test and leaves the other 155 green. Since edge#212 it reads
  where the segmenter says the closed segment ended
  (`VideoSegmenter::closed_segment_end_dts_90k`), not the open segment's base,
  which after a close at the [open-segment
  cap](#a-segment-no-random-access-point-closes) does not exist:
  `a_row_the_cap_closes_takes_its_length_from_the_segmenter` pins that, and
  fails when the derivation reads the open base again.
- **Interop matrix**
  (`testbed/scripts/cmaf_full_interop_test.sh`): 6 scenarios — H.264
  HLS, H.264 HLS+DASH, HEVC DASH, H.264 LL with chunks, CENC `cenc`,
  CENC `cbcs`. Each scenario feeds real ffmpeg output into the edge
  and validates init.mp4 + segments + manifests via ffprobe + binary
  inspection.
- **Load test** (`testbed/scripts/cmaf_load_test.sh`): 60 s of 15 Mbps
  1080p30 H.264+AAC; verifies no broadcast lag, peak CPU not above 200 %
  (it prints the measured peak — 3 % on the rig — but fails only above two
  cores, `MAX_CPU -gt 200`), correct bitrate, segment count, and ffprobe
  acceptance.
- **CMAF HTTP sink** (`testbed/scripts/cmaf_sink.py`): minimal Python
  HTTP server that accepts PUT + POST (including chunked transfer) and
  saves the body under the last path component. Reusable for local
  development against edge CMAF output.

## Decode order

Passthrough writes the source's own decode order. The demuxer reads each video
PES's DTS when it carries one apart from its PTS (`PTS_DTS_flags` = 3; MPEG-TS
leaves it out when it equals the PTS, which every B-picture's does) and the
output's timeline maps the PTS while the composition offset (PTS − DTS) rides
along unchanged, so each sample is written at its DTS with that offset in the
fragment's `trun` (`VideoSegmenter::push`). The offset is capped at two
seconds (`MAX_COMPOSITION_OFFSET_90K`); a DTS implying more is ignored. Presentation
times are unwrapped across the 33-bit wrap to the *nearest* lap
(`segmenter::NearestLapUnwrap`), and the decode time is the offset before
that: presentation times swing back by the reorder, and the forward-only
`PtsUnwrap` took a B-picture presenting just before the wrap, decoded after a
P-picture just past it, for a whole lap (26.5 h) ahead. The presentation time
rather than the decode time, so the video starts on the lap the audio's
`PtsUnwrap` starts on; a decode time that would fall before zero (the
stream's first pictures presenting within their offset of it) is taken at
zero. Segments are cut, and measured, on decode time; the picture's position
for the audio track (`newest_pts_90k`) is still its presentation time. A
segment's `#EXT-X-PROGRAM-DATE-TIME` stays on its first decode time, which is
where hls.js anchors it (a fragment's `tfdt`), so each picture is dated at its
presentation time in a B-frame rendition and its all-intra proxy alike; the
flow clock recognises the segment across the two by its first presentation
time (`CompletedSegment::base_pts_90k`), which they share where the decode
time does not. A picture whose
PES carried no timestamp is placed one frame after the last decode time,
presenting as it decodes (it used to be pushed at 0, a sample stepping back to
the epoch). The frame is learned from the source's own stamps: the span
between two stamped decode times over the pictures between them, 5–200 ms a
picture, never from a picture placed or held. It is 3003 ticks until one has
been seen, and forgotten where a stream discontinuity's wait ends and at a
restart (below). A placement stands only until the source's next stamp, which
places every picture placed since the last picture queued with a timestamp
again, evenly between the two — where that spacing is 5–200 ms (a gap is left
where it is) and that picture is still queued. So a source stamping one
picture in a few — every third at 50 fps, every second at 59.94, or only its
random-access points — is published on its own frames, on the plain path to
the tick. The output's timeline places those pictures alike, and judges
the next stamp against the last of them ([One media
timeline](#one-media-timeline-whatever-the-source-does)), so a stamp a GOP
on is continuous with them, a video-only source's too. Judged against the
last stamp alone, a video-only source stamping less than once a second had
each stamp taken for a step past the timeline's 1 s window, which on a
track with no other beside it is closed (there a pause and a jump look
alike): its stamps reached the segmenter a frame (3003 ticks) apart, no
frame was learned from them, and its pictures, placed 3003 ticks apart past
each stamp, ran on past the next — into a restart (below) at every stamp
where a GOP's pictures, so placed, spanned three seconds or more (50 fps,
2 s GOPs: every segment 3.3 s long and after a gap, its `tfdt` a frame past
the last one's), else into a seam, a 1-tick sample in every other segment
and every other segment's `tfdt` stepping back (50 fps, 1.2 s GOPs). On the
low-latency path a part takes no placed picture, nor the one
before it, until the frame is known, and the picture's position for the
audio track does not move with one until then. The frame used to be learned
only from two consecutive stamps, which a source stamping one picture in a
few never sends: its pictures were placed 3003 ticks apart, ahead of a
faster source's own frames, each
stamp was held a tick past them (a 1-tick sample at every stamp), and the
drift grew a GOP at a time — at 60 fps with 4 s GOPs past three seconds at the
first, taken for a restart; behind a slower source's frames the picture
before each stamp ran on to it. What remains is on the low-latency path,
where a picture published as a part stays where it went. Where the frame it
was placed by runs long — the source's frame rate rose with no stream
discontinuity, or pictures were lost inside the span the frame was learned
from, which then covers more time than the pictures it counts — the pictures
placed run ahead of the source's, and each stamp is held a tick past them: a
1-tick sample at each stamp, the lead shrinking by about a frame at each, so
on a source stamping only its random-access points one a GOP for about as
many GOPs as the lead holds frames (10 pictures lost in one 2 s GOP at
50 fps: a 1-tick sample at each of the next 11 stamps, 22 s). A lead of
three seconds or more is taken for a restart (below), and the segment after
it follows a gap behind `#EXT-X-DISCONTINUITY` though the source never
restarted (25 fps stamping every picture, then 50 fps stamping only 4 s
GOPs' random-access points: a restart at the first stamp after the change).

A step back of three seconds (the offset cap plus a second) or more behind
the last decode time is **a restart**: the source restarting below its old
timeline. The open segment closes where its own pictures end, its last
running a frame (on the low-latency path the tail its parts left, the PUT
finished and the row listed), and the old timeline is forgotten. A restart
on a random-access point opens the next segment there, its leading pictures
dropped; on any other picture the source's video is dropped until one, as
after the [open-segment cap](#a-segment-no-random-access-point-closes), and
so too in a wait that was dropping what came (the segment it held open
closes the same way). Either way the segment after a restart follows a gap and its
row carries `#EXT-X-DISCONTINUITY`, and an Info log names the restart — the
first, then at most one a minute with the running count. A restart before
any segment has opened closes nothing and leaves no gap. On a muxed output
the segment a restart closes carries its audio up to where its pictures end,
and the audio after the restart shows which timeline it is on. A frame
landing a second or more behind the audio buffered — further back than the
timeline keeps audio on one offset — is the restarted timeline's: the audio
still buffered, past the closed segment, is the old timeline's and is
dropped, old audio arriving after the restart's picture included, and the
segment after the restart carries the restarted audio from its first
picture on, as after the cap, that picture's floor held until then (old
audio arriving late is past it). Audio that carries on — the video restarted
alone, the audio kept continuous by the timeline — is kept, and goes into
the segments whose pictures reach it; a second of it forward of where it
was at the restart, or of the old timeline's last picture where that is
later, ends the rule. Measured from the audio alone, a mux sending its
pictures 1.1 s ahead of their audio (a hardware encoder's) went on sending
the old timeline's audio a second past it after the restart, which ended
the rule: the old audio went into the segments after the restart and the
restarted audio was dropped behind it as an overlap. The restarted audio used to be dropped
until it passed the old timeline's newest. Two cases are still short of
that: restarted audio a mux sends ahead of the restart's first picture
comes before anything shows a restart, and is dropped behind the old
timeline's as an overlap, so the segment after the restart starts without
its first moments of audio; and an `audio_encode` output's re-encoder holds
back source audio up to 4 s behind its input as an overlap
(`EncoderInputClock::place`), so a restart 3–4 s back loses its audio until
it passes where the old timeline's was. The restarted picture used to go into the
open segment behind the last, whose sample ran
0 ticks, and the segment, closed at a random-access point of the new
timeline, behind its start, was listed 0 s long — as was one a wait held
open, cut where the restarted source's random-access point ended the wait;
the next segment's `tfdt` stepped back over media already published, with
nothing in the playlist to say so. The output's timeline takes a video stamp
more than its own 1 s window behind the pictures before it — those placed
without a timestamp included, as the segmenter places them — as a jump and
carries on across it, so a restart reaches the segmenter only where the two
placed such pictures two seconds or more apart: the segmenter placing them
3003 ticks apart, its frame forgotten where a stream discontinuity's wait
ended or at a restart, while the timeline places them by the frame it last
learned, or low-latency parts placed ahead of the source's stamps (above).
Judged against the last stamp alone, the timeline kept a source stamping
only its random-access points that stepped back under a second, at one
more than two seconds of pictures after the last stamp, on its offset three
seconds behind those pictures: a restart, the GOP after it published three
seconds back behind a gap — with the audio's step taken as a jump, its
audio three seconds after its first picture in the one fragment — and a
video-only source stamping less than once a second restarted at every
stamp (above).

A step back of less than three seconds, behind the last decode time or the
newest presentation time (for a random-access point, the newest decode and
presentation times the source stamped itself), is one of two things:

- **At a random-access point it is a seam** (edge#212): an input switch to a
  source whose video lead is shorter, or a splice or loop stepping back,
  within the timeline's own window. Pictures of two sources overlap there and
  only one's can be published: the new source wins. The outgoing source's
  queued pictures from the first one decoding or presenting at or after the
  point are dropped — a decode-order tail, so each picture kept keeps its
  references — and with them any kept picture left less than a quarter of
  a frame before the point (where the two sources' frame grids do not line
  up, that is anything down to a tick, and a run of pictures held a tick
  apart goes whole; the picture before them then runs up to 1.25 frames).
  The point is taken at its own decode and
  presentation times, and its leading pictures are dropped, as after an
  [input switch](#after-an-input-switch). No timestamp moves, so the audio
  and the other renditions stay where the timeline put them. When the
  overlap reaches media already released — the open segment's first
  picture, where the segment before it ends, or on the low-latency path a
  part already published, whose presentation times count too — nothing
  queued is dropped: the point is, and every access unit after it until a
  random-access point past what was queued in decode and presentation time,
  which the outgoing source's last picture runs up to. So too where the
  quarter-frame rule would drop the open segment's first picture. A source
  may send no random-access point past it — an intra-refresh encoder
  restarted behind the picture published, whose only IDR is the one the
  seam drops — so the wait also ends on an H.264 gradual-refresh recovery
  point past what was queued, or, failing one, on the first picture past it
  once the source's decode time has run max(10 s, 3 ×
  `segment_duration_secs`) past the point dropped (a Warning log line), and
  the source's pictures may be wrong until it refreshes them; not while a
  parameter-set change waits for a random-access point, which no other
  picture can apply. Waited on for a random-access point alone, such a
  source's video stopped there for good. A seam
  cuts no segment of its own (a stream discontinuity's wait still cuts
  where it ends). Each logs at Info what it did — the first, then at most
  one a minute with the running count. The step is judged against the
  decode and presentation times the source stamped itself, not against
  pictures placed without a timestamp: those can run ahead of the source's
  own frames — a nominal 3003 ticks apart before a frame is known, or by a
  learned frame the source has since left, once published as a low-latency
  part where no stamp can place them again — and its next random-access
  point lands behind them with no other source in sight. Judged against
  them, every such point would be a seam dropping the source's own
  pictures, up to 40 % of them, and on the low-latency path every other GOP
  whole.
- **On any other picture it is a broken stamp**, held one tick past the last
  decode time so no sample ends before it starts. So is a random-access
  point stepping back behind pictures placed without a timestamp alone, as
  before edge#212.

Until edge#212 a random-access point stepping back was held like a broken
stamp, and every picture after it too until the source's own decode times
climbed past the last: runs of samples one tick long, as many as the step
had frames, presentation stepping back, and `non monotonically increasing
dts` from ffmpeg's muxer reading the published fragments.

`video_encode` drops, ahead of its encoder, a decoded picture presenting at
or before the last one it encoded by less than those three seconds: the
encoder codes pictures in the order they come and its samples carry no
composition offset, so such a picture was a sample stepping back, held a
tick on. The re-encoded rendition shows the outgoing source up to its newest
picture and the new source from past it.

Until edge#156 the segmenter took each picture's PTS as its decode time, and a
reordering source's decode-order PTS stepped back at every B-picture: zero
sample durations, `tfdt` falling back 1.4 s at each cut on the 29.97 fps VH1
clip, and over a thousand ffmpeg decode errors in 140 s. Measured through a
plain and a low-latency output after the fix (40 s each, `ffmpeg -v error`
over the joined init + segments): a progressive H.264 source with B-frames
went from 195 errors and 266 backward decode steps to none, a 1080i25 PAFF
source from 281 errors to none, and an HEVC source with B-frames from 462
backward decode steps to none.

## Known limitations

- **A parameter set first sent outside a random-access point, or one whose
  content changes between IDRs, is followed only from the next random-access
  point.** `avc1` / `hvc1` samples carry no parameter sets, and the init can
  change only at a random-access point (a new [generation](#init-generations)).
  A new id sent mid-GOP stays in the table and goes into the init at the next
  random-access point, where it stays (see [Every parameter set, by
  id](#every-parameter-set-by-id)); slices naming it before then are
  undecodable, once per id per coded sequence — and again after a switch whose
  first random-access point rebuilds the track without it. A PPS re-sent
  mid-GOP with new content leaves the pictures after it decoding against the
  old content until the next random-access point. The lab's `BTS204.ts` (PID
  0x111) does the first: its IDRs carry SPS0 and PPS0, PPS1 arrives only in
  access units between them, and the pictures naming PPS1 in the GOP where it
  first arrives do not decode; from the IDR after it, a new generation carries
  PPS1 and they do. Before edge#212 none ever did: the init held PPS0 alone
  for the life of the output (825 `non-existing PPS 1` errors in 521 s). The
  `sky-sports-arena` capture does the second to its only PPS: 104
  distinct contents of PPS0 in its first 80 MiB, 23 of them on its 44 IDRs, so
  its init rotates at almost every IDR and its mid-GOP pictures decode against
  a stale PPS0 — no better and no worse than before edge#204, though the IDR
  a rotation lands on can differ, since the comparison now reads each IDR's
  own PPS rather than the demuxer's look-ahead. A source that changes the
  bytes of an id it sends only between random-access points, GOP after GOP,
  rotates at each random-access point after a change (a short segment, an
  `#EXT-X-DISCONTINUITY` and a new init each time). Two shapes the table
  cannot tell from others that need the rule from before edge#212 keep it.
  A random-access point bringing an SPS id the table does not hold defines
  each kind it carries — how an encoder changed underneath with no
  discontinuity (or a switch the output sees none for) drops its
  predecessor's sets, whose SPS, the lowest id, would otherwise drive the
  `avcC` profile, level and dimensions — so a source sending SPS0 and PPS0
  in a PES of their own ahead of each IDR, the IDR carrying SPS1 and PPS1,
  loses SPS0 and PPS0 at the first IDR after an output's start or a switch
  from another source: the pictures naming PPS0 in that GOP do not decode,
  and the next GOP's sets bring them back in one more generation (before
  edge#212 they never came back). And new sets sent ahead of a
  random-access point under ids none of the held sets have stay beside the
  old ones, as a source adding an id needs — so an encoder changed
  underneath that renumbers its sets keeps the old ones too. Following all
  of this exactly needs in-band parameter sets (`avc3` / `hev1` sample
  entries), which iOS Safari refuses for HEVC (see [HEVC `hvc1` vs
  `hev1`](#hevc-hvc1-vs-hev1)).
- **A segment that opens on an open-GOP picture is still called
  independent.** An HEVC CRA, and since edge#212 an H.264 recovery point of
  count 0 (see [Random-access points](#random-access-points)), opens a segment
  whose leading pictures reference the GOP before it. Both playlists describe
  every segment as independent — HLS `#EXT-X-INDEPENDENT-SEGMENTS`, and on
  the low-latency path `INDEPENDENT=YES` on the opening part; DASH
  `startWithSAP="1"` — where such a segment is SAP type 3. A player that
  starts or seeks there loses its first leading pictures (two B pictures, under
  100 ms, on a typical broadcast GOP) and decodes on from the I picture;
  one playing on through the boundary loses nothing. The tags are written
  for every source alike, since the output does not know at the first
  playlist whether any segment will open on one.
- **The open-segment cap drops video.** A segment no random-access point
  closes is closed at 60 s or 48 MiB and the source's video dropped until
  its next random-access point (see [A segment no random-access point
  closes](#a-segment-no-random-access-point-closes)). A source whose
  random-access points are further apart than that — a camera at 4 fps or
  less with 250-frame GOPs, a "smart codec" stretching its GOP over a still
  scene, or more than 48 MiB between random-access points (about 40 Mb/s at
  10 s GOPs) — loses video from the cap to its next one in every GOP, behind
  an `#EXT-X-DISCONTINUITY` each time (a player that handles frequent
  discontinuities badly stutters), where it used to publish every picture,
  in segments a bilbycast-relay origin refused past 64 MiB. A
  source with none after its first (an intra-refresh encoder caught at its
  one IDR) publishes that segment and nothing after it, and needs
  `video_encode`. A segment the cap closes raises `#EXT-X-TARGETDURATION` to
  its length, 60 s or a little more, and the tag never comes down for the
  life of the output (RFC 8216), so a player joining sits up to three times
  that behind live (`HOLD-BACK` on a low-latency output); a long GOP does the
  same at its own length. DASH signals no gap
  (see [DASH manifest](#dash-manifest)). A random-access point that steps
  back after the gap, within 3 s of the closed segment's last picture (a
  source looping back), opens the next segment at its own time, behind the
  end of the one published, the tag between them. An input switch to a
  source with no random-access point holds the old source's segment open,
  unpublished, though it no longer grows, until the cap closes it 60 s from
  its start, its last picture held over the rest of the minute, and
  publishes nothing of the new source until its first random-access point. Both are reported, as Warning
  `cmaf_no_random_access` with `segment_open: true` after max(10 s, three
  segments) (see [Random-access points](#random-access-points)).
- **A seam costs one source's pictures in the overlap.** Where a
  random-access point steps back (see [Decode order](#decode-order)),
  passthrough drops the outgoing source's pictures from the point on, up to
  the step (under a second), and any more left under a quarter of a frame
  before the point, and where that would reach media already published,
  the new source's video until a random-access point past it — up to a GOP,
  the outgoing source's last picture held meanwhile. A source that sends no
  random-access point past it (an intra-refresh encoder restarted behind the
  picture published, whose only IDR is the one the seam drops) is joined at
  its first H.264 gradual-refresh recovery point past it, or, failing one,
  at the first picture past it once max(10 s, 3 × `segment_duration_secs`)
  of its decode time has run, its pictures possibly wrong until the source
  refreshes them; one whose parameter sets changed at the dropped point
  publishes no video until a random-access point, as after an [input
  switch](#after-an-input-switch). The
  low-latency path sends each part as it comes, so the overlap reaches a
  part already sent whenever the step is longer than what has queued since
  the last part, and a seam there usually costs that wait. On a B-picture
  source the trim, a decode-order tail, can also take a picture presenting
  before the point, which a player shows as the picture before it held a
  frame longer. A `video_encode` rendition resolves the overlap the other
  way — the outgoing source up to its newest picture, the new source from
  past it — so a DVR session's passthrough main and all-intra proxy show
  different pictures across a seam's overlap, on one timeline. A clip export
  across a seam drops the pictures stepping back as the re-encode does. The
  audio does not follow passthrough's video there: the new source's audio
  wins only after a stream discontinuity (see [At an input switch the new
  source's audio wins](#at-an-input-switch-the-new-sources-audio-wins)), so
  at a seam with none — a splice or loop stepping back — the outgoing
  source's audio plays on over the overlap and the new source's audio
  behind it is dropped: for up to the step, under a second, the outgoing
  source's sound goes out under the new source's pictures.
- **A source with several SPS: `avcC` and `@codecs` read the lowest-id
  one.** The `avcC` profile, compatibility and level bytes and the DASH
  `@codecs` string are read from the lowest-id SPS — for `avcC`, what FFmpeg
  does. The `hvcC` header describes every SPS and VPS as ISO/IEC 14496-15
  asks (see [Every parameter set, by id](#every-parameter-set-by-id)). The
  HEVC `@codecs` string is still read from the raw SPS bytes at the offsets
  the `hvcC` header used before edge#211, so the two can disagree: 770_H's
  MPD says `hvc1.1.2200000.L0` where its `hvcC` says Main 10, level 123.
  Every SPS is in the record, and the decoder configures itself from the one
  each picture names.
- **The RTSP input carries no DTS.** It muxes each camera frame with DTS =
  PTS (RTP carries presentation times only), so a camera that codes B-frames
  arrives with its pictures' decode order lost and a passthrough CMAF output
  of it does not decode in order. Most IP cameras code none. `video_encode`
  (B-frames pinned off) is the workaround. CMAF passthrough of a TS source
  with B-frames is not affected: see *Decode order* below.
- **`EXT-X-PART` rows are emitted after their own segment's `#EXTINF`.**
  RFC 8216bis §4.4.4.9 places a segment's partial-segment rows *before*
  its `#EXTINF`; trailing parts belong to the next, not-yet-complete
  segment. `build_hls_playlist` hangs the open segment's parts off the
  last entry, which is that segment's own row, so they land after it. A
  conforming player therefore attributes them to the following media
  sequence number, which breaks `_HLS_msn` / `_HLS_part` blocking-reload
  addressing, and reads the open segment as complete and fetchable while
  its chunked PUT is still running. Pre-dates the flow-clock work and is
  not fixed by it. Fixing it means restructuring how parts attach to
  entries, and wants a `mediastreamvalidator` run to confirm.
- **`EXT-X-PART:DURATION` is the nominal chunk target, not the chunk's
  real span.** `take_pending_chunk` takes samples spanning *at least*
  `chunk_duration_90k`, so the advertised figure under-claims. The
  direction is safe — it is what lets the in-progress row's floor never
  advertise media the origin does not hold — but the parts do not sum to
  the segment's `#EXTINF` when it lands. (The object does: the samples the
  chunker had not taken when the IDR cut the segment are written as its
  final chunk at the close. They used to be dropped — `push()` snapshots
  them into the completed segment, which the low-latency path never read
  — so every segment's object stopped up to one chunk short of its row,
  25 % of each at the default 2 s / 500 ms, a hole MSE gap-jumped or
  stalled on every segment.)

- **A switch with no PMT version change keeps the old source's audio.**
  The rule [above](#at-an-input-switch-the-new-sources-audio-wins) is armed
  by the demuxer's stream discontinuity, which comes from the PMT version
  bump `TsContinuityFixer` makes on a switch. A switch the output sees no
  bump for — to an input whose PSI the fixer has not cached, or a PID-bus
  Take that keeps the assembled PMT's version — leaves the new source's audio
  behind what is buffered dropped as a step back, as it was before. At a
  switch the output does see, the demuxer's clean cut (see [After an input
  switch](#after-an-input-switch)) drops the PES each source had under way —
  the old one's unless provably whole, the new one's up to its first PES
  start — so up to one PES of the new source's audio head is still lost,
  though no longer joined to the old source's or stamped with its time.

- The 32-byte slice-header conservative estimate for CENC subsample
  splitting is safe but leaves ~32 more bytes clear than a bit-accurate
  parser would. If the operator needs maximum encryption coverage,
  parse the slice header precisely and shrink the clear prefix.
- Only single-rendition outputs are supported today. Multi-bitrate ABR
  is produced by running multiple CMAF outputs and merging at the
  CDN / origin (standard workflow).
- **The track list is fixed at the first `init.mp4`.** A browser builds
  its decoders from that file once, so a track cannot be added later:
  declaring an audio track no fragment fills stalls MSE *silently*
  (decoders initialise, nothing ever arrives, nothing errors), and
  sending audio the init never declared fails the same quiet way. The
  first init therefore waits up to 3 s for an audio track to appear
  before committing to video-only; a source whose audio starts after
  that is carried as video-only for the life of the flow, with a
  warning, and needs a flow restart to pick it up.
- **Encrypted (CENC) outputs are video-only.** `encrypt_audio_sample`
  exists but is unwired, and shipping the audio track in the clear
  under an init that declares the output encrypted would be worse than
  omitting it. The decision is taken before "does this source have
  audio", so an encrypted output never declares a track it cannot fill.
- **LL-CMAF outputs are video-only.** A chunk is built by
  `build_segment_chunk`, which writes one `traf` for the video track,
  so `low_latency: true` publishes a video-only `init.mp4` whatever the
  source carries. LL-CMAF also does **not** apply `encryption`, so the two
  are now **refused together at validation** rather than starting an output
  whose chunks go out in the clear while every surface says it is encrypted
  (bilbycast-edge#135).
- **A re-anchor of the media timeline is signalled on HLS only.** DASH players
  of the same output are told nothing — see [A re-anchor reaches HLS only, not
  DASH](#a-re-anchor-reaches-hls-only-not-dash) for why the fix is a new
  `Period` rather than a moved `availabilityStartTime`, and why it is blocked on
  DASH segment addressing. Tracked as
  [bilbycast-edge#144](https://github.com/Bilbycast/bilbycast-edge/issues/144).
- **The low-latency in-progress row carries an `#EXTINF` at all.** RFC 8216's
  model for a segment still being written is that it has no `#EXTINF` until it
  is complete and is advertised by its `#EXT-X-PART` rows alone. This
  implementation emits the row early because that is what makes its part rows
  reachable — `build_hls_playlist` hangs them off the last entry — so the row's
  duration is a floor rather than a guess: the greater of the configured target
  and what the parts already published account for, never more. It is rewritten
  with the segment's real length the moment it closes.
- No live-to-VOD archival — the rolling playlist caps at `max_segments`
  (or the count derived from `dvr_window_secs`, up to 21 600) and old
  `.m4s` files are not deleted on the ingest side. Operators
  must configure CDN / object-store retention externally.
- **`#EXT-X-DISCONTINUITY` covers the clock and the parameter sets, not the
  codec family.** It is emitted when the flow clock re-anchors — a source
  restart, a PTS discontinuity, or a source clock too far out for the epoch
  to slew after (see [A re-anchor is declared, not
  absorbed](#a-re-anchor-is-declared-not-absorbed)) — and on the first row of
  a new init generation (see [Init generations](#init-generations)). A source
  *format* change mid-stream is a different break and neither rescues it: the
  init has declared the sample entry, so an input switch between H.264 and
  HEVC produces a segment sequence the player cannot decode whatever the
  playlist says. Input-switch flows should still restart the CMAF output when
  the source codec family changes, and an audio configuration change is not
  followed at all.
