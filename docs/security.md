# Security model

This document is the trust model for bilbycast-edge as a whole, with particular focus on the remote-upgrade pipeline that lets a customer's manager install new versions of the edge binary on a node.

The operator-facing runbook for the upgrade pipeline lives in [`docs/upgrade.md`](upgrade.md). This document explains *why* the design is safe.

## Trust model in one paragraph

Each customer runs their own manager. The manager has authority over **scheduling** an upgrade (which node, when, which version), but never over **what code runs**. Bilbycast (Softside Tech) is the sole publisher of edge / sidecar binaries. The manager only ever names a `version` + `channel`. Every release is **Sigstore-keyless-signed** by the GitHub Actions workflow run that produced it: an ephemeral keypair signs `manifest.json`; an X.509 certificate from Sigstore's Fulcio CA binds that signature to the specific GitHub workflow run (`Bilbycast/<repo>` on a release tag); the signing event is logged in the public Rekor transparency log. Edges fetch the manifest + signature bundle, verify the certificate identity against a hardcoded allowlist, verify the Rekor entry, then trust the SHA-256 inside before downloading the tarball. **No long-lived signing key exists** — there is nothing to lose, steal, or rotate. Customers hold no key. A compromised customer manager can only tell edges to install a real, Sigstore-signed Bilbycast release; arbitrary code is not reachable. Any unauthorised release would leave a permanent, public, timestamped record in Rekor tied to the workflow run that produced it.

## Trust roots

The edge verifies against three pieces of trust. Only the third, and the TUF root the first two are fetched from, are compiled in:

1. **Sigstore Fulcio CA certificates** — from Sigstore's `trusted_root.json`, which the `sigstore` Rust crate fetches and verifies through Sigstore's TUF repository (`tuf-repo-cdn.sigstore.dev`) at every verification, walking Sigstore's signed root chain forward from the TUF root (`root.json`) embedded in the crate. The crate's embedded copy of `trusted_root.json` is used only while its hash matches the TUF-signed one. A key rotation therefore reaches a deployed edge without a new release; with no route to the TUF repository the trust root cannot load and the upgrade fails closed.
2. **Rekor public key** — same `trusted_root.json`, same TUF check.
3. **`ALLOWED_SIGNERS` identity allowlist** — Bilbycast-specific. Lives in [`src/upgrade/trust.rs`](../src/upgrade/trust.rs). Pins the OIDC issuer (`token.actions.githubusercontent.com`), the source repo (`Bilbycast/bilbycast-edge`), the workflow path (`.github/workflows/nightly-release.yml`), and the ref pattern (`refs/tags/v*`).

Updates to the identity allowlist land only when the release workflow path itself changes — essentially never.

## Threat model

| Threat | Defence |
|---|---|
| Compromised manager force-installs malicious code | Edge constructs URL deterministically; only `github.com/Bilbycast/*` accepted. Manager has no input on URL or hash. Manifest must verify under Sigstore (Fulcio cert + Rekor inclusion + identity allowlist) before any tarball is fetched. |
| Compromised manager force-installs known-vulnerable old release | Version monotonicity (`current - rollback_grace`, `min_version`) **and** manifest `sequence` must exceed the currently-installed one. |
| Compromised manager force-installs wrong channel | `allowed_channels` config; manifest carries `channel` and edge cross-checks. |
| Compromised (or older) manager force-installs another arch's or variant's build | The edge installs only its own `(arch, variant)`: a `target_arch` / `variant` naming another is refused before anything is fetched (`upgrade_arch_mismatch` / `upgrade_variant_mismatch`). Up to v0.118.0 both were obeyed, and a build the host could not load left the node down (bilbycast-edge#216). |
| A release that does not start on this host | The staged binary must answer `--help` with exit 0 within 30 s before `current` moves (`upgrade_preflight_failed`, nothing installed). The boot watchdog below cannot catch it: it runs inside the binary that does not start. |
| MITM on download | TLS to github.com with system roots (rustls + webpki-roots). Even with TLS broken, manifest signature would still need to verify against Sigstore. |
| Tampered tarball at rest on GitHub | SHA-256 inside the signed manifest must match the downloaded tarball. Tampering invalidates the signature. |
| Stolen GitHub release PAT / rogue org admin overwrites a release | Attacker can upload bytes but cannot produce a valid Sigstore signature without running a workflow on the Bilbycast repo. If they manage that, the workflow run + signing event is publicly logged in Rekor and tied to a specific commit / tag — forensically detectable, not silent. |
| Workflow run hijack (e.g. malicious PR triggering the release workflow) | Release workflow triggers only on `push` of a `v*` tag or a manual `workflow_dispatch` — a PR can trigger neither. Manual dispatch is gated by repository write access, **not** by a GitHub `environment` — no job in `nightly-release.yml`, in any other bilbycast-edge workflow, or in the manager / relay / sidecar release workflows declares one (the only `environment:` anywhere in the org is the `github-pages` deploy job on bilbycast-website, which signs nothing). The binding control is the Sigstore identity pin: `ALLOWED_SIGNERS` requires `ref_pattern = refs/tags/v*` ([`src/upgrade/trust.rs`](../src/upgrade/trust.rs)), so a run dispatched from a branch mints a `refs/heads/*` Fulcio SAN that every deployed edge rejects. |
| Build pipeline poisoned (legitimate signing of evil bytes via tampered source) | Out of scope at the upgrade-protocol layer — addressed by branch protection on `main`, required reviews, signed commits, restricted release-trigger workflows. The Rekor entry still records *which commit* was built, so post-incident attribution is exact. |
| Sigstore Fulcio root or Rekor pubkey compromised / rotated | The keys are not compiled in: the edge fetches them through Sigstore's TUF repository at every verification and trusts them only once TUF metadata, walked forward from the TUF root embedded in the binary, vouches for them — so Sigstore rotates or revokes a key there and deployed edges follow without a release. A network attacker cannot substitute keys (TUF signatures); an unreachable TUF repository fails the upgrade closed. |
| Crash-loop after upgrade | Boot watchdog flips symlink back to `previous` after `max_boot_attempts` failed boots — counted by the new binary itself, so only one that gets as far as running it (past command-line parsing and config load). |
| Power loss mid-stage | Atomic symlink rename + state.json fsync; partial extraction lives under `versions/<new>.partial/` and is GC'd on next boot. |
| Operator wants high-value site to refuse all auto-upgrades | `upgrades.enabled = false` — the edge rejects every `upgrade_binary` with `error_code: upgrade_disabled` before anything is downloaded. [^manual-only] |
| Detect unauthorised releases after the fact | Optional Rekor monitor: a small scheduled workflow polls Rekor for any signatures by Bilbycast workflow identities, cross-references against authorised tags, and pages on mismatch. Public log makes this a one-shot cron. |

[^manual-only]: `upgrades.manual_only = true` is **not** a working stage-then-approve control today. It verifies and downloads the tarball, then bails with `upgrade_staged_manual` *before* `apply::stage_new_version` runs, so nothing is staged — and no SIGUSR1 handler exists (`main.rs` installs SIGTERM and SIGINT only; `apply::manual_apply_pending` has no callers). Do not list it as a mitigation until the apply path is wired.

## Verifying a release manually

A third-party security auditor can independently verify any bilbycast-edge release using only public information — no insider knowledge required:

```bash
curl -fsSL -O https://github.com/Bilbycast/bilbycast-edge/releases/download/v0.45.4/manifest.json
curl -fsSL -O https://github.com/Bilbycast/bilbycast-edge/releases/download/v0.45.4/manifest.sig.bundle

cosign verify-blob \
    --bundle manifest.sig.bundle \
    --certificate-identity-regexp 'https://github\.com/Bilbycast/bilbycast-edge/\.github/workflows/nightly-release\.yml@refs/tags/v.*' \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    manifest.json
```

A successful verification proves:
* The manifest bytes were signed by a workflow run on the `Bilbycast/bilbycast-edge` repo.
* The signing workflow was the `nightly-release.yml` workflow.
* The signing was triggered by a release tag (`refs/tags/v*`).
* The signing event is recorded in Rekor — there is a permanent, timestamped public record of when the manifest was minted and which commit produced it.

This is the same verification the edge runs internally before installing any release.
