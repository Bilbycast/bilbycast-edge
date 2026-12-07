# Remote upgrade

bilbycast-edge supports manager-driven remote upgrades. A customer's manager can push a new version to any opted-in edge node, and the edge will:

1. Validate the request against operator-controlled policy (channel, version floor, rollback grace).
2. Fetch a Sigstore-signed manifest from the hardcoded GitHub release URL and verify the keyless signature against a compiled-in identity allowlist.
3. Download the tarball for its own arch and variant — the only one it will install — with streaming SHA-256 verification.
4. Run the new binary once (`bilbycast-edge --help`) and refuse it unless it exits 0 within 30 s, so a build this host cannot load is never switched to.
5. Atomically swap the `current` symlink under `/opt/bilbycast/edge/`.
6. Drain in-flight flows and exit for systemd respawn.
7. If the new binary fails to authenticate to the manager within the configured health window, automatically roll the symlink back to the previous version.

> **Edges up to and including v0.114.0 cannot be upgraded from the manager.** v0.105.0 to v0.114.0 read the repository from the deprecated Fulcio extension (OID `1.3.6.1.4.1.57264.1.5`, which holds `Bilbycast/bilbycast-edge`) and compared it with an allowlist that holds `https://github.com/Bilbycast/bilbycast-edge`, so every genuine release was refused with `upgrade_identity_not_allowed`; older edges failed earlier, with `upgrade_signature_invalid`, because they could not parse the certificate encoding cosign writes. Both failed closed — nothing unverified was ever installed — but the fix lives in the new binary, so each such edge has to be moved to the first release after v0.114.0 **once** by hand. A plain re-run of `install-edge.sh` on an installed node changes nothing; pass `--upgrade-installer`, which installs the latest release and points `current` at it, then restart:
>
> ```bash
> curl -fsSL https://github.com/Bilbycast/bilbycast-edge/releases/latest/download/install-edge.sh \
>   | sudo bash -s -- --upgrade-installer
> sudo systemctl restart bilbycast-edge
> ```
>
> Manager-driven upgrades work from then on.

The trust model is described in [docs/security.md](security.md). This document is both the architecture reference and the operator runbook — start with [How it works](#how-it-works) for the design overview, then jump to [Configuration](#configuration) and [Triggering an upgrade](#triggering-an-upgrade) for day-to-day operations.

## How it works

### Three actors, three trust levels

| Actor | What it can do | What it can't do |
|---|---|---|
| **Bilbycast (publisher)** | Mint releases by running the GitHub Actions workflow on `Bilbycast/bilbycast-edge`. Holds **no long-lived signing key**. | Sign anything outside a workflow run on the pinned repo + workflow path. |
| **Customer's manager** | Schedule an upgrade by naming a `(version, channel)` tuple. | Influence URL, hash, or bytes. Forge a Sigstore signature. Change the edge's trust roots (Sigstore's TUF root embedded in the binary, and the compiled-in identity allowlist). |
| **The edge** | Decide whether to install. Verify the Sigstore signature against Sigstore's TUF-verified trust root and the compiled-in identity allowlist. Atomically swap symlink. Roll back on failed boot. | Install anything that isn't a real Bilbycast release matching the compiled-in identity allowlist. |

### Three trust roots

| Root | Source | Rotation |
|---|---|---|
| **Sigstore Fulcio CA certificates** | Sigstore's `trusted_root.json`, fetched and verified through Sigstore's TUF repository (`tuf-repo-cdn.sigstore.dev`) at every verification. The only Sigstore anchor compiled into the edge is the TUF root (`root.json`, embedded in the `sigstore` crate) that the fetch starts from; the crate's embedded copy of `trusted_root.json` is used only while its hash matches the TUF-signed one. | Through TUF — a Fulcio rotation reaches a deployed edge without a new release, and a TUF root rotation is followed by walking Sigstore's signed root chain forward from the embedded root. |
| **Rekor public key** | Same `trusted_root.json`, same TUF check. | Same. |
| **`ALLOWED_SIGNERS` identity allowlist** | [`src/upgrade/trust.rs`](../src/upgrade/trust.rs), compiled in. | Only when the release workflow path itself changes (essentially never). |

Because the Sigstore keys are fetched rather than compiled in, an upgrading edge needs outbound HTTPS to `tuf-repo-cdn.sigstore.dev` as well as to GitHub. With no route to it the trust root cannot load and the upgrade fails closed. An edge on a release after v0.117.0 reports that as `upgrade_network_error`, the code a failed manifest or bundle fetch also reports, and the ack's message names the Sigstore trust root; v0.117.0 and earlier report it, and a failed Rekor check too, as `upgrade_signature_invalid` with the message `Sigstore Fulcio + Rekor verification failed`. The code comes from the edge doing the verifying, which is the edge being upgraded, so an upgrade from v0.117.0 onto a later release still reports the old code. The TUF timestamp, snapshot and targets metadata that vouch for the keys are fetched on every verification and never stored, so there is no offline mode. Offline, the message can read `root metadata is expired` rather than name a failed fetch: tough takes a next root it cannot fetch for the end of the root chain, and the TUF root embedded in the binary has expired (sigstore 0.15.1 embeds version 12, which expired 2025-08-19), so a live edge depends on walking the chain forward.

The allowlist pins four claims that **all** must match for a Sigstore-signed manifest to be accepted:

```rust
AllowedSigner {
    issuer: "https://token.actions.githubusercontent.com",
    repo:   "https://github.com/Bilbycast/bilbycast-edge",
    ref_pattern: "refs/tags/v*",
    workflow:    "https://github.com/Bilbycast/bilbycast-edge/.github/workflows/nightly-release.yml",
}
```

### Release-time flow (what happens when CI tags a release)

```text
GitHub Actions workflow run
   │
   ├── build per-(arch, variant) tarballs + .sha256 sidecars
   ├── scripts/build-manifest.sh emits canonical manifest.json
   │     {
   │       "version": "0.45.4", "device_type": "edge", "channel": "stable",
   │       "released_at": "...", "sequence": 142,
   │       "artefacts": [
   │         {"arch": "x86_64-linux", "variant": "full", "url": "...", "sha256": "..."},
   │         ...
   │       ]
   │     }
   │
   ├── cosign sign-blob --yes --bundle manifest.sig.bundle manifest.json
   │     1. workflow run requests an OIDC token from GitHub Actions
   │     2. Fulcio mints a 10-minute X.509 cert against that identity
   │     3. ephemeral keypair signs manifest.json bytes
   │     4. signing event uploaded to Rekor (public log)
   │     5. ephemeral keypair thrown away
   │
   ├── cosign verify-blob (re-checks the signature, issuer and SAN with
   │     cosign's own matcher — not the edge's verify.rs, which it never
   │     runs; the edge's reading of a real release certificate is pinned
   │     by a unit test fed one)
   │
   └── publish manifest.json + manifest.sig.bundle alongside the tarballs
         on the GitHub release.
```

**No long-lived signing key exists.** Nothing to lose, steal, or rotate. Every signature is permanently recorded in Rekor against the specific commit and tag that produced it.

### Upgrade-time flow (what happens when an operator clicks Upgrade)

```text
Manager UI → POST /api/v1/nodes/{id}/upgrade { version, channel }
                      │
                      ▼
Manager forwards via existing WS:  command { type: "upgrade_binary", version, channel }
                      │
                      ▼
Edge UpgradeCoordinator (src/upgrade/mod.rs)
    │
    ├── 1. Single-flight guard. Second concurrent request → upgrade_in_progress.
    │
    ├── 2. Policy gate against local UpgradeConfig:
    │        - upgrades.enabled == true
    │        - channel ∈ allowed_channels
    │        - version ≥ min_version
    │        - target.minor ≥ current.minor − rollback_grace
    │        - same major version (no auto-bump across major boundaries)
    │        - a target_arch / variant on the command names this node's own
    │          (src/upgrade/mod.rs::check_requested_artefact): the node
    │          installs only the build it runs. Another one ⇒
    │          upgrade_arch_mismatch / upgrade_variant_mismatch, before
    │          anything is fetched. Up to v0.118.0 an arch override was
    │          installed with a Warning and a variant override as given
    │          (bilbycast-edge#216); the manager no longer sends either.
    │
    ├── 3. Construct release URL deterministically:
    │        https://github.com/Bilbycast/bilbycast-edge/releases/download/v<version>/...
    │      Manager has zero input on URL or hash. Constructed/declared URL
    │      hosts are validated against the exact-match ALLOWED_URL_HOSTS
    │      (github.com + the CDN hosts). GitHub 302-redirects the download to
    │      its content CDN; those redirect targets are followed within the
    │      *.githubusercontent.com family (manifest::redirect_host_allowed) —
    │      GitHub renamed the CDN objects.* → release-assets.*, so the redirect
    │      allowlist is a suffix match, not a pinned host.
    │
    ├── 4. Fetch manifest.json + manifest.sig.bundle (capped at 1 MiB each,
    │      reqwest streaming + system rustls roots, retries with backoff).
    │
    ├── 5. Verify Sigstore bundle (src/upgrade/verify.rs):
    │        a. parse cosign bundle JSON
    │        b. load Sigstore's trust root: TUF metadata from
    │           tuf-repo-cdn.sigstore.dev, walked forward from the embedded TUF
    │           root, vouches for trusted_root.json (Fulcio CAs + Rekor keys);
    │           unreachable ⇒ fail closed. The cert must be signed by one of
    │           those Fulcio CAs (ecdsa-with-SHA384 by the P-384
    │           sigstore-intermediate today)
    │        c. cert SAN identity claims (issuer, repo, ref, workflow)
    │           match an entry in ALLOWED_SIGNERS
    │        d. Rekor entry: its body binds this manifest's SHA-256 and
    │           this cert; its Signed Entry Timestamp verifies under a
    │           Rekor key from that trust root; its integratedTime falls
    │           within the cert's validity window
    │        e. ECDSA-P256 signature over manifest bytes verifies under
    │           the cert's pubkey
    │      Failure ⇒ abort, with the code on the command_ack (an edge
    │      after v0.117.0; v0.117.0 and earlier report b and d as
    │      upgrade_signature_invalid):
    │      upgrade_network_error (b: the trust root did not load) /
    │      upgrade_signature_invalid (a, the chain in b, e) /
    │      upgrade_identity_not_allowed (c) / upgrade_rekor_invalid (d).
    │
    ├── 6. Cross-check verified manifest:
    │        - manifest.version == requested version
    │        - manifest.channel == requested channel
    │        - manifest.device_type == "edge"
    │        - manifest.sequence > state.last_sequence  (replay defence)
    │        - artefact for (host arch, variant) exists, else
    │          upgrade_arch_mismatch
    │
    ├── 7. Stream-download tarball (capped at 512 MiB), accumulate
    │      streaming SHA-256, must match value inside the verified
    │      manifest. Mismatch ⇒ upgrade_checksum_mismatch.
    │
    ├── 8. Extract to versions/<new>.partial/  (so a crash leaves an
    │      obvious orphan that the GC sweep deletes on next boot).
    │      Tar entries with absolute paths or `..` segments rejected.
    │
    ├── 9. Hoist binary to versions/<new>.partial/<binary_name>,
    │      chmod 0755.
    │
    ├── 9a. Preflight (src/upgrade/apply.rs::preflight): run
    │      versions/<new>.partial/bilbycast-edge --help once, stdin and
    │      stdout /dev/null, stderr to a file in the staging directory.
    │      Anything but exit 0 within 30 s ⇒ upgrade_preflight_failed, the
    │      staging directory removed, `current` untouched, the node running
    │      on — on the command_ack and as a Warning `upgrade` event, since
    │      the manager has normally stopped waiting for the ack by now (it
    │      waits 10 s; the download alone takes longer on most links). The
    │      message names the failure and quotes the first 512
    │      characters of stderr — which is where the dynamic loader says
    │      what it is missing:
    │        - the kernel refuses it: ENOEXEC (another CPU's binary),
    │          ENOENT (its program interpreter — the loader — is absent,
    │          as for another arch or C library)
    │        - the loader refuses it: a NEEDED library absent
    │          ("librockchip_mpp.so.1: cannot open shared object file") or a
    │          symbol version too new ("version `GLIBC_2.39' not found"),
    │          exit 127 / 1
    │        - it exits with any other status, is killed by a signal, or
    │          has not exited after 30 s (then killed)
    │      A check that cannot be made at all (its stderr file not created,
    │      the child not waited on) blames nothing on the binary: it fails
    │      like any other staging step, upgrade_disk_full for a full disk,
    │      else upgrade_extract_failed.
    │      `--help` because every release has answered it with 0 before
    │      touching anything (clap parses the command line first thing in
    │      real_main, before config, logging or the boot watchdog), and a binary
    │      that cannot answer it would not boot either. Exit 2 is not let
    │      through: a shell running a file it cannot execute exits 2 too.
    │      CI holds every build to it (tests/preflight_contract.rs: exit 0,
    │      no environment, nothing written to the working directory), and
    │      the release workflow's Verify binary step holds each published
    │      artefact to it.
    │      Then fsync the directory.
    │
    ├── 10. Atomic step A: rename(2) versions/<new>.partial/ → versions/<new>/
    │
    ├── 11. Atomic step B: rotate old `current` symlink target into `previous`,
    │       then ln -s versions/<new>/ current.tmp; rename(2) current.tmp → current.
    │       Kernel guarantees rename(2) atomicity on the same filesystem.
    │
    ├── 12. Persist state.json under flock(2):
    │         {
    │           "current_version": "<new>", "previous_version": "<old>",
    │           "channel": "...", "variant": "...", "arch": "...",
    │           "status": "pending_health", "boot_attempts": 0,
    │           "staged_at": "...", "last_sequence": <seq>
    │         }
    │       Tempfile + fsync + atomic rename, parent dir fsync'd after.
    │
    └── 13. Emit upgrade_staged event (info), drain flows for 5 s, exit(0).
            systemd respawns into versions/<new>/bilbycast-edge via the
            current symlink.
```

### Boot watchdog (runs inside the new binary, once it has loaded its config)

The watchdog is code in the new binary, so it rolls back only a binary that runs that far. One the loader refuses, or one that cannot read its own command line, never reaches it; that is what the preflight (step 9a above) is for. Up to v0.118.0 there was no preflight, and a node told to install another arch's or variant's build stayed down on it, with `current` pointing at a binary that never started, until someone repointed the symlink by hand (bilbycast-edge#216).

```text
read state.json
   │
   ├── status == stable          → return Continue (normal boot path)
   ├── status == staged_manual   → return Continue (dead arm: nothing writes this status)
   │
   ├── status == rolled_back     → emit upgrade_rolled_back Critical
   │                                set status = stable
   │                                return RolledBack(from, to)
   │                                continue boot on previous version
   │
   └── status == pending_health  → bump boot_attempts (atomic write under flock)
                                    │
                                    ├── boot_attempts ≤ max_boot_attempts (3)
                                    │     return PendingHealth { attempt }
                                    │     continue boot on new version
                                    │
                                    └── boot_attempts > max_boot_attempts
                                          revert symlink to `previous`
                                          set status = rolled_back
                                          emit upgrade_rolled_back Critical
                                          exit(1) → systemd respawns into old binary
```

A periodic watchdog task (every 5 s, see `src/upgrade/watchdog.rs::run_watchdog_periodic`) promotes `pending_health → stable` once:

* the new binary has been alive for `boot_health_window_secs` seconds since `staged_at`, **and**
* the most recent manager auth (`record_healthy_beat` is called from the WS auth handler) is < 60 s ago.

When both conditions hold the watchdog flips the status to `stable` and emits `upgrade_completed` (info).

### Why each failure mode can't break the node

| Concern | Defence |
|---|---|
| Compromised manager force-installs malicious code | Edge constructs URL deterministically from `(version, channel)`. Manager has no input on URL or hash. Manifest must verify against Sigstore's TUF-verified trust root and the compiled-in identity allowlist before any tarball is fetched. Worst a bad manager can do: install a real Bilbycast release. |
| Compromised manager forces vulnerable old release | `min_version` + `rollback_grace` + `manifest.sequence > state.last_sequence` reject it. |
| Compromised manager forces wrong channel / variant | `allowed_channels` config; manifest carries `channel`; a `target_arch` / `variant` other than the node's own is refused before anything is fetched (`upgrade_arch_mismatch` / `upgrade_variant_mismatch`), so the node installs only the build it runs. Up to v0.118.0 both overrides were obeyed, and one naming a build the host cannot load took the node down past the boot watchdog (bilbycast-edge#216). |
| A release that does not start on this host (another arch's or C library's build, a missing shared library, a glibc older than it was linked against) | Preflight: the staged binary must answer `--help` with exit 0 within 30 s before `current` moves (`upgrade_preflight_failed`, nothing installed, the loader's own complaint in the message). The boot watchdog cannot catch this — it runs inside the binary that does not start. |
| MITM on download | TLS to GitHub via system rustls roots **plus** the Sigstore signature check — both layers must break. |
| Tampered tarball at rest on GitHub | SHA-256 inside the signed manifest must match the streamed digest. Tampering invalidates the signature. |
| Stolen GitHub PAT / rogue org admin overwrites a release | Bytes can be uploaded but no valid Sigstore signature can be produced without running a workflow on `Bilbycast/bilbycast-edge`. If that happens, the signing event is permanently logged in Rekor against a specific commit + tag — forensically detectable, never silent. |
| Workflow run hijack (e.g. malicious PR triggering the release workflow) | Workflow gated on `on: push: tags: ['v*']` plus `workflow_dispatch` restricted to maintainers via GitHub `environments`. PR-triggered runs cannot reach the signing step. |
| Sigstore Fulcio root or Rekor pubkey compromised / rotated | Not compiled in: the edge fetches Sigstore's `trusted_root.json` through Sigstore's TUF repository at every verification and trusts it only once TUF metadata — walked forward from the TUF root embedded in the binary — vouches for it, so Sigstore rotates or revokes a key there and deployed edges follow without a release. A network attacker cannot substitute keys (TUF signatures), and an unreachable TUF repository fails the upgrade closed. |
| Crash-loop after upgrade | Boot watchdog reverts after `max_boot_attempts` (default 3) failed boots — counted only by a binary that gets as far as running it (past command-line parsing and config load); one that exits before that loops without a rollback. |
| New binary boots but never authenticates to manager | Periodic watchdog times out at `boot_health_window_secs` (default 120 s); state stays `pending_health`, manager UI surfaces it, operator can manually roll back. |
| Power loss mid-stage | Atomic `rename(2)` for partial → final and current.tmp → current. fsync'd state.json + parent dir. Partial extractions live under `versions/<new>.partial/` and are GC'd on next boot. |
| Two `upgrade_binary` commands in flight | In-process `Mutex<bool>` single-flight guard; on-disk `flock(2)` on state.json. Second command returns `upgrade_in_progress`. |
| Operator wants high-value site to refuse all auto-upgrades | `upgrades.enabled = false` — rejects every command. **Not** `manual_only = true`: that verifies the download and then discards it (see the field table below), so it refuses upgrades by failing, not by staging them. |
| Detect unauthorised releases after the fact | Optional Rekor monitor (deferred): scheduled job polls Rekor for any signatures by Bilbycast workflow identities, cross-references against authorised tags. Public log makes this a one-shot cron. |

### Manifest schema (canonical JSON)

```json
{
  "version": "0.45.4",
  "device_type": "edge",
  "channel": "stable",
  "released_at": "2026-05-06T12:00:00Z",
  "sequence": 142,
  "artefacts": [
    {
      "arch": "x86_64-linux",
      "variant": "default",
      "url": "https://github.com/Bilbycast/bilbycast-edge/releases/download/v0.45.4/bilbycast-edge-x86_64-linux.tar.gz",
      "sha256": "abc..."
    },
    {
      "arch": "x86_64-linux",
      "variant": "full",
      "url": "https://github.com/Bilbycast/bilbycast-edge/releases/download/v0.45.4/bilbycast-edge-x86_64-linux-full.tar.gz",
      "sha256": "def..."
    }
  ]
}
```

`sequence` is monotonic per `device_type` (today the GitHub Actions `run_number`). It defends against rollback / replay even when semver alone would otherwise allow a downgrade. The Sigstore bundle binds these manifest bytes to the workflow run that produced them; identity comes from the Fulcio cert, not from any field inside the manifest.

### Module layout (where the code lives)

| File | Responsibility |
|---|---|
| `src/upgrade/mod.rs` | `UpgradeCoordinator` lifecycle, single-flight guard, `error_codes` constants, global handle for the manager dispatch arm. |
| `src/upgrade/manifest.rs` | Manifest schema, URL host whitelist, `derive_release_base_url`, `check_version_window`. |
| `src/upgrade/verify.rs` | Sigstore bundle verify — Fulcio cert chain + identity allowlist + Rekor entry (body binding + Signed Entry Timestamp) + ECDSA-P256 signature over manifest. Each refusal names its `Check`, which `map_verify_error` in `mod.rs` turns into the `error_code`. |
| `src/upgrade/trust.rs` | Compile-time `ALLOWED_SIGNERS` allowlist + `ref_matches` glob helper. |
| `src/upgrade/download.rs` | `reqwest`-based fetch with strict TLS + `https_only`, streaming SHA-256, retry with backoff (3 attempts, 250 ms / 500 ms / 1 s). Manifest cap 1 MiB, tarball cap 512 MiB. |
| `src/upgrade/apply.rs` | Tarball extraction (with `..` segment + absolute-path rejection), atomic symlink swap, partial-dir GC. |
| `src/upgrade/state.rs` | `state.json` schema + read/write under `flock(2)`, `bump_boot_attempts`, atomic temp-file + rename + fsync. |
| `src/upgrade/watchdog.rs` | Boot watchdog (called before any other init in `main.rs`), periodic `pending_health → stable` finalizer, manual-apply hook. |

The single-flight guard is process-wide via `std::sync::OnceLock<UpgradeCoordinator>` installed in `main.rs` after config load. The manager dispatch arm in `manager/client.rs` reads it via `crate::upgrade::global_coordinator()`.

## On-disk layout

The upgrade machinery owns `/opt/bilbycast/edge/` (configurable via `upgrades.install_root`):

```text
/opt/bilbycast/edge/
├── current      → versions/0.45.4/        # atomic-swap target — systemd ExecStart
├── previous     → versions/0.45.3/        # populated after first upgrade
├── versions/
│   ├── 0.45.3/bilbycast-edge
│   └── 0.45.4/bilbycast-edge
├── state.json                             # status, boot_attempts, last_health_at, last_sequence
├── config.json                            # operational config (manager-managed)
└── secrets.json                           # 0600, machine-key encrypted
```

The systemd unit's `ExecStart` resolves through the `current` symlink, so a successful staged upgrade lands the moment the old binary exits.

## Configuration

Add an `upgrades` block to `config.json`:

```json
{
  "upgrades": {
    "enabled": true,
    "allowed_channels": ["stable"],
    "min_version": "0.40.0",
    "rollback_grace": 1,
    "install_root": "/opt/bilbycast/edge",
    "boot_health_window_secs": 120,
    "max_boot_attempts": 3,
    "manual_only": false
  }
}
```

| Field | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `false` | Master switch. Off by default — operators opt in per node. |
| `allowed_channels` | `[string]` | `["stable"]` | Channels this node will install. `nightly` and `beta` are valid testbed channels. |
| `min_version` | `string?` | unset | Optional version floor. Manager pushes below this get rejected with `upgrade_version_too_old`. |
| `rollback_grace` | u32 | `1` | How many minor versions back the edge will roll. `1` lets a stable→stable patch roll-forward but blocks an attacker forcing a known-vulnerable old release. |
| `install_root` | path | `/opt/bilbycast/edge` | Where `versions/`, `current`, `previous`, and `state.json` live. Must be absolute. |
| `boot_health_window_secs` | u32 | `120` | After respawning into the new binary, the edge has this long to authenticate to the manager. Failure rolls the symlink back. |
| `max_boot_attempts` | u32 | `3` | Maximum boot loops on the new binary before automatic rollback. |
| `manual_only` | bool | `false` | **Half-built — it does not stage anything.** The node downloads and SHA-256/Sigstore-verifies the tarball, emits `upgrade_staged_manual`, then returns an error *before* `apply::stage_new_version` runs: nothing is extracted, no `versions/<v>/` appears, `state.json` is not written, and the command acks as a **failure** with `error_code: upgrade_staged_manual`. There is no SIGUSR1 handler in `main.rs` (it registers SIGTERM + SIGINT only) and `upgrade::manual_apply_pending` has no callers, so nothing can complete the swap. Use `enabled = false` if the intent is to refuse upgrades. |

Validation lives in `src/config/validation.rs::validate_upgrade_config`.

## Triggering an upgrade

From the manager UI — **Node detail → Upgrade** button (Phase 2). Manager-side surface gated on the `"upgrade"` capability bit, so older edges never see the control.

From a manager API call:

```
POST /api/v1/nodes/{id}/upgrade
{ "version": "0.45.4", "channel": "stable" }
```

The manager sends `command { type: "upgrade_binary", version, channel }` to the edge over WS, and forwards `command_ack` back to the caller. The ack carries one of:

* `success: true, data: { status: "staged", from_version, to_version, channel, variant, arch }` — staging completed, the edge is about to exit. The new binary will respawn within seconds.
* `success: false, error_code: <code>` — see the [event reference](events-and-alarms.md#remote-upgrade-upgrade) for the full list of failure modes.

Subsequent state changes flow through manager events:

| Event | Severity | Meaning |
|---|---|---|
| `upgrade_started` | info | Edge accepted the command, staging begins |
| `upgrade_downloaded` | info | Manifest verified, tarball SHA-256 matched |
| `upgrade_staged` | info | Symlink swapped — edge is draining for respawn |
| `upgrade_preflight_failed` | warning | The new binary did not start on this host, so it was not installed (step 9a); the node stays on its version. Also the ack's code, but the ack has usually outlasted the manager's 10 s wait by then |
| `upgrade_completed` | info | New binary stable for `boot_health_window_secs` of healthy beats |
| `upgrade_rolled_back` | critical | Boot watchdog reverted to previous version |

## Manual rollback

If the boot watchdog didn't fire (e.g. operator misconfiguration that the edge accepts but the *flows* don't), an operator can roll back manually:

```bash
sudo systemctl stop bilbycast-edge
sudo ln -sfn /opt/bilbycast/edge/versions/<old-version>/ /opt/bilbycast/edge/current.tmp
sudo mv -Tf /opt/bilbycast/edge/current.tmp /opt/bilbycast/edge/current
# Update state.json so the watchdog doesn't fight us next boot:
sudo jq '.current_version = "<old-version>" | .status = "stable" | .boot_attempts = 0' \
    /opt/bilbycast/edge/state.json > /tmp/state.json && \
    sudo mv /tmp/state.json /opt/bilbycast/edge/state.json
sudo systemctl start bilbycast-edge
```

## Disabling upgrades on a high-value site

Two options:

* **Soft disable**: `upgrades.enabled = false` in `config.json`. The edge rejects every `upgrade_binary` with `error_code: upgrade_disabled`.
* **Stage-but-don't-apply**: `upgrades.manual_only = true` — **not implemented, despite the name.** The edge downloads and verifies the tarball and then aborts before extracting it: nothing lands under `versions/`, `state.json` is untouched, and the `upgrade_binary` command is acked as a failure with `error_code: upgrade_staged_manual`. There is no SIGUSR1 apply path, so nothing on the node can finish the swap. To recover: clear `manual_only` **and restart the edge** — the coordinator snapshots the `upgrades` block at startup and `UpgradeCoordinator::set_config` has no callers, so a config push alone never reaches the running process — then re-issue the command. Nothing was persisted, so the sequence guard does not block the retry. Prefer the soft disable above unless you specifically want a node that verifies releases and throws them away.

Either way, the edge's compiled-in `ALLOWED_SIGNERS` allowlist still gates which signed releases it would accept — a compromised manager cannot install attacker-controlled bytes regardless of these flags.

## Verifying a release manually

A third-party security auditor can independently verify any bilbycast-edge release using only public information:

```bash
# Fetch manifest + bundle for the tag you want to audit.
curl -fsSL -O https://github.com/Bilbycast/bilbycast-edge/releases/download/v0.45.4/manifest.json
curl -fsSL -O https://github.com/Bilbycast/bilbycast-edge/releases/download/v0.45.4/manifest.sig.bundle

# Verify with an identity policy equivalent to the edge's (cosign's matcher, not the edge's code).
cosign verify-blob \
    --bundle manifest.sig.bundle \
    --certificate-identity-regexp 'https://github\.com/Bilbycast/bilbycast-edge/\.github/workflows/nightly-release\.yml@refs/tags/v.*' \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    manifest.json

# Cross-check the tarball you have on disk against the verified manifest.
jq -r --arg arch "x86_64-linux" --arg variant "full" \
    '.artefacts[] | select(.arch == $arch and .variant == $variant) | .sha256' \
    manifest.json
sha256sum bilbycast-edge-x86_64-linux-full.tar.gz
```

## Troubleshooting

* **`journalctl -u bilbycast-edge`** — service-level logs.
* **`/opt/bilbycast/edge/state.json`** — current upgrade state (status, boot_attempts, last_sequence).
* **Manager events page** — full lifecycle including the `error_code` for any failed staging attempt.
* **`cat /opt/bilbycast/edge/current` (resolved via `readlink -f`)** — confirms which version `current` points at.

If `state.json.status == "pending_health"` for longer than `boot_health_window_secs`, the edge is up but isn't authenticating to the manager. Check the manager URL, registration token / node secret, and TLS configuration.
