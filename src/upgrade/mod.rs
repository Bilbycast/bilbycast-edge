// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Remote upgrade machinery for bilbycast-edge.
//!
//! High-level flow (driven from `manager/client.rs::execute_command` arm
//! `upgrade_binary`):
//!
//! 1. Manager sends `upgrade_binary { version, channel }`. A `target_arch`
//!    or `variant` is refused unless it names what this node already runs
//!    ([`check_requested_artefact`]): the node installs only its own
//!    artefact, which it picks itself.
//! 2. [`UpgradeCoordinator::stage`] validates against [`UpgradeConfig`],
//!    rejects with one of the structured `error_code` values from
//!    [`error_codes`] when policy denies the request.
//! 3. The coordinator constructs a deterministic GitHub release URL
//!    (host whitelist enforced in [`manifest::derive_release_base_url`]),
//!    fetches `manifest.json` + `manifest.sig.bundle`, runs
//!    [`verify::verify_manifest_bundle`] which checks the Sigstore
//!    keyless signature against the compiled-in [`trust::ALLOWED_SIGNERS`]
//!    allowlist, then downloads the matching tarball with streaming
//!    SHA-256 verification.
//! 4. [`apply::stage_new_version`] extracts to `versions/<new>/`,
//!    `chmod 0755` the binary, runs it once to prove this host can start
//!    it (`upgrade_preflight_failed` otherwise, with `current` untouched,
//!    raised as an `upgrade` event as well as on the ack), fsyncs, then
//!    atomically swaps the `current` symlink. State persists via [`state::StateFile`] under
//!    a `flock(2)` so concurrent staging is impossible (single-flight
//!    enforced both in-process and on-disk).
//! 5. The coordinator emits `upgrade_staged` then asks the caller to
//!    drain flows and `exit(0)`. systemd respawns into the new binary
//!    via the `current` symlink.
//! 6. On the next boot, [`watchdog::run_boot_watchdog`] inspects
//!    `state.json`. If it sees `status = pending_health` with
//!    `boot_attempts > max_boot_attempts`, it rolls the symlink back to
//!    `previous` and emits `upgrade_rolled_back` Critical, then exits
//!    so systemd respawns into the old binary.
//!
//! The coordinator owns no `tokio` task itself — it is invoked from the
//! manager-client task and returns once staging completes (success or
//! failure). The single-flight guard is a Mutex<bool> so two `command`
//! frames arriving back-to-back can't race.

#![allow(dead_code)]

pub mod apply;
pub mod download;
pub mod manifest;
pub mod state;
pub mod trust;
pub mod verify;
pub mod watchdog;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use tokio::sync::Mutex;

use crate::config::models::UpgradeConfig;
use crate::manager::events::{category, EventSender, EventSeverity};

#[allow(unused_imports)]
pub use manifest::{Manifest, ManifestArtefact};
pub use state::{InstallState, UpgradeStatus};
#[allow(unused_imports)]
pub use trust::{AllowedSigner, ALLOWED_SIGNERS};

/// Stable error-code strings layered onto `command_ack.error_code` and
/// `event.details.error_code` so the manager UI can target specific
/// failure modes (and CI can grep for them in the verification matrix).
pub mod error_codes {
    pub const UPGRADE_DISABLED: &str = "upgrade_disabled";
    pub const UPGRADE_CHANNEL_NOT_ALLOWED: &str = "upgrade_channel_not_allowed";
    pub const UPGRADE_VERSION_TOO_OLD: &str = "upgrade_version_too_old";
    pub const UPGRADE_VERSION_INVALID: &str = "upgrade_version_invalid";
    pub const UPGRADE_SEQUENCE_TOO_OLD: &str = "upgrade_sequence_too_old";
    pub const UPGRADE_SIGNATURE_INVALID: &str = "upgrade_signature_invalid";
    pub const UPGRADE_IDENTITY_NOT_ALLOWED: &str = "upgrade_identity_not_allowed";
    pub const UPGRADE_REKOR_INVALID: &str = "upgrade_rekor_invalid";
    pub const UPGRADE_IN_PROGRESS: &str = "upgrade_in_progress";
    pub const UPGRADE_URL_INVALID: &str = "upgrade_url_invalid";
    pub const UPGRADE_CHECKSUM_MISMATCH: &str = "upgrade_checksum_mismatch";
    pub const UPGRADE_EXTRACT_FAILED: &str = "upgrade_extract_failed";
    pub const UPGRADE_DISK_FULL: &str = "upgrade_disk_full";
    pub const UPGRADE_NETWORK_ERROR: &str = "upgrade_network_error";
    pub const UPGRADE_MANIFEST_INVALID: &str = "upgrade_manifest_invalid";
    pub const UPGRADE_VARIANT_MISMATCH: &str = "upgrade_variant_mismatch";
    pub const UPGRADE_ARCH_MISMATCH: &str = "upgrade_arch_mismatch";
    pub const UPGRADE_PREFLIGHT_FAILED: &str = "upgrade_preflight_failed";
    pub const UPGRADE_ROLLED_BACK: &str = "upgrade_rolled_back";
    pub const UPGRADE_COMPLETED: &str = "upgrade_completed";
}

/// Structured error returned from staging. The optional `code` lifts onto
/// `command_ack.error_code` so the manager UI can render a targeted error.
#[derive(Debug, Clone)]
pub struct UpgradeError {
    pub message: String,
    pub code: &'static str,
}

impl UpgradeError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { message: message.into(), code }
    }
}

impl std::fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for UpgradeError {}

/// Return type of a successful staging run.
#[derive(Debug, Clone)]
pub struct StagedUpgrade {
    pub from_version: String,
    pub to_version: String,
    pub channel: String,
    pub variant: String,
    pub arch: String,
    /// Path to `versions/<new>/` after extraction succeeded.
    pub install_dir: PathBuf,
}

/// Owns the single-flight guard and orchestrates the staging pipeline.
///
/// The coordinator is cheap to construct — there's no background task. The
/// `Arc<Mutex<()>>` guard is the only state. Callers spawn a `tokio::spawn`
/// around `stage()` if they want to ack the manager command immediately
/// while staging proceeds in the background.
#[derive(Clone)]
pub struct UpgradeCoordinator {
    config: Arc<tokio::sync::RwLock<UpgradeConfig>>,
    events: EventSender,
    /// Current binary version (read from `CARGO_PKG_VERSION`).
    current_version: String,
    /// Mutex<bool> implements the single-flight guard. We hold the lock for
    /// the duration of staging; a second concurrent `stage()` returns
    /// `upgrade_in_progress`.
    in_flight: Arc<Mutex<bool>>,
}

impl UpgradeCoordinator {
    pub fn new(config: UpgradeConfig, events: EventSender, current_version: String) -> Self {
        Self {
            config: Arc::new(tokio::sync::RwLock::new(config)),
            events,
            current_version,
            in_flight: Arc::new(Mutex::new(false)),
        }
    }

    /// Update the in-memory config (e.g. after `update_config` swaps the
    /// upgrades block).
    pub async fn set_config(&self, config: UpgradeConfig) {
        let mut g = self.config.write().await;
        *g = config;
    }

    /// Returns `true` if upgrades are currently enabled. Used by the
    /// manager command dispatcher to short-circuit before parsing.
    pub async fn enabled(&self) -> bool {
        self.config.read().await.enabled
    }

    /// Run the full staging pipeline. On success, the caller should drain
    /// flows and exit so systemd respawns into the new binary.
    pub async fn stage(
        &self,
        version: &str,
        channel: &str,
        target_arch: Option<&str>,
        variant_override: Option<&str>,
    ) -> Result<StagedUpgrade, UpgradeError> {
        // ── Single-flight guard ──
        let mut g = match self.in_flight.try_lock() {
            Ok(g) => g,
            Err(_) => {
                return Err(UpgradeError::new(
                    error_codes::UPGRADE_IN_PROGRESS,
                    "another upgrade is already staging",
                ));
            }
        };
        *g = true;

        let cfg = self.config.read().await.clone();
        // ── Policy gate ──
        if !cfg.enabled {
            return Err(UpgradeError::new(
                error_codes::UPGRADE_DISABLED,
                "upgrades.enabled = false on this node",
            ));
        }
        if !cfg.allowed_channels.iter().any(|c| c == channel) {
            return Err(UpgradeError::new(
                error_codes::UPGRADE_CHANNEL_NOT_ALLOWED,
                format!(
                    "channel {channel:?} not in allowed_channels {:?}",
                    cfg.allowed_channels
                ),
            ));
        }

        // Parse + bound-check requested version against current + min_version.
        let target_v = semver::Version::parse(version).map_err(|e| {
            UpgradeError::new(
                error_codes::UPGRADE_VERSION_INVALID,
                format!("requested version {version:?} is not valid semver: {e}"),
            )
        })?;
        let current_v = semver::Version::parse(&self.current_version).map_err(|e| {
            UpgradeError::new(
                error_codes::UPGRADE_VERSION_INVALID,
                format!(
                    "current version {:?} is not valid semver: {e}",
                    self.current_version
                ),
            )
        })?;
        manifest::check_version_window(&target_v, &current_v, &cfg).map_err(|e| {
            UpgradeError::new(error_codes::UPGRADE_VERSION_TOO_OLD, e.to_string())
        })?;

        // The node installs only the artefact it runs, before anything is
        // fetched: an override naming another one is refused, one naming its
        // own changes nothing.
        let arch = detect_arch();
        let variant = default_variant().to_string();
        check_requested_artefact(target_arch, variant_override, &arch, &variant)?;

        // ── Construct + verify URLs ──
        let release_base = manifest::derive_release_base_url(version)
            .map_err(|e| UpgradeError::new(error_codes::UPGRADE_URL_INVALID, e.to_string()))?;
        let manifest_url = format!("{release_base}/manifest.json");
        let bundle_url = format!("{release_base}/manifest.sig.bundle");

        self.events.emit_with_details(
            EventSeverity::Info,
            category::UPGRADE,
            format!("Staging upgrade to {version} ({channel}/{arch}/{variant})"),
            None,
            serde_json::json!({
                "error_code": "upgrade_started",
                "from_version": self.current_version,
                "to_version": version,
                "channel": channel,
                "arch": arch,
                "variant": variant,
            }),
        );

        // ── Fetch manifest + bundle ──
        let manifest_bytes = download::fetch_text(&manifest_url, MANIFEST_FETCH_TIMEOUT)
            .await
            .map_err(|e| {
                UpgradeError::new(
                    error_codes::UPGRADE_NETWORK_ERROR,
                    format!("manifest fetch failed: {e}"),
                )
            })?;
        let bundle_bytes = download::fetch_text(&bundle_url, MANIFEST_FETCH_TIMEOUT)
            .await
            .map_err(|e| {
                UpgradeError::new(
                    error_codes::UPGRADE_NETWORK_ERROR,
                    format!("bundle fetch failed: {e}"),
                )
            })?;

        // ── Verify Sigstore signature ──
        verify::verify_manifest_bundle(
            manifest_bytes.as_bytes(),
            bundle_bytes.as_bytes(),
            ALLOWED_SIGNERS,
        )
        .await
        .map_err(map_verify_error)?;

        // ── Parse + cross-check manifest fields ──
        let manifest: Manifest =
            serde_json::from_slice(manifest_bytes.as_bytes()).map_err(|e| {
                UpgradeError::new(
                    error_codes::UPGRADE_MANIFEST_INVALID,
                    format!("manifest is not valid JSON: {e}"),
                )
            })?;
        manifest
            .validate_request(version, channel, "edge")
            .map_err(|e| UpgradeError::new(error_codes::UPGRADE_MANIFEST_INVALID, e.to_string()))?;

        // Sequence monotonicity guard against rollback / replay even when
        // semver alone would otherwise allow it.
        let state_path = state::path(&cfg.install_root);
        let prev_state = state::load(&state_path).ok();
        if let Some(ref s) = prev_state
            && manifest.sequence <= s.last_sequence {
                return Err(UpgradeError::new(
                    error_codes::UPGRADE_SEQUENCE_TOO_OLD,
                    format!(
                        "manifest sequence {} ≤ last installed sequence {}",
                        manifest.sequence, s.last_sequence
                    ),
                ));
            }

        let artefact = manifest
            .pick_artefact(&arch, &variant)
            .ok_or_else(|| {
                UpgradeError::new(
                    error_codes::UPGRADE_ARCH_MISMATCH,
                    format!(
                        "manifest has no artefact for arch={arch} variant={variant}"
                    ),
                )
            })?;

        // ── Download tarball with streaming SHA-256 ──
        let tarball_bytes =
            download::fetch_with_sha256(&artefact.url, &artefact.sha256, TARBALL_FETCH_TIMEOUT)
                .await
                .map_err(map_download_error)?;

        self.events.emit_with_details(
            EventSeverity::Info,
            category::UPGRADE,
            format!("Downloaded upgrade tarball ({} bytes)", tarball_bytes.len()),
            None,
            serde_json::json!({
                "error_code": "upgrade_downloaded",
                "to_version": version,
                "size_bytes": tarball_bytes.len(),
            }),
        );

        if cfg.manual_only {
            self.events.emit_with_details(
                EventSeverity::Info,
                category::UPGRADE,
                "manual_only set — staging complete, awaiting SIGUSR1 to apply",
                None,
                serde_json::json!({ "error_code": "upgrade_staged_manual" }),
            );
            // Bail before symlink swap so a human operator approves the apply.
            return Err(UpgradeError::new(
                "upgrade_staged_manual",
                "staged successfully; manual_only is set and the symlink swap is deferred \
                 until the operator sends SIGUSR1 to the running process",
            ));
        }

        // ── Extract + preflight + atomic symlink swap ──
        //
        // Off the async workers: extraction is blocking file I/O, and the
        // preflight waits up to `apply::PREFLIGHT_TIMEOUT` for the new binary
        // to answer.
        let install_dir = {
            let install_root = cfg.install_root.clone();
            let new_version = version.to_string();
            let manifest = manifest.clone();
            tokio::task::spawn_blocking(move || {
                apply::stage_new_version(&install_root, &new_version, &tarball_bytes, &manifest)
            })
            .await
            .map_err(|e| {
                UpgradeError::new(
                    error_codes::UPGRADE_EXTRACT_FAILED,
                    format!("staging task did not finish: {e}"),
                )
            })?
            .map_err(|e| self.staging_failed(e, version, channel, &arch, &variant))?
        };

        // Persist new state — pending_health, boot_attempts = 0, sequence
        // bumped. The boot watchdog reads this on next start.
        let prev_version = prev_state
            .as_ref()
            .map(|s| s.current_version.clone())
            .unwrap_or_else(|| self.current_version.clone());
        let new_state = InstallState {
            current_version: version.to_string(),
            previous_version: Some(prev_version.clone()),
            channel: channel.to_string(),
            variant: variant.clone(),
            arch: arch.clone(),
            status: UpgradeStatus::PendingHealth,
            boot_attempts: 0,
            staged_at: chrono::Utc::now(),
            last_health_at: None,
            last_sequence: manifest.sequence,
        };
        state::save(&state_path, &new_state).map_err(|e| {
            UpgradeError::new(
                error_codes::UPGRADE_EXTRACT_FAILED,
                format!("state.json write failed: {e}"),
            )
        })?;

        self.events.emit_with_details(
            EventSeverity::Info,
            category::UPGRADE,
            format!("Upgrade staged to {version} — draining flows, will exit for respawn"),
            None,
            serde_json::json!({
                "error_code": "upgrade_staged",
                "from_version": self.current_version,
                "to_version": version,
                "channel": channel,
                "arch": arch,
                "variant": variant,
            }),
        );

        Ok(StagedUpgrade {
            from_version: self.current_version.clone(),
            to_version: version.to_string(),
            channel: channel.to_string(),
            variant,
            arch,
            install_dir,
        })
    }

    /// The [`UpgradeError`] for a failed extract-preflight-swap
    /// ([`map_apply_error`]), raised as an `upgrade` event as well when the new
    /// binary did not start (`upgrade_preflight_failed`).
    ///
    /// That refusal comes after the download, and the manager waits 10 s for
    /// the `command_ack`, which a download outlasts on most links: it has
    /// answered the operator `requested` and only logs an ack that comes
    /// later. The event is what reaches it — its ingest records the node's
    /// upgrade as `failed` with this code, and a group rollout pauses on it —
    /// with the loader's words in the message.
    fn staging_failed(
        &self,
        e: anyhow::Error,
        to_version: &str,
        channel: &str,
        arch: &str,
        variant: &str,
    ) -> UpgradeError {
        let failed = map_apply_error(e);
        if failed.code == error_codes::UPGRADE_PREFLIGHT_FAILED {
            self.events.emit_with_details(
                EventSeverity::Warning,
                category::UPGRADE,
                failed.message.clone(),
                None,
                serde_json::json!({
                    "error_code": failed.code,
                    "from_version": self.current_version,
                    "to_version": to_version,
                    "channel": channel,
                    "arch": arch,
                    "variant": variant,
                }),
            );
        }
        failed
    }
}

/// 30 s is more than enough for a tiny manifest fetch on any link with > 64 kbps.
const MANIFEST_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Tarballs hit ~120 MB for the `-full` variant; allow up to 10 minutes for
/// truly bandwidth-starved nodes (e.g. cellular bonding under load).
const TARBALL_FETCH_TIMEOUT: Duration = Duration::from_secs(600);

/// Detect the running host's release-channel arch tag.
pub fn detect_arch() -> String {
    if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
        "x86_64-linux".to_string()
    } else if cfg!(all(target_arch = "aarch64", target_os = "linux")) {
        "aarch64-linux".to_string()
    } else if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        "aarch64-darwin".to_string()
    } else {
        // Fall back to the canonical Rust target triple. The release pipeline
        // doesn't ship binaries for unsupported targets, so the manifest
        // lookup will fail with `upgrade_arch_mismatch` — which is the right
        // outcome rather than guessing at a tarball that doesn't exist.
        format!(
            "{}-{}",
            std::env::consts::ARCH,
            std::env::consts::OS,
        )
    }
}

/// Detect the running build's variant tag based on compiled-in features.
///
/// The tag is matched against the signed manifest's per-artefact `variant`
/// field (`manifest::pick_artefact`), so a node only ever selects an
/// artefact built with the same feature class it is running — and
/// [`check_requested_artefact`] refuses a request naming any other.
fn default_variant() -> &'static str {
    // Checked FIRST: a build carrying the Rockchip RKMPP encoder reports its
    // own `rockchip` variant so only real RK3568/RK3588 nodes select the
    // `aarch64-linux-rockchip` artefact — that binary links librockchip_mpp
    // dynamically (a NEEDED entry a generic aarch64 host lacks), so a plain
    // aarch64 node must never pull it. The Rockchip build also bundles
    // x264/x265, so this branch must win over the `full` check below.
    if cfg!(feature = "video-encoder-rkmpp") {
        "rockchip"
    } else if cfg!(any(
        feature = "video-encoder-x264",
        feature = "video-encoder-x265",
    )) {
        "full"
    } else {
        "default"
    }
}

/// The `error_code` for a refused bundle, chosen by the [`verify::Check`] the
/// verifier attached to the failing step, not by the words of the message.
/// The message is the whole chain (`{e:#}`): the outermost context alone
/// names the step that failed but not why.
fn map_verify_error(e: anyhow::Error) -> UpgradeError {
    use verify::{Check, Refused};
    let code = match e.downcast_ref::<Refused>().map(|r| r.check) {
        // Sigstore's TUF repository could not be reached, or what it served
        // did not verify: the release itself was never checked, so this is
        // not a bad signature. The two causes cannot be told apart reliably —
        // tough takes a next root it cannot fetch for the end of the root
        // chain, so with no route it can report the embedded TUF root as
        // expired rather than the fetch — and both point at the path to
        // Sigstore's TUF repository (tuf-repo-cdn.sigstore.dev).
        Some(Check::TrustRoot) => error_codes::UPGRADE_NETWORK_ERROR,
        Some(Check::Identity) => error_codes::UPGRADE_IDENTITY_NOT_ALLOWED,
        Some(Check::Rekor) => error_codes::UPGRADE_REKOR_INVALID,
        // Every failing step attaches a `Refused`; an error without one is
        // still a refusal, and fails closed as one.
        Some(Check::Signature) | None => error_codes::UPGRADE_SIGNATURE_INVALID,
    };
    UpgradeError::new(code, format!("{e:#}"))
}

fn map_download_error(e: anyhow::Error) -> UpgradeError {
    let s = e.to_string();
    let code = if s.contains("checksum") || s.contains("SHA-256") {
        error_codes::UPGRADE_CHECKSUM_MISMATCH
    } else {
        error_codes::UPGRADE_NETWORK_ERROR
    };
    UpgradeError::new(code, s)
}

/// Refuse a `target_arch` or `variant` the command names when it is not the
/// node's own (`host_arch` from [`detect_arch`], `host_variant` from
/// [`default_variant`]), before anything is downloaded.
///
/// A node can run only the artefact it was built as. Another arch is not a
/// program its CPU runs, and another variant can need libraries the host lacks:
/// the `rockchip` binary has `librockchip_mpp` and `librga` as NEEDED entries a
/// generic aarch64 host does not have, and the `full` one needs `libva`, which a
/// Rockchip BSP rootfs may not. Obeying such an override installed a binary the
/// dynamic loader refuses, and the boot watchdog that would roll it back runs
/// inside that binary, so the node stayed down until someone repointed
/// `current` by hand (bilbycast-edge#216). An override naming the node's own
/// arch or variant is accepted: it asks for what the node picks anyway. There
/// is no way to ask for another artefact — not from the manager, not locally.
fn check_requested_artefact(
    target_arch: Option<&str>,
    variant: Option<&str>,
    host_arch: &str,
    host_variant: &str,
) -> Result<(), UpgradeError> {
    if let Some(requested) = target_arch
        && requested != host_arch
    {
        return Err(UpgradeError::new(
            error_codes::UPGRADE_ARCH_MISMATCH,
            format!(
                "the upgrade asked for the {requested:?} build, but this node is {host_arch:?} \
                 and installs only its own build; send the upgrade without target_arch — \
                 the node picks its own artefact"
            ),
        ));
    }
    if let Some(requested) = variant
        && requested != host_variant
    {
        return Err(UpgradeError::new(
            error_codes::UPGRADE_VARIANT_MISMATCH,
            format!(
                "the upgrade asked for the {requested:?} variant, but this node runs the \
                 {host_variant:?} build and installs only that; send the upgrade without \
                 variant — the node picks its own artefact"
            ),
        ));
    }
    Ok(())
}

/// The `error_code` for a failed extract-preflight-swap. A binary the host
/// cannot start is named by its type ([`apply::PreflightRefused`]); the rest
/// by the words of the I/O error.
fn map_apply_error(e: anyhow::Error) -> UpgradeError {
    if let Some(refused) = e.downcast_ref::<apply::PreflightRefused>() {
        return UpgradeError::new(error_codes::UPGRADE_PREFLIGHT_FAILED, refused.to_string());
    }
    let s = e.to_string();
    let code = if s.contains("No space left") || s.contains("disk full") || s.contains("ENOSPC") {
        error_codes::UPGRADE_DISK_FULL
    } else {
        error_codes::UPGRADE_EXTRACT_FAILED
    };
    UpgradeError::new(code, s)
}

// The category::UPGRADE constant lives in `crate::manager::events` so the
// events module remains the single source of truth for category strings.

/// Convenience: error → `(error, error_code)` tuple for the manager command
/// dispatcher to lift onto `command_ack`.
impl From<UpgradeError> for (String, &'static str) {
    fn from(e: UpgradeError) -> Self {
        (e.message, e.code)
    }
}

/// Helper for the dispatcher: construct an [`UpgradeError`] from an
/// arbitrary error chain by mapping the message into a network-error code.
/// Only used for the few call sites that already discarded the original
/// `UpgradeError`.
impl From<anyhow::Error> for UpgradeError {
    fn from(e: anyhow::Error) -> Self {
        UpgradeError::new(error_codes::UPGRADE_NETWORK_ERROR, e.to_string())
    }
}

/// Module-private helper: surface a download error as an [`UpgradeError`]
/// with the `network_error` code.
#[allow(dead_code)]
fn into_network_error(e: impl std::fmt::Display) -> UpgradeError {
    UpgradeError::new(error_codes::UPGRADE_NETWORK_ERROR, e.to_string())
}

/// Type alias for the upgrade module's result type, used internally.
type UpgradeResult<T> = std::result::Result<T, UpgradeError>;

/// Helper used by tests to build an `UpgradeCoordinator` that targets a
/// scratch `tempfile::TempDir` install root.
#[cfg(test)]
pub(crate) fn test_coordinator(install_root: PathBuf, current: &str) -> UpgradeCoordinator {
    let cfg = UpgradeConfig {
        enabled: true,
        allowed_channels: vec!["stable".to_string(), "nightly".to_string()],
        min_version: None,
        rollback_grace: 1,
        install_root,
        boot_health_window_secs: 120,
        max_boot_attempts: 3,
        manual_only: false,
    };
    let (events, _rx) = crate::manager::events::event_channel();
    UpgradeCoordinator::new(cfg, events, current.to_string())
}

/// Re-export of the boot watchdog entry point so `main.rs` can call it
/// without reaching into the submodule directly.
pub use watchdog::run_boot_watchdog;

/// Re-export of the manual-apply hook so a SIGUSR1 handler can drive it.
#[allow(unused_imports)]
pub use apply::manual_apply_pending;

/// Process-wide coordinator handle. Set once at startup via
/// [`install_global_coordinator`] and read by the manager command
/// dispatcher.
///
/// Centralising the handle here keeps the single-flight guard
/// (`UpgradeCoordinator::in_flight`) effective across the multiple
/// command frames that may arrive back-to-back: every dispatch grabs
/// the same `Arc<UpgradeCoordinator>` rather than constructing a fresh
/// one per call.
static GLOBAL: std::sync::OnceLock<UpgradeCoordinator> = std::sync::OnceLock::new();

/// Install the process-wide coordinator. Idempotent — subsequent calls
/// are silently ignored (the first `set` wins). Safe to call from
/// `main.rs` after the upgrade config has been loaded; safe to skip if
/// the operator has not configured `upgrades`.
pub fn install_global_coordinator(coord: UpgradeCoordinator) {
    let _ = GLOBAL.set(coord);
}

/// Borrow the process-wide coordinator. Returns `None` if no upgrade
/// config was wired at startup — the manager command dispatcher then
/// returns `unknown_action`-equivalent so the manager UI degrades.
pub fn global_coordinator() -> Option<&'static UpgradeCoordinator> {
    GLOBAL.get()
}

#[allow(unused)]
fn _ensure_anyhow_in_scope() -> Result<()> {
    Err(anyhow!("placeholder"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No override, or one naming what the node runs, is the ordinary
    /// request; anything else is refused with the code for the field.
    #[test]
    fn only_the_nodes_own_arch_and_variant_are_accepted() {
        let ok = |arch, variant| check_requested_artefact(arch, variant, "aarch64-linux", "full");
        assert!(ok(None, None).is_ok());
        assert!(ok(Some("aarch64-linux"), None).is_ok());
        assert!(ok(None, Some("full")).is_ok());
        assert!(ok(Some("aarch64-linux"), Some("full")).is_ok());

        let code = |arch, variant| ok(arch, variant).unwrap_err().code;
        // A generic aarch64 node sent the Rockchip artefact, whose binary
        // needs librockchip_mpp and librga.
        assert_eq!(code(None, Some("rockchip")), error_codes::UPGRADE_VARIANT_MISMATCH);
        assert_eq!(code(Some("aarch64-linux"), Some("default")), error_codes::UPGRADE_VARIANT_MISMATCH);
        assert_eq!(code(None, Some("")), error_codes::UPGRADE_VARIANT_MISMATCH);
        assert_eq!(code(None, Some("FULL")), error_codes::UPGRADE_VARIANT_MISMATCH);
        assert_eq!(code(Some("x86_64-linux"), None), error_codes::UPGRADE_ARCH_MISMATCH);
        assert_eq!(code(Some("x86_64-linux"), Some("rockchip")), error_codes::UPGRADE_ARCH_MISMATCH);
        assert_eq!(code(Some(""), Some("full")), error_codes::UPGRADE_ARCH_MISMATCH);

        let refused = ok(None, Some("rockchip")).unwrap_err().message;
        assert!(refused.contains("\"rockchip\""), "{refused}");
        assert!(refused.contains("\"full\""), "{refused}");
        assert!(refused.contains("picks its own artefact"), "{refused}");
        let refused = ok(Some("x86_64-linux"), None).unwrap_err().message;
        assert!(refused.contains("\"x86_64-linux\""), "{refused}");
        assert!(refused.contains("\"aarch64-linux\""), "{refused}");
    }

    fn not_starting() -> apply::PreflightRefused {
        apply::PreflightRefused {
            version: "0.119.0".into(),
            reason: "`bilbycast-edge --help` exited with status 127: librga.so.2: cannot open \
                     shared object file"
                .into(),
        }
    }

    /// A binary that does not start reaches the ack as
    /// `upgrade_preflight_failed`, in the refusal's words, also when the error
    /// carries context; the manager's messages and docs key on that code.
    #[test]
    fn a_binary_that_does_not_start_is_named_on_the_ack() {
        for e in [anyhow::Error::from(not_starting()), anyhow::Error::from(not_starting()).context("staging")] {
            let refused = map_apply_error(e);
            assert_eq!(refused.code, error_codes::UPGRADE_PREFLIGHT_FAILED, "{refused}");
            assert!(refused.message.contains("bilbycast-edge 0.119.0 does not start on this host"), "{refused}");
            assert!(refused.message.contains("librga.so.2: cannot open shared object file"), "{refused}");
        }
    }

    /// A preflight that could not be made is classified like any other
    /// staging failure, by the I/O error's words: a full disk is not a
    /// release that cannot start.
    #[test]
    fn a_preflight_that_cannot_be_made_is_not_named_a_binary_that_does_not_start() {
        let full = apply::PreflightFailure::Setup(format!(
            "could not create /opt/bilbycast/edge/versions/0.119.0.partial/.preflight-stderr: {}",
            std::io::Error::from_raw_os_error(libc::ENOSPC)
        ));
        let failed = map_apply_error(full.into_error("0.119.0"));
        assert_eq!(failed.code, error_codes::UPGRADE_DISK_FULL, "{failed}");
        let wait = apply::PreflightFailure::Setup("could not wait for `bilbycast-edge --help`: EINTR".into());
        assert_eq!(map_apply_error(wait.into_error("0.119.0")).code, error_codes::UPGRADE_EXTRACT_FAILED);
        let refused = apply::PreflightFailure::Refused("exited with status 127".into());
        assert_eq!(map_apply_error(refused.into_error("0.119.0")).code, error_codes::UPGRADE_PREFLIGHT_FAILED);
    }

    /// A binary that does not start is refused after the download, when the
    /// manager has normally stopped waiting for the ack, so it is raised as an
    /// event too — exactly one, carrying what the manager's ingest reads. Any
    /// other staging failure stays on the ack.
    #[test]
    fn a_binary_that_does_not_start_is_raised_as_an_event() {
        let (events, mut emitted) = crate::manager::events::event_channel();
        let coordinator = UpgradeCoordinator::new(UpgradeConfig::default(), events, "0.118.0".into());

        let refused =
            coordinator.staging_failed(not_starting().into(), "0.119.0", "stable", "aarch64-linux", "full");
        assert_eq!(refused.code, error_codes::UPGRADE_PREFLIGHT_FAILED);
        let event = emitted.try_recv().expect("the refusal is raised");
        assert_eq!(event.severity, EventSeverity::Warning);
        assert_eq!(event.category, category::UPGRADE);
        assert_eq!(event.message, refused.message);
        assert_eq!(event.flow_id, None);
        assert_eq!(
            event.details,
            Some(serde_json::json!({
                "error_code": "upgrade_preflight_failed",
                "from_version": "0.118.0",
                "to_version": "0.119.0",
                "channel": "stable",
                "arch": "aarch64-linux",
                "variant": "full",
            }))
        );
        assert!(emitted.try_recv().is_err(), "one event");

        let other = coordinator.staging_failed(
            anyhow!("unpacking bilbycast-edge: No space left on device (os error 28)"),
            "0.119.0",
            "stable",
            "aarch64-linux",
            "full",
        );
        assert_eq!(other.code, error_codes::UPGRADE_DISK_FULL);
        assert!(emitted.try_recv().is_err(), "no event for another staging failure");
    }

    /// Through the coordinator: the refusal comes before anything is fetched,
    /// so not even `upgrade_started` is raised — the node never asks GitHub
    /// for the release, let alone installs it.
    #[tokio::test]
    async fn stage_refuses_another_artefact_before_any_download() {
        let root = tempfile::tempdir().unwrap();
        let (events, mut emitted) = crate::manager::events::event_channel();
        let coordinator = UpgradeCoordinator::new(
            UpgradeConfig {
                enabled: true,
                install_root: root.path().to_path_buf(),
                ..UpgradeConfig::default()
            },
            events,
            "0.118.0".into(),
        );
        let other_arch = if detect_arch() == "x86_64-linux" { "aarch64-linux" } else { "x86_64-linux" };
        let other_variant = if default_variant() == "rockchip" { "full" } else { "rockchip" };
        for (arch, variant, code) in [
            (Some(other_arch), None, error_codes::UPGRADE_ARCH_MISMATCH),
            (None, Some(other_variant), error_codes::UPGRADE_VARIANT_MISMATCH),
        ] {
            let refused = coordinator
                .stage("0.119.0", "stable", arch, variant)
                .await
                .expect_err("another artefact is refused");
            assert_eq!(refused.code, code, "{refused}");
        }
        assert!(emitted.try_recv().is_err(), "no upgrade_started: nothing was fetched");
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            0,
            "nothing was written under the install root"
        );
    }
}
