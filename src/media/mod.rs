// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Media-library storage for the file-backed media-player input.
//!
//! The library is a flat directory on the edge's local disk holding the
//! `.ts` / `.mp4` / image assets that a `MediaPlayer` input plays back.
//! Files arrive over the WS upload command from the manager (chunked, 1
//! MiB per chunk to stay under the 5 MiB WS payload cap). Filenames are
//! sanitised to a strict ASCII subset so cross-platform pickers and
//! shells never have to escape anything.
//!
//! # Invariants
//!
//! * Final files live as `<media_dir>/<name>` with mode `0644`.
//! * In-progress uploads stage under `<media_dir>/.tmp/<name>.<session_id>`
//!   and atomically `rename(2)` into place on the final chunk. Any partial
//!   stagings older than the configured TTL are reaped on next list.
//! * Per-file size is capped at `MAX_FILE_BYTES` (default 4 GiB) and total
//!   library footprint at `MAX_TOTAL_BYTES` (default 16 GiB) — the upload
//!   handler refuses chunks that would breach either cap.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::Mutex;

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};

pub mod manifest;
pub mod probe;
// `AssetManifest` is the one manifest type referenced from `MediaLibrary`
// method signatures below; the rest of the manifest API (kinds, probe state,
// error codes) is reached through the `manifest::` path.
pub use manifest::AssetManifest;
pub use probe::{MediaAudioStreamInfo, MediaVideoStreamInfo};

/// Hard ceiling per individual asset (4 GiB).
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Soft ceiling for the entire library footprint (16 GiB). The upload
/// handler refuses new chunks once any pending upload would push the sum
/// past this. Operators with bigger needs should mount a dedicated
/// volume and override `BILBYCAST_MEDIA_DIR`.
pub const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Reap partial uploads idle for longer than this. Keeps the staging
/// directory tidy without surprising operators mid-upload over a flaky
/// link.
pub const STAGING_TTL: Duration = Duration::from_secs(60 * 60);

/// Public summary entry for a single library file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaFileInfo {
    pub name: String,
    pub size_bytes: u64,
    /// File mtime in seconds since the Unix epoch. Suitable for the
    /// browser's library list; not authoritative for replay decisions.
    pub modified_unix: u64,
}

/// Maximum bytes read from the head of a media file when scanning for
/// programs. 512 KiB covers ≥ one full PSI cycle on every common mux rate
/// up to ~50 Mbps and keeps the WS round-trip under a few ms on typical
/// disk hardware.
pub const SCAN_PROBE_BYTES: usize = 512 * 1024;
/// Bytes read from the tail of the file to anchor the PCR-delta bitrate
/// estimate. 64 KiB is plenty to land at least one PCR-bearing packet
/// even on sparse-PCR audio-only programs.
pub const TAIL_PROBE_BYTES: usize = 64 * 1024;
const TS_PACKET_SIZE_U64: u64 = crate::engine::ts_parse::TS_PACKET_SIZE as u64;

/// One program inside a media-library MPEG-TS file. Surfaced to the
/// manager UI so the operator can pick from a real list rather than
/// guessing program numbers, and see at a glance what codecs / resolution
/// each program carries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaProgramInfo {
    /// Program number from the PAT. Always `> 0` for real programs (0 is
    /// the NIT, which we filter out).
    pub program_number: u16,
    /// PMT PID for this program. Useful diagnostic; the UI displays it
    /// alongside the program number.
    pub pmt_pid: u16,
    /// PCR PID from the PMT. `None` when no PMT was found in the probe
    /// window or the PMT signalled `0x1FFF` (no PCR).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcr_pid: Option<u16>,
    /// Video elementary streams declared by the PMT, in PMT order. Empty
    /// when no PMT was found in the probe window or the program is
    /// audio-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video_streams: Vec<MediaVideoStreamInfo>,
    /// Audio elementary streams declared by the PMT, in PMT order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_streams: Vec<MediaAudioStreamInfo>,
    /// Estimated average bitrate of this whole program in bits/sec — the
    /// summed share of its video + audio + PCR PIDs in the head probe
    /// window times the whole-mux rate. `None` when no whole-mux rate was
    /// derivable. Filled by [`MediaLibrary::scan_programs`], not the
    /// synchronous PAT/PMT walk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
}

/// Result of [`MediaLibrary::scan_programs`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaScanResult {
    /// `true` if the probe window contained a PAT (i.e. the file looks
    /// like MPEG-TS). MP4 / MOV / images and corrupted TS files come
    /// back `false`.
    pub is_ts: bool,
    /// Programs found in the PAT, sorted by program number ascending.
    /// May be empty (with `is_ts: true`) for TS files whose PAT carries
    /// only NIT entries — pathological but possible.
    pub programs: Vec<MediaProgramInfo>,
    /// `true` if the file does not exist in the library. The manager UI
    /// handles this gracefully (rather than the WS round-trip 500-ing on
    /// a stale picker selection).
    #[serde(default, skip_serializing_if = "is_false")]
    pub not_found: bool,
    /// File size in bytes, for UI display alongside bitrate / duration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size_bytes: Option<u64>,
    /// Estimated whole-file average bitrate in bits/sec, derived from the
    /// PCR delta between the first PCR observed in the head and the last
    /// PCR observed in the tail. `None` when no PCR was observable in
    /// either window or the file is too short to span two PCR samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
    /// Estimated playable duration in milliseconds, from the same PCR
    /// delta. Useful for the picker UI to render a `mm:ss` hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// On-wire TS packet stride in bytes when `is_ts` — 188 (canonical
    /// MPEG-TS), 192 (M2TS / AVCHD / Blu-ray BDAV, 4-byte arrival-timestamp
    /// prefix), or 204 (DVB Reed-Solomon parity-suffixed capture). `None`
    /// for non-TS files. Lets the manager UI label the container precisely
    /// (MPEG-TS / M2TS / DVB-TS) in the media-info panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts_packet_bytes: Option<u16>,
}

#[inline]
fn is_false(b: &bool) -> bool { !*b }

/// Detect the on-disk packet stride of a TS-shaped buffer. Returns
/// `(stride, start_offset)` if a confirmed sync pattern is found, else
/// `None`. Auto-detects 188 (canonical MPEG-TS), 192 (M2TS / AVCHD /
/// Blu-ray BDAV — 4-byte timestamp per packet), or 204 (DVB
/// Reed-Solomon parity-suffixed broadcast capture).
pub(crate) fn detect_ts_stride(buf: &[u8]) -> Option<(usize, usize)> {
    use crate::engine::ts_parse::{TS_PACKET_SIZE, TS_SYNC_BYTE};
    if let Some(confirmed) = detect_ts_stride_confirmed(buf) {
        return Some(confirmed);
    }

    // Tail-of-buffer fallback: too few packets to confirm a run (tiny files).
    // A single confirmed sync byte counts, canonical 188 only.
    //
    // This branch is deliberately permissive so the manager's program picker
    // still walks a truncated or very short capture. It is NOT evidence that a
    // file *is* a transport stream — one incidental 0x47 anywhere in the probe
    // window satisfies it, which on a 512 KiB head is essentially every binary
    // file. Anything that classifies a file (rather than merely walking one
    // already known to be TS) must call [`detect_ts_stride_confirmed`].
    if buf.len() >= TS_PACKET_SIZE {
        for s in 0..=buf.len() - TS_PACKET_SIZE {
            if buf[s] == TS_SYNC_BYTE {
                return Some((TS_PACKET_SIZE, s));
            }
        }
    }
    None
}

/// Like [`detect_ts_stride`], but returns **only** a run-length-confirmed
/// stride — never the single-sync-byte tail fallback.
///
/// Use this wherever the answer decides *what a file is*. The lenient
/// fallback in `detect_ts_stride` exists so the program picker can still walk
/// a truncated capture; as a classifier it says yes to any file containing one
/// 0x47 byte, which is `G` in ASCII and appears in essentially every binary of
/// non-trivial size.
pub(crate) fn detect_ts_stride_confirmed(buf: &[u8]) -> Option<(usize, usize)> {
    use crate::engine::ts_parse::{TS_PACKET_SIZE, TS_SYNC_BYTE};
    const STRIDE_CANDIDATES: [usize; 3] = [TS_PACKET_SIZE, 192, 204];
    // A two-byte "sync, then sync `stride` bytes later" match is NOT a
    // reliable stride confirmation: 0x47 occurs at ~1/256 density in
    // compressed payload / M2TS timestamp prefixes / DVB Reed-Solomon parity,
    // so on the real 512 KiB probe window an *incidental* 188-apart 0x47 pair
    // is essentially guaranteed and would let the canonical 188 candidate win
    // before 192 (M2TS) / 204 (DVB) are even tried — mis-labelling the
    // container AND mis-walking the file from a bogus off-grid offset.
    //
    // Instead, confirm each candidate by the length of the unbroken run of
    // sync bytes it produces (`start, start+stride, start+2·stride, …`). A
    // genuine capture yields a run spanning the whole window; an incidental
    // coincidence almost never extends past two or three. We keep the
    // (stride, start) with the LONGEST run of at least `MIN_RUN` packets, so
    // the smallest stride no longer gets to short-circuit the search. 188 is
    // listed first only so it wins a genuine tie.
    const MIN_RUN: usize = 5;
    // A well-formed capture's first sync lands within the first packet or two
    // even allowing for a partial leading packet or the 4-byte M2TS prefix, so
    // bound where a run may BEGIN (the run itself still walks to end-of-buffer
    // via `sync_run_len`). Keeps the start scan cheap on the 512 KiB head and
    // shrinks the incidental-match surface.
    let start_limit = buf.len().min(16 * 1024);

    let mut best: Option<(usize, usize, usize)> = None; // (run_len, stride, start)
    for &stride in &STRIDE_CANDIDATES {
        let mut start = 0usize;
        while start < start_limit && start + stride < buf.len() {
            if buf[start] == TS_SYNC_BYTE && buf[start + stride] == TS_SYNC_BYTE {
                let run = sync_run_len(buf, stride, start);
                if run >= MIN_RUN && best.is_none_or(|(best_run, _, _)| run > best_run) {
                    best = Some((run, stride, start));
                }
            }
            start += 1;
        }
    }
    best.map(|(_, stride, start)| (stride, start))
}

/// Length, in packets, of the unbroken run of TS sync bytes at
/// `start, start+stride, start+2·stride, …`. Used by [`detect_ts_stride`] to
/// confirm a candidate stride: a genuine capture's run spans the probe
/// window, while an incidental 0x47 coincidence dies after a packet or two.
fn sync_run_len(buf: &[u8], stride: usize, start: usize) -> usize {
    use crate::engine::ts_parse::TS_SYNC_BYTE;
    let mut run = 0usize;
    let mut off = start;
    while off < buf.len() && buf[off] == TS_SYNC_BYTE {
        run += 1;
        off += stride;
    }
    run
}

/// Walk a TS-shaped byte buffer and return the first PAT's program list,
/// each program enriched with its PMT-derived video / audio stream tables
/// and (where the SPS / sequence-header lands inside the probe window)
/// the first video stream's coded dimensions. Pure function for
/// unit-testability — the async wrapper just reads the first chunk of
/// bytes and hands them in. Bitrate / duration are filled in by the async
/// wrapper after a separate tail read.
pub fn scan_programs_in_buf(buf: &[u8]) -> MediaScanResult {
    use crate::engine::ts_parse::{TS_PACKET_SIZE, TS_SYNC_BYTE, ts_pid, ts_pusi};

    let (stride, start) = match detect_ts_stride(buf) {
        Some(d) => d,
        None => {
            return MediaScanResult {
                is_ts: false,
                programs: Vec::new(),
                not_found: false,
                file_size_bytes: None,
                bitrate_bps: None,
                duration_ms: None,
                ts_packet_bytes: None,
            };
        }
    };

    let mut programs_raw: Vec<(u16, u16)> = Vec::new();
    let mut offset = start;
    while offset + TS_PACKET_SIZE <= buf.len() {
        let pkt = &buf[offset..offset + TS_PACKET_SIZE];
        offset += stride;
        if pkt[0] != TS_SYNC_BYTE {
            continue;
        }
        if ts_pid(pkt) != 0 {
            continue;
        }
        // The PAT in force: one announcing the next
        // (`current_next_indicator` 0) is not. (`scan_pmt_in_buf` reads the
        // PMT in force alike.)
        if !ts_pusi(pkt) {
            continue;
        }
        let Some(entries) = crate::engine::ts_parse::pat_programs_in_force(pkt) else {
            continue;
        };
        programs_raw = entries
            .into_iter()
            .filter(|(num, _)| *num != 0)
            .collect();
        break;
    }

    if programs_raw.is_empty() {
        return MediaScanResult {
            is_ts: true,
            programs: Vec::new(),
            not_found: false,
            file_size_bytes: None,
            bitrate_bps: None,
            duration_ms: None,
            ts_packet_bytes: Some(stride as u16),
        };
    }

    let mut programs: Vec<MediaProgramInfo> = programs_raw
        .into_iter()
        .map(|(num, pmt_pid)| {
            let mut pmt = probe::scan_pmt_in_buf(buf, stride, start, pmt_pid);
            for v in &mut pmt.video_streams {
                if let Some((w, h)) = probe::extract_video_dims(
                    buf,
                    stride,
                    start,
                    v.pid,
                    v.stream_type,
                ) {
                    v.width = Some(w);
                    v.height = Some(h);
                }
            }
            MediaProgramInfo {
                program_number: num,
                pmt_pid,
                pcr_pid: pmt.pcr_pid,
                video_streams: pmt.video_streams,
                audio_streams: pmt.audio_streams,
                bitrate_bps: None,
            }
        })
        .collect();
    programs.sort_by_key(|p| p.program_number);

    MediaScanResult {
        is_ts: true,
        programs,
        not_found: false,
        file_size_bytes: None,
        bitrate_bps: None,
        duration_ms: None,
        ts_packet_bytes: Some(stride as u16),
    }
}

/// Distribute a whole-mux average bitrate across each program and its
/// elementary streams by each PID's share of the TS packets counted in
/// the head probe window. Mutates `programs` in place — sets each
/// stream's `bitrate_bps` and each program's `bitrate_bps` (the summed
/// share of its owned video + audio + PCR PIDs).
///
/// Each PID is attributed to at most ONE program — the first (in
/// program_number order) that references it owns its bandwidth. A PID
/// shared across PMTs (a common PCR PID, or a simulcast ES carried once on
/// the wire) would otherwise be counted for every referencing program and
/// push the per-program rates above the mux. With single ownership — plus
/// stuffing (null PID 0x1FFF) / PSI attributed to no program — the
/// per-program rates sum to at most the mux rate. A reference to an
/// already-owned PID reports `None` (the bandwidth shows under its owner).
///
/// The split is an ESTIMATE sampled from the head window only: for VBR
/// content, or a file whose head isn't representative (a slate / ad break
/// at the top), a program's share can drift from its file-wide average.
fn assign_stream_bitrates(
    programs: &mut [MediaProgramInfo],
    counts: &std::collections::HashMap<u16, u64>,
    total_packets: u64,
    mux_bitrate_bps: u64,
) {
    if total_packets == 0 {
        return;
    }
    let bps_per_packet = mux_bitrate_bps as f64 / total_packets as f64;
    let to_bps = |pkts: u64| -> u64 { (pkts as f64 * bps_per_packet) as u64 };
    // PIDs already attributed to an earlier program. `programs` arrives
    // sorted by program_number, so the lowest-numbered program owns a
    // PID shared across PMTs.
    let mut claimed: std::collections::HashSet<u16> = std::collections::HashSet::new();
    for prog in programs.iter_mut() {
        let mut prog_packets = 0u64;
        for v in &mut prog.video_streams {
            v.bitrate_bps = if claimed.insert(v.pid) {
                let pkts = counts.get(&v.pid).copied();
                prog_packets += pkts.unwrap_or(0);
                pkts.map(to_bps)
            } else {
                None
            };
        }
        for a in &mut prog.audio_streams {
            a.bitrate_bps = if claimed.insert(a.pid) {
                let pkts = counts.get(&a.pid).copied();
                prog_packets += pkts.unwrap_or(0);
                pkts.map(to_bps)
            } else {
                None
            };
        }
        if let Some(pcr) = prog.pcr_pid {
            // A dedicated PCR-only PID carries packets too; count it once.
            if claimed.insert(pcr) {
                prog_packets += counts.get(&pcr).copied().unwrap_or(0);
            }
        }
        prog.bitrate_bps = if prog_packets > 0 {
            Some(to_bps(prog_packets))
        } else {
            None
        };
    }
}

/// Resolve the configured media directory. Mirrors
/// [`crate::engine::input_media_player::media_dir`] but lives here too so
/// the upload / list / delete API layer doesn't depend on the engine
/// module's call surface.
pub fn media_dir() -> PathBuf {
    if let Ok(p) = std::env::var("BILBYCAST_MEDIA_DIR") {
        return PathBuf::from(p);
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        return PathBuf::from(xdg).join("bilbycast").join("media");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".bilbycast").join("media");
    }
    PathBuf::from("./media")
}

fn staging_dir() -> PathBuf {
    media_dir().join(".tmp")
}

/// In-memory upload session bookkeeping, keyed by sanitised filename.
/// Holds the staging file path, declared chunk count + total bytes, and a
/// running `bytes_received` counter. Lives behind a `Mutex` because the
/// final-chunk rename must observe a consistent view. The session is
/// wrapped in `Arc` so callers can clone the handle out of the DashMap
/// and release the shard lock *before* awaiting on the inner mutex —
/// holding a `RefMut` across the inner `lock().await` and then calling
/// `self.sessions.remove(name)` on the same shard is a self-deadlock
/// (write-lock acquired twice on a non-reentrant `RwLock`).
pub struct MediaLibrary {
    sessions: DashMap<String, Arc<Mutex<UploadSession>>>,
}

struct UploadSession {
    staging_path: PathBuf,
    next_chunk: u32,
    total_chunks: u32,
    total_bytes: u64,
    bytes_received: u64,
    last_touch: SystemTime,
}

impl MediaLibrary {
    pub fn new() -> Self {
        Self {
            sessions: DashMap::new(),
        }
    }

    /// Ensure the media directory and `.tmp` staging directory exist.
    /// Called once on boot from the WS handler hook so a fresh edge can
    /// accept uploads without the operator pre-mkdir-ing anything.
    pub fn ensure_dirs() -> Result<()> {
        let dir = media_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| anyhow!("create media dir {}: {e}", dir.display()))?;
        let stg = staging_dir();
        std::fs::create_dir_all(&stg)
            .map_err(|e| anyhow!("create staging dir {}: {e}", stg.display()))?;
        Ok(())
    }

    /// Enumerate the library, sorted by filename. Reaps stale staging
    /// files as a side effect so operators see a clean list after a
    /// failed upload.
    pub async fn list() -> Result<Vec<MediaFileInfo>> {
        Self::ensure_dirs()?;
        Self::reap_stale_staging().await;
        let dir = media_dir();
        let mut entries: Vec<MediaFileInfo> = Vec::new();
        let mut rd = tokio::fs::read_dir(&dir)
            .await
            .map_err(|e| anyhow!("read_dir {}: {e}", dir.display()))?;
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| anyhow!("read_dir entry: {e}"))?
        {
            let name = match entry.file_name().into_string() {
                Ok(n) => n,
                Err(_) => continue,
            };
            if name.starts_with('.') {
                continue;
            }
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            if !meta.is_file() {
                continue;
            }
            let modified_unix = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            entries.push(MediaFileInfo {
                name,
                size_bytes: meta.len(),
                modified_unix,
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    /// Total bytes of finalised library files. Used by the upload handler
    /// to enforce [`MAX_TOTAL_BYTES`] before accepting a new chunk.
    pub async fn total_bytes() -> Result<u64> {
        let files = Self::list().await?;
        Ok(files.iter().map(|f| f.size_bytes).sum())
    }

    /// Probe an MPEG-TS file's PAT and return its programs.
    ///
    /// Reads up to [`SCAN_PROBE_BYTES`] from the head of the file (enough for
    /// any well-formed mux to land its first PAT — typical PSI cadence is
    /// every 100 ms; 512 KiB at 50 Mbps is ~80 ms of stream so we cover one
    /// full PSI cycle even on dense-program multiplexes). Files that don't
    /// look like MPEG-TS (no sync byte, or no PAT in the probe window) come
    /// back as `is_ts: false` with an empty program list — the manager UI
    /// uses that to hide the program-picker for non-TS sources (MP4 etc).
    ///
    /// Single-program files also come back as `is_ts: true` with a one-entry
    /// list; the UI can still offer "All programs" (the whole-file passthrough)
    /// or the single program (which down-selects identically when the file
    /// has only one).
    pub async fn scan_programs(name: &str) -> Result<MediaScanResult> {
        crate::config::validation::validate_media_filename(name, "scan_media")?;
        let path = media_dir().join(name);
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(MediaScanResult {
                    is_ts: false,
                    programs: Vec::new(),
                    not_found: true,
                    file_size_bytes: None,
                    bitrate_bps: None,
                    duration_ms: None,
                    ts_packet_bytes: None,
                });
            }
            Err(e) => return Err(anyhow!("open {}: {e}", path.display())),
        };
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        let file_size = file
            .metadata()
            .await
            .map(|m| m.len())
            .map_err(|e| anyhow!("metadata {}: {e}", path.display()))?;

        let mut head = vec![0u8; SCAN_PROBE_BYTES];
        let n = file
            .read(&mut head)
            .await
            .map_err(|e| anyhow!("read head {}: {e}", path.display()))?;
        head.truncate(n);

        let mut result = scan_programs_in_buf(&head);
        result.file_size_bytes = Some(file_size);

        // Stride detection is reused for both the PCR probe below and the
        // per-PID packet tally that splits the mux bitrate per program.
        let head_stride = detect_ts_stride(&head);

        // Bitrate / duration estimate via PCR delta. Pick the first
        // program's PCR PID — for an MPTS every program shares the wire
        // clock, so any one is fine. Skip cleanly when no PCR is
        // observable in the head window or the file is too short to span
        // a useful tail probe.
        let pcr_pid = result
            .programs
            .iter()
            .find_map(|p| p.pcr_pid);
        if let Some(pcr_pid) = pcr_pid
            && let Some((stride, start)) = head_stride {
                let first_pcr = probe::find_first_pcr(&head, stride, start, pcr_pid);
                if let Some(first_pcr) = first_pcr {
                    let tail_window = TAIL_PROBE_BYTES.min(file_size as usize) as u64;
                    if file_size > tail_window && tail_window >= TS_PACKET_SIZE_U64 {
                        let tail_offset = file_size - tail_window;
                        if file
                            .seek(std::io::SeekFrom::Start(tail_offset))
                            .await
                            .is_ok()
                        {
                            let mut tail = vec![0u8; tail_window as usize];
                            if let Ok(tn) = file.read(&mut tail).await {
                                tail.truncate(tn);
                                if let Some((tail_stride, tail_start)) =
                                    detect_ts_stride(&tail)
                                    && let Some(last_pcr) = probe::find_last_pcr(
                                        &tail,
                                        tail_stride,
                                        tail_start,
                                        pcr_pid,
                                    ) {
                                        // PCR is 27 MHz. Handle the rare
                                        // wallclock wrap by ignoring
                                        // negative deltas.
                                        if last_pcr > first_pcr {
                                            let delta_27mhz = last_pcr - first_pcr;
                                            let duration_secs =
                                                delta_27mhz as f64 / 27_000_000.0;
                                            if duration_secs > 0.05 {
                                                result.duration_ms =
                                                    Some((duration_secs * 1000.0) as u64);
                                                result.bitrate_bps = Some(
                                                    (file_size as f64 * 8.0
                                                        / duration_secs)
                                                        as u64,
                                                );
                                            }
                                        }
                                    }
                            }
                        }
                    }
                }
            }

        // Per-program / per-stream bitrate split. Only meaningful once a
        // whole-mux rate is known; each PID gets its share of the counted
        // head-window packets. Estimate — sampled from the head window only.
        if let (Some(mux_bps), Some((stride, start))) = (result.bitrate_bps, head_stride) {
            let (counts, total) = probe::count_packets_per_pid(&head, stride, start);
            assign_stream_bitrates(&mut result.programs, &counts, total, mux_bps);
        }

        Ok(result)
    }

    /// Return the asset manifest for `name`, using the cached sidecar when it
    /// is still fresh and re-probing otherwise (plan §6.3). This is the
    /// read-path the manager's detected-kind badge is driven from; it is
    /// cheap on the common cache-hit path (one `stat` + one small JSON read)
    /// and only pays the full probe cost when the file is new or changed.
    ///
    /// Returns `Ok(None)` only when the file does not exist in the library —
    /// an unsupported or unreadable file still yields a manifest (with
    /// `probe_state` set accordingly) so the caller can render an actionable
    /// state rather than nothing.
    pub async fn manifest(name: &str) -> Result<Option<AssetManifest>> {
        crate::config::validation::validate_media_filename(name, "manifest")?;
        let path = media_dir().join(name);
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(anyhow!("metadata {}: {e}", path.display())),
        };
        if !meta.is_file() {
            return Ok(None);
        }
        let size = meta.len();
        let mtime_ms = manifest::mtime_unix_ms(&meta);

        // Cache hit: a fresh sidecar for this exact size+mtime.
        let name_owned = name.to_string();
        if let Some(cached) = tokio::task::spawn_blocking({
            let n = name_owned.clone();
            move || manifest::load_sidecar(&n)
        })
        .await
        .map_err(|e| anyhow!("manifest cache load join: {e}"))?
            && cached.is_fresh_for(size, mtime_ms) {
                return Ok(Some(cached));
            }

        // Miss / stale: probe and persist. Probing is blocking (parses the
        // MP4 moov / image header), so it runs off the async runtime.
        let m = tokio::task::spawn_blocking(move || {
            let m = manifest::probe_asset(&name_owned, &path, size, mtime_ms);
            manifest::store_sidecar(&m);
            m
        })
        .await
        .map_err(|e| anyhow!("manifest probe join: {e}"))?;
        Ok(Some(m))
    }

    /// Force a fresh probe of `name`, replacing any cached sidecar. Used by
    /// the post-upload hook and by an operator `reprobe_media` command. A
    /// missing file is a no-op (`Ok(None)`).
    pub async fn refresh_manifest(name: &str) -> Result<Option<AssetManifest>> {
        crate::config::validation::validate_media_filename(name, "reprobe_media")?;
        let path = media_dir().join(name);
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(anyhow!("metadata {}: {e}", path.display())),
        };
        if !meta.is_file() {
            return Ok(None);
        }
        let size = meta.len();
        let mtime_ms = manifest::mtime_unix_ms(&meta);
        let name_owned = name.to_string();
        let m = tokio::task::spawn_blocking(move || {
            let m = manifest::probe_asset(&name_owned, &path, size, mtime_ms);
            manifest::store_sidecar(&m);
            m
        })
        .await
        .map_err(|e| anyhow!("manifest reprobe join: {e}"))?;
        Ok(Some(m))
    }

    /// Hard-delete a file. Filename validation is the caller's responsibility
    /// (we re-check defence-in-depth here too).
    pub async fn delete(name: &str) -> Result<bool> {
        crate::config::validation::validate_media_filename(name, "delete_media")?;
        let path = media_dir().join(name);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                // Drop the manifest sidecar too so a later same-name upload
                // can't be shadowed by a stale one. Best-effort.
                let n = name.to_string();
                let _ = tokio::task::spawn_blocking(move || manifest::remove_sidecar(&n)).await;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(anyhow!("delete {}: {e}", path.display())),
        }
    }

    /// Apply one base64-encoded chunk of an upload (text-WS `upload_media_chunk`
    /// path). Decodes `data_b64` and delegates to [`Self::apply_chunk_bytes`].
    /// The browser→manager→edge media-upload path is binary end-to-end now (see
    /// [`Self::apply_chunk_raw`]); this base64 entry point is kept for the
    /// legacy text command + unit tests.
    pub async fn apply_chunk(
        &self,
        name: &str,
        chunk_index: u32,
        total_chunks: u32,
        total_bytes: u64,
        data_b64: &str,
    ) -> Result<UploadProgress> {
        // Decode up front so a malformed encode fails fast before any disk work.
        let chunk = BASE64
            .decode(data_b64)
            .map_err(|e| anyhow!("upload_media_chunk: base64 decode failed: {e}"))?;
        self.apply_chunk_bytes(name, chunk_index, total_chunks, total_bytes, chunk)
            .await
    }

    /// Apply one raw (un-encoded) chunk of an upload — the binary media-upload
    /// fast path. The manager forwards the operator's bytes verbatim inside a
    /// `Message::Binary` WS frame (no base64 inflation), so we take `&[u8]`
    /// directly and share the same write/validate/finalize core.
    pub async fn apply_chunk_raw(
        &self,
        name: &str,
        chunk_index: u32,
        total_chunks: u32,
        total_bytes: u64,
        raw: &[u8],
    ) -> Result<UploadProgress> {
        self.apply_chunk_bytes(name, chunk_index, total_chunks, total_bytes, raw.to_vec())
            .await
    }

    /// Shared chunk write/validate/finalize state machine. Returns
    /// `UploadProgress::Complete` when the final chunk renames into place.
    async fn apply_chunk_bytes(
        &self,
        name: &str,
        chunk_index: u32,
        total_chunks: u32,
        total_bytes: u64,
        chunk: Vec<u8>,
    ) -> Result<UploadProgress> {
        crate::config::validation::validate_media_filename(name, "upload_media_chunk")?;
        if total_chunks == 0 {
            bail!("upload_media_chunk: total_chunks must be ≥ 1");
        }
        if chunk_index >= total_chunks {
            bail!(
                "upload_media_chunk: chunk_index {chunk_index} ≥ total_chunks {total_chunks}"
            );
        }
        if total_bytes > MAX_FILE_BYTES {
            bail!(
                "upload_media_chunk: total_bytes {total_bytes} exceeds per-file cap {MAX_FILE_BYTES}"
            );
        }

        Self::ensure_dirs()?;
        Self::reap_stale_staging().await;

        // Library-footprint guard: existing finalised bytes + this upload's
        // declared size must not breach the cap. Counting `total_bytes` (not
        // `bytes_received`) catches the breach on chunk 0 instead of mid-upload.
        let used = Self::total_bytes().await?;
        if used.saturating_add(total_bytes) > MAX_TOTAL_BYTES {
            bail!(
                "upload_media_chunk: library footprint {used} + new file {total_bytes} would exceed cap {MAX_TOTAL_BYTES}"
            );
        }

        // Open or resume the staging session for this filename. Clone the
        // `Arc<Mutex<_>>` handle out of the DashMap and drop the entry
        // immediately so we never hold a shard write lock across the
        // inner `lock().await` or the final-chunk `self.sessions.remove`.
        let staging_path = staging_dir().join(format!("{name}.staging"));
        let session = self
            .sessions
            .entry(name.to_string())
            .or_insert_with(|| {
                Arc::new(Mutex::new(UploadSession {
                    staging_path: staging_path.clone(),
                    next_chunk: 0,
                    total_chunks,
                    total_bytes,
                    bytes_received: 0,
                    last_touch: SystemTime::now(),
                }))
            })
            .clone();

        // tokio::sync::Mutex — the guard *is* Send so it survives the
        // spawn_blocking await below without collapsing the whole future
        // off Send.
        let mut sess = session.lock().await;

        if sess.total_chunks != total_chunks {
            bail!(
                "upload_media_chunk: total_chunks {} differs from session {}",
                total_chunks,
                sess.total_chunks
            );
        }
        if sess.total_bytes != total_bytes {
            bail!(
                "upload_media_chunk: total_bytes {} differs from session {}",
                total_bytes,
                sess.total_bytes
            );
        }
        if chunk_index != sess.next_chunk {
            bail!(
                "upload_media_chunk: out-of-order chunk {chunk_index}, expected {}",
                sess.next_chunk
            );
        }

        let new_total = sess.bytes_received.saturating_add(chunk.len() as u64);
        if new_total > total_bytes {
            bail!(
                "upload_media_chunk: chunk {chunk_index} would push session to {new_total} bytes, exceeding declared total {total_bytes}"
            );
        }

        // Append the chunk on a blocking thread so the tokio reactor stays
        // responsive even on slow disks.
        let staging_path = sess.staging_path.clone();
        let chunk_bytes = chunk.clone();
        let is_first = chunk_index == 0;
        tokio::task::spawn_blocking(move || -> Result<()> {
            use std::fs::OpenOptions;
            use std::io::Write;
            let mut f = OpenOptions::new()
                .create(is_first)
                .append(true)
                .truncate(false)
                .open(&staging_path)
                .map_err(|e| anyhow!("open staging {}: {e}", staging_path.display()))?;
            f.write_all(&chunk_bytes)
                .map_err(|e| anyhow!("write staging {}: {e}", staging_path.display()))?;
            Ok(())
        })
        .await
        .map_err(|e| anyhow!("upload chunk write join: {e}"))??;

        sess.bytes_received = new_total;
        sess.next_chunk = sess.next_chunk.saturating_add(1);
        sess.last_touch = SystemTime::now();

        let final_chunk = chunk_index + 1 == total_chunks;
        if final_chunk {
            if sess.bytes_received != total_bytes {
                let path = sess.staging_path.clone();
                drop(sess);
                self.sessions.remove(name);
                let _ = tokio::fs::remove_file(&path).await;
                bail!(
                    "upload_media_chunk: assembled file is {} bytes, declared {}",
                    new_total, total_bytes
                );
            }
            // Atomic rename onto the final path. We deliberately do NOT
            // fsync before rename — fsync of a multi-hundred-MB staging
            // file can take tens of seconds on consumer SSDs and was
            // pushing the manager's per-chunk ACK timeout past 60 s. A
            // media library is not a durability-critical surface: worst
            // case after a host crash is a partial file the operator
            // re-uploads. The OS flushes in the background regardless.
            let final_path = media_dir().join(name);
            let staging_path = sess.staging_path.clone();
            drop(sess);
            self.sessions.remove(name);
            tokio::task::spawn_blocking(move || -> Result<()> {
                std::fs::rename(&staging_path, &final_path)
                    .map_err(|e| anyhow!("rename {}→{}: {e}", staging_path.display(), final_path.display()))?;
                Ok(())
            })
            .await
            .map_err(|e| anyhow!("upload finalise join: {e}"))??;
            // Kick off a manifest probe for the freshly-landed file. Detached
            // and fire-and-forget: probing parses the MP4 `moov` / image
            // header and must never sit on the upload's final-chunk ACK
            // (plan §6.3 — "return upload success independently from probe
            // success"). A stale sidecar from a prior upload of the same
            // name is superseded because probing keys the manifest on the new
            // size/mtime. Errors are logged inside `refresh_manifest`.
            let probe_name = name.to_string();
            tokio::spawn(async move {
                let _ = Self::refresh_manifest(&probe_name).await;
            });
            return Ok(UploadProgress::Complete {
                bytes_received: total_bytes,
            });
        }

        Ok(UploadProgress::InProgress {
            chunks_received: chunk_index + 1,
            chunks_total: total_chunks,
            bytes_received: new_total,
        })
    }

    /// Best-effort reap of staging files older than [`STAGING_TTL`]. Runs
    /// before every `list()` and `apply_chunk()` so stale partials don't
    /// build up across edge restarts.
    async fn reap_stale_staging() {
        let stg = staging_dir();
        let now = SystemTime::now();
        let mut rd = match tokio::fs::read_dir(&stg).await {
            Ok(rd) => rd,
            Err(_) => return,
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            let modified = meta.modified().ok().unwrap_or(now);
            if now.duration_since(modified).unwrap_or_default() > STAGING_TTL {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
}

impl Default for MediaLibrary {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-chunk progress signal returned from [`MediaLibrary::apply_chunk`].
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UploadProgress {
    /// More chunks expected.
    InProgress {
        chunks_received: u32,
        chunks_total: u32,
        bytes_received: u64,
    },
    /// File assembled and renamed into the library.
    Complete { bytes_received: u64 },
}

/// One process-wide instance shared across the WS command handlers. Used
/// because per-filename upload sessions must persist across multiple WS
/// command messages on the same connection.
static GLOBAL: std::sync::OnceLock<MediaLibrary> = std::sync::OnceLock::new();

pub fn global() -> &'static MediaLibrary {
    GLOBAL.get_or_init(MediaLibrary::new)
}

/// One-shot resolver mirroring [`crate::engine::input_media_player::resolve_media_path`]
/// — kept here so non-engine callers (the upload handler, future REST API) can
/// resolve paths without depending on the engine module.
#[allow(dead_code)]
pub fn resolve_path(name: &str) -> Result<PathBuf> {
    crate::config::validation::validate_media_filename(name, "resolve_media_path")?;
    Ok(media_dir().join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_progress_serialises_with_status_tag() {
        let p = UploadProgress::InProgress {
            chunks_received: 1,
            chunks_total: 4,
            bytes_received: 1024,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"status\":\"in_progress\""));
        assert!(json.contains("\"chunks_received\":1"));
    }

    #[test]
    fn upload_progress_complete_serialises() {
        let p = UploadProgress::Complete {
            bytes_received: 4096,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"status\":\"complete\""));
        assert!(json.contains("\"bytes_received\":4096"));
    }

    /// Build a minimal PAT TS packet for the given (program_number, pmt_pid)
    /// pairs. CRC is left as the buffer fill (`parse_pat_programs` does not
    /// validate the CRC, so we don't need a valid one here).
    fn build_pat_packet(programs: &[(u16, u16)]) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40; // PUSI=1, PID high = 0
        pkt[2] = 0x00; // PID low = 0 (PAT)
        pkt[3] = 0x10; // adaptation_field_control=01, CC=0
        pkt[4] = 0x00; // pointer_field
        let section_start = 5;
        pkt[section_start] = 0x00; // table_id
        let n = programs.len();
        // section_length covers everything after itself: 5 header bytes
        // (ts_id, version/cni, section_number, last_section_number) +
        // 4 × N program entries + 4 bytes CRC.
        let section_length = 5 + 4 * n + 4;
        let section_length_bytes = (section_length as u16) | 0xB000; // syntax=1, '0'=0, reserved=11
        pkt[section_start + 1] = (section_length_bytes >> 8) as u8;
        pkt[section_start + 2] = section_length_bytes as u8;
        // transport_stream_id
        pkt[section_start + 3] = 0x00;
        pkt[section_start + 4] = 0x01;
        // reserved/version/current
        pkt[section_start + 5] = 0xC1;
        // section_number / last_section_number
        pkt[section_start + 6] = 0x00;
        pkt[section_start + 7] = 0x00;
        // program loop
        let mut off = section_start + 8;
        for (num, pid) in programs {
            pkt[off] = (num >> 8) as u8;
            pkt[off + 1] = (*num & 0xFF) as u8;
            pkt[off + 2] = 0xE0 | ((pid >> 8) & 0x1F) as u8;
            pkt[off + 3] = (*pid & 0xFF) as u8;
            off += 4;
        }
        // CRC bytes (4) — left as 0xFF buffer fill; not validated.
        pkt
    }

    #[test]
    fn scan_in_buf_handles_non_ts_bytes() {
        let buf = vec![0x00; 4096];
        let res = scan_programs_in_buf(&buf);
        assert!(!res.is_ts);
        assert!(res.programs.is_empty());
        assert!(!res.not_found);
        assert_eq!(res.ts_packet_bytes, None);
    }

    #[test]
    fn scan_in_buf_finds_spts_program() {
        let pat = build_pat_packet(&[(101, 0x1000)]);
        // Pad with another sync byte at +188 so the resync confirmation passes.
        let mut buf = Vec::with_capacity(188 * 4);
        buf.extend_from_slice(&pat);
        // A null packet (PID 0x1FFF) so the second sync byte is at +188.
        let mut null = [0xFFu8; 188];
        null[0] = 0x47;
        null[1] = 0x1F;
        null[2] = 0xFF;
        null[3] = 0x10;
        buf.extend_from_slice(&null);
        let res = scan_programs_in_buf(&buf);
        assert!(res.is_ts);
        assert_eq!(res.programs.len(), 1);
        assert_eq!(res.programs[0].program_number, 101);
        assert_eq!(res.programs[0].pmt_pid, 0x1000);
        assert_eq!(res.ts_packet_bytes, Some(188));
    }

    #[test]
    fn scan_in_buf_finds_mpts_programs_sorted_no_nit() {
        // Program 0 is the NIT — must be filtered out.
        let pat = build_pat_packet(&[(0, 0x10), (303, 0x1300), (101, 0x1100), (202, 0x1200)]);
        let mut buf = Vec::with_capacity(188 * 4);
        buf.extend_from_slice(&pat);
        let mut null = [0xFFu8; 188];
        null[0] = 0x47;
        null[1] = 0x1F;
        null[2] = 0xFF;
        null[3] = 0x10;
        buf.extend_from_slice(&null);
        let res = scan_programs_in_buf(&buf);
        assert!(res.is_ts);
        let nums: Vec<u16> = res.programs.iter().map(|p| p.program_number).collect();
        assert_eq!(nums, vec![101, 202, 303]);
    }

    /// A PAT announcing the next one (`current_next_indicator` 0) ahead of
    /// the PAT in force is passed over: the file's programs are the ones in
    /// force. The scan used to stop at the first PAT and list the announced
    /// programs.
    #[test]
    fn scan_in_buf_lists_the_programs_in_force() {
        let mut buf = crate::engine::ts_test_fixtures::announced(build_pat_packet(&[(202, 0x1200)])).to_vec();
        buf.extend_from_slice(&build_pat_packet(&[(101, 0x1100)]));
        let res = scan_programs_in_buf(&buf);
        assert!(res.is_ts);
        let found: Vec<(u16, u16)> = res.programs.iter().map(|p| (p.program_number, p.pmt_pid)).collect();
        assert_eq!(found, [(101, 0x1100)]);
    }

    #[test]
    fn scan_in_buf_resyncs_past_leading_garbage() {
        let pat = build_pat_packet(&[(42, 0x1042)]);
        let mut buf = vec![0xCCu8; 137]; // arbitrary non-0x47 prefix
        buf.extend_from_slice(&pat);
        let mut null = [0xFFu8; 188];
        null[0] = 0x47;
        null[1] = 0x1F;
        null[2] = 0xFF;
        null[3] = 0x10;
        buf.extend_from_slice(&null);
        let res = scan_programs_in_buf(&buf);
        assert!(res.is_ts);
        assert_eq!(res.programs.len(), 1);
        assert_eq!(res.programs[0].program_number, 42);
    }

    /// 204-byte DVB capture: every TS packet is suffixed with 16 bytes
    /// of Reed-Solomon parity. The scanner must walk the file at the
    /// 204-byte stride to land on the PAT instead of returning
    /// `is_ts: false`.
    #[test]
    fn scan_in_buf_finds_program_in_204_byte_dvb_capture() {
        let pat = build_pat_packet(&[(23584, 0x1100)]);
        let mut null = [0xFFu8; 188];
        null[0] = 0x47;
        null[1] = 0x1F;
        null[2] = 0xFF;
        null[3] = 0x10;
        // Eight 204-byte DVB packets (each = 188 B TS + 16 B RS parity) so the
        // consecutive-sync run confirms the 204 stride. The PAT leads.
        let mut buf = Vec::with_capacity(204 * 8);
        for i in 0..8u8 {
            if i == 0 {
                buf.extend_from_slice(&pat);
            } else {
                buf.extend_from_slice(&null);
            }
            buf.extend_from_slice(&[0xDEu8; 16]); // synthetic RS parity
        }

        let res = scan_programs_in_buf(&buf);
        assert!(res.is_ts);
        assert_eq!(res.programs.len(), 1);
        assert_eq!(res.programs[0].program_number, 23584);
        assert_eq!(res.programs[0].pmt_pid, 0x1100);
        assert_eq!(res.ts_packet_bytes, Some(204));
    }

    /// 192-byte M2TS / AVCHD: every TS packet is prefixed with 4 bytes
    /// of arrival timestamp. The detector finds sync bytes 192 apart,
    /// and the parser walks the buffer at stride 192 starting at the
    /// first sync byte (offset 4 from file start).
    #[test]
    fn scan_in_buf_finds_program_in_192_byte_m2ts_capture() {
        let pat = build_pat_packet(&[(7, 0x1007)]);
        let mut null = [0xFFu8; 188];
        null[0] = 0x47;
        null[1] = 0x1F;
        null[2] = 0xFF;
        null[3] = 0x10;
        // Eight M2TS packets (each = 4-byte arrival-timestamp prefix + 188-byte
        // TS packet). Stride detection confirms a candidate by its
        // consecutive-sync run length (>= MIN_RUN packets), so the buffer must
        // span several packets. The PAT leads so program detection still works.
        let mut buf = Vec::with_capacity(192 * 8);
        for i in 0..8u8 {
            buf.extend_from_slice(&[0x12, 0x34, 0x56, i]);
            if i == 0 {
                buf.extend_from_slice(&pat);
            } else {
                buf.extend_from_slice(&null);
            }
        }

        let res = scan_programs_in_buf(&buf);
        assert!(res.is_ts);
        assert_eq!(res.programs.len(), 1);
        assert_eq!(res.programs[0].program_number, 7);
        assert_eq!(res.programs[0].pmt_pid, 0x1007);
        assert_eq!(res.ts_packet_bytes, Some(192));
    }

    #[test]
    fn assign_stream_bitrates_splits_mux_by_pid_share() {
        let mut programs = vec![MediaProgramInfo {
            program_number: 1,
            pmt_pid: 0x1000,
            pcr_pid: Some(0x100),
            video_streams: vec![MediaVideoStreamInfo {
                pid: 0x100,
                codec: "H.264/AVC".into(),
                stream_type: 0x1B,
                width: None,
                height: None,
                bitrate_bps: None,
            }],
            audio_streams: vec![MediaAudioStreamInfo {
                pid: 0x101,
                codec: "AAC".into(),
                stream_type: 0x0F,
                language: None,
                bitrate_bps: None,
            }],
            bitrate_bps: None,
        }];
        let mut counts: std::collections::HashMap<u16, u64> = std::collections::HashMap::new();
        counts.insert(0x100, 90); // video PID — 90 packets
        counts.insert(0x101, 10); // audio PID — 10 packets
        counts.insert(0x1FFF, 50); // stuffing — counted in total, unowned
        // total = 150 packets, mux = 15 Mbps → 100 kbps per packet.
        assign_stream_bitrates(&mut programs, &counts, 150, 15_000_000);
        assert_eq!(programs[0].video_streams[0].bitrate_bps, Some(9_000_000));
        assert_eq!(programs[0].audio_streams[0].bitrate_bps, Some(1_000_000));
        // program = video(0x100) + audio(0x101); PCR PID 0x100 dedups against
        // the video PID → 100 packets → 10 Mbps. Stuffing is excluded.
        assert_eq!(programs[0].bitrate_bps, Some(10_000_000));
    }

    #[test]
    fn assign_stream_bitrates_shared_pid_attributed_once() {
        // Two programs share audio PID 0x200 (e.g. a common commentary ES)
        // and each carries its own video. The shared PID must be counted
        // for exactly one program so the per-program rates never sum above
        // the mux.
        let mk_prog = |num: u16, vpid: u16| MediaProgramInfo {
            program_number: num,
            pmt_pid: 0x1000 + num,
            pcr_pid: Some(vpid),
            video_streams: vec![MediaVideoStreamInfo {
                pid: vpid,
                codec: "H.264/AVC".into(),
                stream_type: 0x1B,
                width: None,
                height: None,
                bitrate_bps: None,
            }],
            audio_streams: vec![MediaAudioStreamInfo {
                pid: 0x200,
                codec: "AAC".into(),
                stream_type: 0x0F,
                language: None,
                bitrate_bps: None,
            }],
            bitrate_bps: None,
        };
        let mut programs = vec![mk_prog(1, 0x100), mk_prog(2, 0x110)];
        let mut counts: std::collections::HashMap<u16, u64> = std::collections::HashMap::new();
        counts.insert(0x100, 40); // program 1 video
        counts.insert(0x110, 40); // program 2 video
        counts.insert(0x200, 20); // shared audio
        // total = 100 packets, mux = 10 Mbps → 100 kbps per packet.
        assign_stream_bitrates(&mut programs, &counts, 100, 10_000_000);
        // Program 1 (lower number) owns the shared audio: 40 video + 20 audio.
        assert_eq!(programs[0].bitrate_bps, Some(6_000_000));
        assert_eq!(programs[0].audio_streams[0].bitrate_bps, Some(2_000_000));
        // Program 2 sees the shared audio already claimed → not counted, None.
        assert_eq!(programs[1].bitrate_bps, Some(4_000_000));
        assert_eq!(programs[1].audio_streams[0].bitrate_bps, None);
        // Invariant: per-program rates sum to at most the mux rate.
        let sum = programs[0].bitrate_bps.unwrap() + programs[1].bitrate_bps.unwrap();
        assert!(sum <= 10_000_000, "per-program sum {sum} exceeds mux");
    }

    #[test]
    fn assign_stream_bitrates_noop_on_zero_total() {
        let mut programs = vec![MediaProgramInfo {
            program_number: 1,
            pmt_pid: 0x1000,
            pcr_pid: None,
            video_streams: vec![MediaVideoStreamInfo {
                pid: 0x100,
                codec: "H.264/AVC".into(),
                stream_type: 0x1B,
                width: None,
                height: None,
                bitrate_bps: None,
            }],
            audio_streams: vec![],
            bitrate_bps: None,
        }];
        let counts: std::collections::HashMap<u16, u64> = std::collections::HashMap::new();
        assign_stream_bitrates(&mut programs, &counts, 0, 15_000_000);
        assert_eq!(programs[0].bitrate_bps, None);
        assert_eq!(programs[0].video_streams[0].bitrate_bps, None);
    }

    /// Deterministic xorshift64 fill — gives the ~1/256 incidental 0x47
    /// density of real compressed payload / RS parity, so the regression tests
    /// below exercise the same incidental-match pressure that defeats a naive
    /// two-byte stride confirmation on the production-sized probe window.
    fn pseudo_fill(buf: &mut [u8], mut x: u64) {
        if x == 0 {
            x = 0x9E37_79B9_7F4A_7C15;
        }
        for b in buf.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x & 0xFF) as u8;
        }
    }

    #[test]
    fn detect_stride_picks_192_over_incidental_188_on_large_buffer() {
        // 200 M2TS packets with pseudo-random prefixes + payload, so incidental
        // 188-apart 0x47 pairs are essentially guaranteed — exactly the case
        // that mis-detected as stride 188 before run-length confirmation. The
        // true 192 grid still yields the longest sync run and must win.
        let n = 200usize;
        let mut buf = vec![0u8; 192 * n];
        pseudo_fill(&mut buf, 0x0123_4567_89AB_CDEF);
        for i in 0..n {
            buf[i * 192 + 4] = 0x47; // real sync at each 192-grid slot (offset 4)
        }
        assert_eq!(detect_ts_stride(&buf).map(|(stride, _)| stride), Some(192));
    }

    #[test]
    fn detect_stride_picks_204_over_incidental_on_large_buffer() {
        // 200 DVB packets with pseudo-random payload + parity; the true 204
        // grid must beat any incidental 188/192-apart coincidence.
        let n = 200usize;
        let mut buf = vec![0u8; 204 * n];
        pseudo_fill(&mut buf, 0xDEAD_BEEF_F00D_1234);
        for i in 0..n {
            buf[i * 204] = 0x47; // real sync at each 204-grid slot
        }
        assert_eq!(detect_ts_stride(&buf).map(|(stride, _)| stride), Some(204));
    }

    #[test]
    fn detect_stride_picks_188_on_large_clean_buffer() {
        // Canonical 188 with pseudo-random payload must still resolve to 188.
        let n = 200usize;
        let mut buf = vec![0u8; 188 * n];
        pseudo_fill(&mut buf, 0xABCD_1234_5678_9F00);
        for i in 0..n {
            buf[i * 188] = 0x47;
        }
        assert_eq!(detect_ts_stride(&buf).map(|(stride, _)| stride), Some(188));
    }
}
