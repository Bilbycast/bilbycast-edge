# Installing bilbycast-edge

## Quick start (curl-pipe-bash)

For a fresh Linux node, the fastest path is the published installer
script. It downloads the latest signed release, verifies the Sigstore
signature, lays out `/opt/bilbycast/edge/`, creates the `bilbycast`
service user, installs the systemd unit, and registers the node with
your manager:

```bash
curl -fsSL https://github.com/Bilbycast/bilbycast-edge/releases/latest/download/install-edge.sh | \
    sudo bash -s -- \
        --manager wss://manager.example.com:8443 \
        --registration-token <token-from-manager-ui>
```

Optional flags: `--channel stable|nightly|beta`,
`--output-nics <nic1,nic2>` (enable SO_TXTIME wire pacing), `--upgrade-installer`
(refresh the script + service unit without touching config or installed
binaries), `--accept-self-signed` (see [Manager with a self-signed / untrusted
TLS cert](#manager-with-a-self-signed--untrusted-tls-cert)), and
`--variant default|full` (defaults to `full`). Note that `--variant` accepts
**only** those two names, and `--variant default` currently fails outright —
no `default` artefact is published, so the manifest lookup finds nothing. There
is no `--variant rockchip`; see [ARM Rockchip
SBCs](#arm-rockchip-sbcs-rk3568--rk3588--rkmpp-hardware-encode).

### What the installer does for you

`install-edge.sh` is the authoritative, idempotent deployment path — the same
script the project tests, and the same signed-artefact source the manager's
remote upgrade consumes. A single run on a fresh node performs **all** of the
following, so a standard node needs **no manual post-install steps**:

1. **Detects the CPU architecture** (`x86_64-linux` / `aarch64-linux`) and
   fails fast on anything else, then prints a **host OS + glibc advisory** —
   an early, clear warning when the host is older than the glibc 2.39 the
   release binaries need, instead of a cryptic linker abort at first start
   (advisory only; never blocks — silence with `BILBYCAST_SKIP_OS_CHECK=1`).
2. **Installs `cosign`** if absent (a pinned, checksum-verified version —
   pinning the tool that verifies your supply chain is deliberate; see
   [Troubleshooting](#troubleshooting--known-issues)) and **Sigstore-verifies**
   the release `manifest.json` against the compiled-in signer allowlist before
   trusting anything it points to.
3. **Downloads the release tarball**, verifies its SHA-256 against the signed
   manifest, and lays out `/opt/bilbycast/edge/` (`versions/<v>/`,
   `current →` symlink, `state.json`).
4. **Creates the `bilbycast` system user/group** and **adds it to the `video`,
   `render`, and `audio` groups** — required for GPU-based encode/decode
   (`/dev/dri/renderD*`) and the local-display output's ALSA device. Reconciled
   on every run, so it is correct even for a pre-existing user.
5. **Writes `/opt/bilbycast/edge/config.json`** with your `--manager` URL +
   `--registration-token` (loopback-only API on `127.0.0.1:8080`, auth off —
   the node is driven over the outbound manager WebSocket).
6. **Initialises `/opt/bilbycast/edge/secrets.json` to `{}`** (`0600`,
   bilbycast-owned). A 0-byte file would crash the edge at startup with
   `Failed to parse secrets file: EOF while parsing a value`; the edge rewrites
   it encrypted on first registration.
7. **Pins `BILBYCAST_MEDIA_DIR` + `BILBYCAST_REPLAY_DIR`** in
   `/etc/bilbycast/edge.env` to `/var/lib/bilbycast/edge/{media,replay}` and
   **creates those dirs** bilbycast-owned — so media-player uploads and replay
   recording work on first boot instead of failing `EACCES` against the service
   account's empty `$HOME`.
8. **Installs the systemd unit** and runs `systemctl enable --now
   bilbycast-edge` (plus the ETF-qdisc + PTP-helper units, dormant until you
   opt in).
9. **Polls `http://127.0.0.1:8080/health` for up to 60 s**, gated on
   `.manager.connected == true` — so "success" means *registered with the
   manager*, not merely "HTTP server up". On a registration timeout it prints
   the likely cause and exits 0 (not a misleading failure).

**Resulting on-disk layout:**

| Path | Contents | Perms |
|---|---|---|
| `/opt/bilbycast/edge/current/` | running binary + bundled `packaging/` | — |
| `/opt/bilbycast/edge/config.json` | operational config (manager URL, token) | `0640` |
| `/opt/bilbycast/edge/secrets.json` | encrypted secrets (`{}` until registration) | `0600` |
| `/etc/bilbycast/edge.env` | systemd `EnvironmentFile` (dirs, `RUST_LOG`, tuning) | `0640` |
| `/var/lib/bilbycast/edge/{media,replay}` | media-player library + replay store | bilbycast-owned |

**Re-running is safe.** A bare re-run on an already-installed node short-circuits
(`Already installed … use --upgrade-installer`) and changes nothing. Pass
`--upgrade-installer` to refresh the install script + systemd unit and
re-reconcile the groups without touching `config.json` or `secrets.json`. It
also installs the **latest release** if this node does not have it yet and
points `current` at it, so restart the service afterwards
(`sudo systemctl restart bilbycast-edge`) to run it — this is the manual
upgrade path, and the only one for an edge on v0.114.0 or older, whose
manager-driven upgrade refuses every release (see [upgrade.md](upgrade.md)).
Otherwise advance the binary from the manager UI's Upgrade button. One
nuance on the `BILBYCAST_MEDIA_DIR` / `REPLAY_DIR` env pins: they're written on a
**fresh** install, and a re-run via `--upgrade-installer` **adds** them only if
your `edge.env` has no media/replay setting at all (healing a node installed
before the pins existed). A path you've already set is never overwritten.

### Manager with a self-signed / untrusted TLS cert

The edge connects to the manager over `wss://` and validates its certificate
against the public CA roots. For a **lab or dev** manager using a self-signed
cert, pass `--accept-self-signed`:

```bash
curl -fsSL https://github.com/Bilbycast/bilbycast-edge/releases/latest/download/install-edge.sh | \
    sudo bash -s -- \
        --manager wss://manager.lab.internal:8443 \
        --registration-token <token-from-manager-ui> \
        --accept-self-signed
```

This writes both halves of the safety guard the edge requires —
`manager.accept_self_signed_cert = true` in `config.json` **and**
`BILBYCAST_ALLOW_INSECURE=1` in `/etc/bilbycast/edge.env` — so the node
registers without hand-patching after install.

> **Security:** `--accept-self-signed` disables **all** certificate validation,
> exposing the manager link to man-in-the-middle attacks. Use it only on
> trusted lab networks. For production behind a private CA, install the CA in
> the system trust store instead; to pin a specific cert, set
> `manager.cert_fingerprint` (SHA-256) — both keep validation on.

The installer's post-start check waits up to 60 s for the node to *register*
(not merely for the local HTTP server to answer). If the service is running but
registration hasn't completed in that window, it exits 0 with the manager-link
state and the likely cause (expired token, unreachable manager URL, or an
untrusted cert needing `--accept-self-signed`) rather than a misleading failure.

Once registered, the manager UI's per-node **Upgrade** button drives
future upgrades remotely — see [`docs/upgrade.md`](upgrade.md) for the
full lifecycle and trust model, and [`docs/security.md`](security.md)
for the threat model behind the Sigstore-keyless signing the installer
verifies.

The remainder of this document covers the manual install path
(air-gapped sites, sites that prefer to manage systemd themselves, and
operators who want to inspect every step before running it).

---

## Manual install

The release workflow publishes only the **full** variant as a prebuilt
artefact — three tarballs per tag: `*-x86_64-linux-full`,
`*-aarch64-linux-full`, and the Rockchip `*-aarch64-linux-rockchip`. The
full binary is an AGPL + GPL combined work bundling every software /
hardware video codec backend:

| Artefact | H.264 / H.265 transcoding | Licence of binary |
|---|---|---|
| **`*-linux-full`** (x86_64 + aarch64) | Yes (libx264 + libx265 + NVENC + VAAPI; QSV on x86_64 only — Intel iGPU is x86_64-only) | AGPL-3.0-or-later combined work (bundles GPL-2.0+ libx264 / libx265) |
| **`*-aarch64-linux-rockchip`** | Yes, via the Rockchip VPU (`h264_rkmpp` / `hevc_rkmpp`, 8-bit 4:2:0) + x264 / x265 CPU fallback | AGPL-3.0-or-later combined work |

There is **no prebuilt `*-linux` (AGPL-only, no-encoder) artefact**. That
default feature set is still fully buildable, but only
[from source](#building-from-source) (`cargo build --release`) — it is
never published for download. `install-edge.sh` fetches the full variant
for your architecture automatically. See
[README.md](../README.md#choosing-a-release-binary) for the full
picture.

---

## Linux system prerequisites

What to install on a Linux host before running or building bilbycast-edge,
broken down by release variant and architecture. Tested on Ubuntu 24.04 LTS
(glibc 2.39+); equivalent packages exist on Debian 12+.

> **Kernel tuning:** the installer drops
> `/etc/sysctl.d/90-bilbycast-edge.conf` (from
> `packaging/90-bilbycast-edge.conf`) setting
> `net.core.rmem_max = 67108864` — the `SO_RCVBUF` ceiling the
> ST 2110-20 ingest needs for burst headroom at uncompressed-video
> rates (distro defaults clamp it to 4 MB ≈ 8 ms at 2160p50) — and
> `net.core.wmem_max = 67108864`, the matching `SO_SNDBUF` ceiling. Manual
> installs should apply the same file; see
> [st2110.md → Host kernel tuning](st2110.md#host-kernel-tuning-receive-side).
>
> Every UDP / RTP socket the edge opens *itself* — unicast input,
> multicast input and output alike — requests a 4 MiB `SO_SNDBUF`, and
> every socket a tunnel carries datagrams on (the native-UDP carrier
> facing the relay or peer, the direct-mode listener, the loopback bridge
> and both QUIC endpoints) requests 32 MiB in each direction. Each reads
> the value back and the edge warns once per process per direction when
> the kernel clamped it:
>
> ```
> SO_SNDBUF clamped by the kernel: requested 4194304 bytes, got 212992.
> Raise net.core.wmem_max (e.g. `sysctl -w net.core.wmem_max=4194304`). ...
> ```
>
> (Truncated — the real line continues with the bursty-loss note and the
> `RUST_LOG=debug` hint repeated below. Whichever socket is clamped first
> names its own request, so `requested` reads 4194304 or 33554432.) Only
> SRT and RIST sockets are opened by their own stacks and bypass this
> code; they never produce the warning but still benefit from the raised
> ceilings.
>
> The distro default `net.core.wmem_max` is 212992 bytes, so on a host
> without the drop-in that warning fires as soon as a UDP output or a
> tunnel starts. Undersized buffers surface as bursty loss under load
> rather than as an error. An install made before the drop-in carried
> `wmem_max` can add the line by hand:
>
> ```bash
> echo 'net.core.wmem_max = 67108864' | sudo tee -a /etc/sysctl.d/90-bilbycast-edge.conf
> sudo sysctl --system
> ```
>
> `RUST_LOG=debug` turns the once-per-process warning into per-socket
> detail if you need to know which socket was clamped.

### Default (from-source) build — runtime

This applies only to a default-feature binary you build yourself
(`cargo build --release`) — there is no published `*-linux` artefact. The
default binary statically bundles SRT, AAC (fdk-aac), and the FFmpeg
video decoder used for thumbnails. It also includes the **local-display
output** (`display` Cargo feature, HDMI / DisplayPort + ALSA confidence
monitor playout), which dynamically links libasound2 at runtime
(`drm-rs` is pure-Rust ioctls over `/dev/dri/cardN`, and connector
enumeration walks `/sys/class/drm` via std::fs — neither libdrm nor
libudev are in the link graph):

```bash
sudo apt-get update
# Ubuntu 24.04+: the package was renamed to libasound2t64 (time_t
# transition). On Ubuntu 22.04 / Debian 12 / older the name is plain
# libasound2.
sudo apt-get install -y libasound2t64 || sudo apt-get install -y libasound2
```

This library is part of every modern Linux base install and already
present on Ubuntu / Debian / Fedora / Arch by default. On a strictly
headless server with no `/dev/dri/cardN` it causes no runtime
side-effects — `enumerate_displays()` returns empty, the `"display"`
capability isn't advertised on the WS heartbeat, and the manager UI
hides the option per-node. To run a confidence monitor, plug an HDMI /
DisplayPort cable into the box and configure a `display` output via
the manager.

### Full variant (`*-linux-full`) — runtime

The full binary **statically links libx264 + libx265** (the software
H.264 / HEVC encoders), so it needs **no `libx264` / `libx265` runtime
package** and is *not* tied to any distro's ABI-versioned
`libx264.so.<build>` / `libx265.so.<build>` SONAME. Those SONAMEs are the
upstream build number and bump on every distro release — Ubuntu 24.04
ships `libx264.so.164` / `libx265.so.199`, 26.04 ships `.165` / `.215`,
which are ABI-incompatible (x264 even bakes the build number into its
exported symbol names, so a soname symlink fails too) — so a
dynamically-linked build only runs on the exact release it was built on.
Static linking removes that fragility entirely.

NVENC (NVIDIA) and NVDEC `dlopen()` the proprietary driver at runtime, so
they add no link-time dependency either.

The libraries that **do** remain dynamically linked all have **stable
major SONAMEs** (`.2`) that don't churn across distro releases, so the
plain package name resolves on Ubuntu 22.04 → 26.04+:

**All architectures — VAAPI HW encode/decode + the display output:**

```bash
sudo apt-get update
# libasound2: Ubuntu 24.04+ renamed it libasound2t64 (time_t transition).
sudo apt-get install -y libva2 libva-drm2 libasound2t64 \
  || sudo apt-get install -y libva2 libva-drm2 libasound2
```

> The `curl … | install-edge.sh` bundle installs these automatically for
> the variant it lays down; the list above is for plain tarball installs.
> A working VAAPI *driver* (`mesa-va-drivers` for AMD, `intel-media-va-driver`
> for Intel) is still needed to actually *use* VAAPI — without it the
> runtime probe just skips the backend; the binary still starts.

**x86_64 only — Intel QuickSync (QSV):**

```bash
sudo apt-get install -y libvpl2 intel-media-va-driver-non-free
# (or `intel-media-driver` for the open-source upstream variant)
sudo usermod -aG render "$USER"
# log out + back in for the group change to take effect
```

> Installed with `install-edge.sh`? The `bilbycast` **service** user is already
> added to `video` / `render` / `audio` on every run — this `usermod` is only
> needed when you run the binary **manually** as your own login user.

QSV needs a 5th-gen (Broadwell) Intel Core CPU or newer for H.264; HEVC
needs 7th-gen (Kaby Lake) or newer.

**Both architectures — NVIDIA NVENC:**

No apt packages required. The binary `dlopen`s `libnvidia-encode.so.1`,
which ships with the proprietary NVIDIA driver. Install the driver via
your distribution's standard mechanism (e.g. `nvidia-driver-550` on
Ubuntu) and reboot once.

**Both architectures — SDI (Blackmagic DeckLink):**

SDI capture + playout is included in a full artefact **only when that
release was built with the `DECKLINK_SDK_TOKEN` secret present** — the SDK
headers are EULA-gated and checked out at build time. If the token is
absent the workflow prints a warning, strips the `sdi-decklink` feature,
and the build **continues**, producing a full artefact with no SDI (the
most recent release shipped this way for exactly this reason). When SDI
*is* compiled in it behaves exactly like NVENC: no apt packages, no
link-time dependency, autodetected at runtime. The edge `dlopen`s
`libDeckLinkAPI.so` at boot and enumerates cards. On a host with no
DeckLink card — or no Desktop Video installed, or a build without the SDI
feature — the probe finds nothing, the `sdi-decklink` capability never
reaches the manager, and the manager UI hides the SDI input / output types
for that node. The binary starts and runs normally either way. To
guarantee SDI, build from source with the `sdi-decklink` feature (below).

To *use* SDI, install Blackmagic **Desktop Video** (the kernel driver plus
`libDeckLinkAPI.so`) from
<https://www.blackmagicdesign.com/support/> — search "Desktop Video",
pick the Linux package for your distro — then reboot and restart the edge.
No bilbycast reinstall or reconfiguration is needed; SDI appears on the
next boot probe. Under the packaged systemd unit the card's device nodes
must also be on the unit's `DeviceAllow=` list. The unit grants
`/dev/blackmagic/io0`…`io7` and `dv0`…`dv7`, but a manager-driven upgrade
never replaces the unit, so a host installed with v0.116.0 or earlier grants
only `io0`…`io7` and a single-channel card (`dvN`) enumerates nothing. See
[sdi.md Checklist C](sdi.md#checklist-c--grant-the-device-nodes-under-systemd);
the boot log's `sdi.decklink` warning names any node it cannot open.

```bash
# Verify Desktop Video is present and the card is visible before
# expecting SDI in the manager:
ldconfig -p | grep -i decklink        # libDeckLinkAPI.so must resolve
lsmod | grep -i blackmagic            # kernel driver loaded
```

> Desktop Video's kernel module is tied to your running kernel — after a
> kernel upgrade, Blackmagic's DKMS package rebuilds it on boot. If SDI
> silently disappears after an unattended upgrade, check `lsmod` first.

Per-port signal / genlock / raster status for every fitted card rides the
health payload (`sdi_devices[]`) and renders in the manager UI, so a
pulled cable is visible without shelling into the node. Config reference,
events, and telemetry: [`sdi.md`](sdi.md).

### Building from source — additional prerequisites

In addition to whichever runtime set above matches your variant, building
from source needs the base toolchain plus Rust. The default build also
needs the local-display dev header (`libasound2-dev`) since the
`display` feature is on by default in every release variant:

```bash
sudo apt-get update
sudo apt-get install -y build-essential cmake make clang \
                        libclang-dev pkg-config libssl-dev g++ \
                        libasound2-dev nasm

# Rust toolchain
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

The full variant additionally needs the encoder development headers. The
build **statically links libx264 + libx265** (so the resulting binary has
no `libx264.so` / `libx265.so` runtime dependency):

```bash
# x265: libx265-dev ships libx265.a (multilib 8/10/12-bit) — statically
# linked directly. libnuma-dev satisfies x265's `-lnuma` at static link.
sudo apt-get install -y libx265-dev libnuma-dev

# x264: Debian/Ubuntu's libx264-dev ships only libx264.so (no .a), so build
# a static libx264.a from source and put its prefix on PKG_CONFIG_PATH.
# build.rs prefers a static libx264.a; if none is found it falls back to a
# DYNAMIC link and prints a loud warning (the binary then won't run on a
# distro with a different x264 build — see "Full variant runtime" above).
git clone --depth 1 https://code.videolan.org/videolan/x264.git /tmp/x264
( cd /tmp/x264 && ./configure --prefix="$HOME/x264-static" \
    --enable-static --enable-pic --disable-cli && make -j"$(nproc)" && make install )
export PKG_CONFIG_PATH="$HOME/x264-static/lib/pkgconfig:$PKG_CONFIG_PATH"

# x86_64 only: Intel oneVPL (QSV)
sudo apt-get install -y libvpl-dev

# NVENC headers — Ubuntu 24.04 doesn't package nv-codec-headers, so
# install from source, pinned to a tag the vendored FFmpeg n9.0.3's configure accepts:
git clone --depth 1 --branch n12.2.72.0 \
  https://github.com/FFmpeg/nv-codec-headers.git /tmp/nv-codec-headers
sudo make -C /tmp/nv-codec-headers PREFIX=/usr/local install
```

The full variant also compiles in SDI (`sdi-decklink`), which needs the
Blackmagic DeckLink SDK **headers** at build time. The SDK is EULA-gated
and cannot be vendored or downloaded unattended, so it is **not** part of
the `video-encoders-full` composite — a plain
`cargo build --features video-encoders-full` needs no SDK and builds
exactly as before. Add SDI explicitly when you want it:

```bash
# One-time: download the "Desktop Video SDK" from
# https://www.blackmagicdesign.com/support/ and accept the EULA.
# DECKLINK_SDK_DIR is the directory holding BOTH DeckLinkAPI.h and
# DeckLinkAPIDispatch.cpp — that is the SDK's Linux/include.
export DECKLINK_SDK_DIR="$HOME/Blackmagic_DeckLink_SDK/Linux/include"
cargo build --release --features "video-encoders-full display sdi-decklink"
```

Only the headers are needed: `libDeckLinkAPI.so` is `dlopen`ed at runtime
by Desktop Video, so the build host needs no card and no driver. Without
`DECKLINK_SDK_DIR` the build fails fast with a message naming the
variable — `libdecklink-sys/build.rs` refuses rather than silently
dropping the feature.

This matches the package set the GitHub Actions release workflow uses to
build the `*-linux-full` artefacts. The workflow checks the SDK headers out
of a private repository via the `DECKLINK_SDK_TOKEN` secret **when it is
configured** — but if that secret is absent the workflow drops the
`sdi-decklink` feature and the build continues, so a published full release
does **not** necessarily contain SDI. Build from source with the feature
(above) when you need that guarantee.

### ARM Rockchip SBCs (RK3568 / RK3588) — RKMPP hardware encode

Rockchip boards (NanoPi R5S/R6S, Orange Pi 5, Radxa Rock 5B, …) have an
on-chip VPU reachable through the Rockchip **Media Process Platform (MPP)**.
Building with `--features video-encoder-rkmpp` adds the `h264_rkmpp` /
`hevc_rkmpp` FFmpeg encoders (both **8-bit 4:2:0 only**).

**Prefer the prebuilt binary — but install it by hand.** The release matrix
publishes a dedicated `bilbycast-edge-aarch64-linux-rockchip.tar.gz` artefact
with rkmpp already compiled in (plus x264 / x265 CPU fallback for 10-bit /
4:2:2, and the RGA transfer path). **`install-edge.sh` cannot fetch it**: its
`--variant` whitelist accepts only `default | full`, it detects nothing about
Rockchip, and it defaults to `full` — so a curl-pipe-bash install on an
RK3568/RK3588 board lands the generic `aarch64-linux-full` binary, with no
RKMPP and no RGA. Nothing warns you — the only trace is the `Variant : full`
line and the `aarch64-linux-full` tarball name in the download log. Fetch the
`-rockchip` tarball and lay it out yourself ([Manual install](#manual-install)).
Once the node *is* running the rkmpp build, remote upgrade does the right
thing on its own — the binary reports variant `rockchip`
(`src/upgrade/mod.rs::default_variant`) and the manager selects the matching
artefact. Build from source only when you need a custom feature set.

**Building from source.** rkmpp links `librockchip_mpp` (>= 1.3.8) via
pkg-config. The build needs that userspace dev package present, but **not** the
VPU itself — `/dev/mpp_service` is a *runtime* dependency, so a native aarch64
build works on any aarch64 host with `librockchip-mpp-dev` (a Rockchip board is
the obvious choice, but not required just to compile). There is no
`rockchip_mpp` on x86_64, so a plain x86 build is not possible without an
aarch64 sysroot carrying the MPP libs.

```bash
# Rockchip BSP dev packages (ship rockchip_mpp.pc >= 1.3.8) + libdrm
sudo apt-get install -y librockchip-mpp-dev libdrm-dev nasm cmake clang pkg-config

# Build on the board:
cd bilbycast-edge && cargo build --release --features video-encoder-rkmpp

# Runtime: the running user must be able to open the MPP kernel node.
ls -l /dev/mpp_service            # expect root:video 0660 (or 0666)
sudo usermod -aG video bilbycast  # then restart the service
```

At runtime the edge probes `avcodec_open2("h264_rkmpp")` and only advertises
`video-encoder-rkmpp` on `HealthPayload.capabilities` when the VPU opens. If
`/dev/mpp_service` exists but the probe fails, the startup log names the
likely cause (user not in `video`, or `librockchip_mpp < 1.3.8`).

**Under the packaged systemd service, group membership alone is not
enough** — same caveat as the NVIDIA/NVENC section above. `bilbycast-edge.service`
sandboxes the process with `DeviceAllow=` cgroup rules, which restrict device
access by kernel device class regardless of file permissions or group
membership. Rockchip's MPP device registers under its own char-major class —
`241 mpp_service` in `/proc/devices` — entirely separate from `drm`, so a
unit that doesn't explicitly allow it blocks RKMPP even with `/dev/mpp_service`
world-writable and the user correctly in `video`: `avcodec_open2` fails with
`Failed to initialize MPP context (-1)`. The unit installed by `install-edge.sh`
already includes `DeviceAllow=/dev/mpp_service rwm` (the path form — `mpp_service`
has its own dedicated major so the `char-mpp_service` class form also resolves,
but the path form is used for consistency with the unit's `/dev/rga` rule, which
*requires* the path form since RGA is a `misc`-class device shared with many
unrelated drivers). If you're running a custom unit or one built before this
was added, add:

```ini
DeviceAllow=/dev/mpp_service rwm
```

then `sudo systemctl daemon-reload && sudo systemctl restart bilbycast-edge`.

**`/dev/rga` needs the same treatment.** The `*-aarch64-linux-rockchip`
artefact also carries `rga-transfer` — the hardware DRM_PRIME→sysmem copy on
the local-display path (see the feature-flag rundown in
[`supported-protocols.md`](supported-protocols.md)). It opens `/dev/rga` at
runtime. The packaged unit already carries `DeviceAllow=/dev/rga rwm`, and
here the path form is not a style choice: RGA is a `misc`-class device, and
`DeviceAllow=char-rga rwm` was confirmed on an RK3588 board to leave
`/dev/rga` open()s failing `EPERM` while systemd accepted the directive
without complaint. A custom or pre-existing unit that omits the rule loses
the acceleration silently — the display path falls back to FFmpeg's CPU
`mmap`+`memcpy`:

```ini
DeviceAllow=/dev/rga rwm
```

**Headless hardening — mask sleep targets on BSP desktop images.** The
FriendlyELEC / vendor Ubuntu BSP images ship a full GNOME desktop whose
default power policy suspends the machine after inactivity. On a headless
edge node this looks like an unexplained shutdown: the suspend kills
`bilbycast-edge` and it does not recover on resume. Mask the sleep targets
once after provisioning:

```bash
sudo systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target
```

---

## Running a pre-built binary

### Ubuntu 22.04+ / Debian 12+ (x86_64 or aarch64)

Replace `vX.Y.Z`, `<org>` and the architecture suffix below to match
the GitHub Release you want (`x86_64` or `aarch64`).

Only the **full** variant is published as a tarball — there is no
`*-linux` download, so the URL below always ends in `-full.tar.gz`.
libx264 / libx265 are statically linked into it, so **no
codec runtime packages are required**. Install the remaining
stable-SONAME runtime libraries (HW-accel + display); NVENC works
automatically on NVIDIA hosts with just the driver:

```bash
sudo apt update
sudo apt install libva2 libva-drm2 libasound2t64 \
  || sudo apt install libva2 libva-drm2 libasound2
sudo apt install libvpl2     # x86_64 only — Intel QSV

VER=vX.Y.Z
ARCH=x86_64   # or aarch64

curl -LO https://github.com/<org>/bilbycast-edge/releases/download/${VER}/bilbycast-edge-${VER#v}-${ARCH}-linux-full.tar.gz
tar xzf bilbycast-edge-${VER#v}-${ARCH}-linux-full.tar.gz
cd bilbycast-edge-${VER#v}-${ARCH}-linux-full
./bilbycast-edge --config /path/to/config.json
```

> **Ubuntu 26.04+ note.** Earlier releases dynamically linked libx264 /
> libx265, which broke on each new Ubuntu LTS because the ABI-versioned
> `libx264.so.<build>` / `libx265.so.<build>` SONAME bumps every release
> (24.04 `.164` / `.199` → 26.04 `.165` / `.215`, ABI-incompatible). The
> current full binary statically links both, so this class of failure is
> gone — you no longer need to hunt for a matching `libx264-NNN` package
> or pull an older one from a previous release's pool. The packages above
> all carry stable `.2` SONAMEs available on every supported Ubuntu /
> Debian release.

Verify checksums:

```bash
sha256sum -c bilbycast-edge-${VER#v}-${ARCH}-linux-full.tar.gz.sha256
```

### Other Linux distributions

The binaries are built on Ubuntu 24.04 and require glibc 2.39+. For
older distributions (CentOS 7/8, Ubuntu 20.04), build from source
— see below.

### macOS / Windows

Pre-built binaries are not yet provided for these platforms. Build
from source.

### Running on an NVIDIA host (NVENC)

The `*-full` binary compiles in the FFmpeg → NVENC bridge. At runtime
it `dlopen`s **`libnvidia-encode.so.1`** and **`libcuda.so.1`**, both
of which ship inside the NVIDIA proprietary driver — there is **no
separate package** for the encoder itself.

#### What you need installed

| Component | Package | Why |
|---|---|---|
| NVIDIA proprietary driver | `nvidia-driver-XXX` (Ubuntu) or `nvidia-driver` (Debian non-free) | Ships `libnvidia-encode.so.1`, `libcuda.so.1`, the GPU kernel module |
| User device access | membership in the `video` group (auto-handled by the driver) | `/dev/nvidia*` permissions |

The Nouveau open-source driver does **not** support NVENC — only the
proprietary driver exposes the NVENC engine.

```bash
# Ubuntu 22.04 / 24.04 — install the recommended driver branch
sudo ubuntu-drivers autoinstall
# or pin a specific branch:
sudo apt install nvidia-driver-580        # desktop / workstation
sudo apt install nvidia-driver-580-server # headless servers
sudo reboot                                # required after first install

# Debian 12+ — non-free repo must be enabled
sudo apt install nvidia-driver
sudo reboot
```

Verify the install reached userspace:

```bash
nvidia-smi                                          # should list the GPU
ldconfig -p | grep -E 'libnvidia-encode|libcuda\.'  # both should appear
```

To use NVENC in a flow config, set `codec: "h264_nvenc"` or
`"hevc_nvenc"` on the `video_encode` block:

```json
"video_encode": {
  "codec": "h264_nvenc",
  "bitrate_kbps": 4000,
  "preset": "medium"
}
```

On a host without an NVIDIA driver, select `codec: "x264"` or
`"x265"` instead. The same binary supports every compiled-in
encoder; the choice is per-flow.

#### cgroup device access under the packaged systemd unit

Adding the running user to the `video` group is **necessary but not
sufficient** when the edge runs under `packaging/bilbycast-edge.service`.
The hardened unit carries `DeviceAllow=` rules, and any `DeviceAllow=`
entry implicitly switches the service's `DevicePolicy` to `closed` — the
cgroup device controller then denies every node not on the allow-list,
regardless of file permissions or group membership. The unit therefore
allow-lists the NVIDIA CUDA compute char classes alongside the DRM /
ALSA ones:

```ini
DeviceAllow=char-nvidia rwm
DeviceAllow=char-nvidia-frontend rwm
DeviceAllow=char-nvidia-uvm rwm
```

`char-nvidia` covers `/dev/nvidia0`… and `/dev/nvidiactl` (both are
char-major 195); `char-nvidia-frontend` is the same major under its
legacy `/proc/devices` group name, present on the proprietary / 470xx
branches; `char-nvidia-uvm` is the CUDA unified-memory node
(`/dev/nvidia-uvm`). The display-only `char-nvidia-modeset` class is not
required for NVENC / NVDEC. If you run the edge under your own unit or a
drop-in, replicate these lines or NVENC fails at session create with a
permission error even though `nvidia-smi` works. Keep each rule on its
own line with no trailing comment — systemd parses a `#` after the value
as part of the device-rights token and silently drops the rule.

> **`NoNewPrivileges=true` + `/dev/nvidia-uvm`.** The packaged unit sets
> `NoNewPrivileges=true`, which blocks the setuid `nvidia-modprobe`
> helper that the CUDA runtime uses to lazily create `/dev/nvidia-uvm`
> on first use. On a host that does not otherwise bring the UVM node up,
> it will be **absent** when the edge starts and NVENC fails despite the
> `DeviceAllow=` rules above. Ensure the node exists before start by
> enabling `nvidia-persistenced`:
> ```bash
> sudo systemctl enable --now nvidia-persistenced
> ```
> or preload the kernel module so the device is created at boot:
> ```bash
> echo nvidia_uvm | sudo tee /etc/modules-load.d/nvidia-uvm.conf
> ```

### Running on an Intel host (QuickSync / QSV)

The `*-x86_64-linux-full` binary also compiles in the FFmpeg →
oneVPL bridge for Intel QuickSync — covering both the QSV **encoder**
(per-flow `codec: "h264_qsv"` / `"hevc_qsv"`) and the QSV
**decoder** (the local-display output's `hw_decode: "qsv"` path).
The `*-aarch64-linux-full` binary does **not** include QSV — Intel
iGPUs are x86_64-only.

#### What you need installed

oneVPL is a thin **dispatcher** library — it contains zero GPU
encoding code. It `dlopen`s an Intel-shipped *backend* runtime at
session create. Without a backend installed, the dispatcher returns
`MFX_ERR_NOT_FOUND` (-9) and the encoder fails to open. You need
**all three** of the following on the host:

| Component | Package | Why |
|---|---|---|
| oneVPL dispatcher | `libvpl2` | Implements `MFXLoad`. Linked dynamically by the binary. |
| Intel VPL GPU runtime | **`libmfx-gen1.2`** | The actual hardware encoder backend (`libmfx-gen.so.1.2`). Without this, MFX has nothing to dispatch to. **This is the most-commonly-missed package.** |
| Intel media VAAPI driver | `intel-media-va-driver-non-free` (or `intel-media-va-driver` for the open-source build) | Provides `iHD_drv_video.so` for the VAAPI fallback path that `libmfx-gen` falls back on for some pixel-format conversions and zero-copy paths. |

```bash
sudo apt update
sudo apt install libvpl2 libmfx-gen1.2 intel-media-va-driver-non-free
sudo usermod -aG render "$USER"
# log out + back in for the group change to take effect
```

> Installed with `install-edge.sh`? The `bilbycast` **service** user is already
> in `video` / `render` / `audio`; the `usermod` above is only for running the
> binary **manually** as your own login user.

Verify:

```bash
ls /usr/lib/x86_64-linux-gnu/libmfx-gen.so.1.2   # must exist
ls /usr/lib/x86_64-linux-gnu/dri/iHD_drv_video.so # must exist
ls /dev/dri/                                      # should list card* + renderD*
vainfo 2>/dev/null | head -20                     # optional: confirms VAAPI sees the iGPU
```

To use QSV in a flow config, set `codec: "h264_qsv"` or
`"hevc_qsv"` on the `video_encode` block:

```json
"video_encode": {
  "codec": "h264_qsv",
  "bitrate_kbps": 4000,
  "preset": "medium"
}
```

QSV requires a 5th-gen (Broadwell) or newer Intel Core CPU for
H.264; HEVC requires 7th-gen (Kaby Lake) or newer. On a host
without an Intel iGPU + media driver, select `codec: "x264"` /
`"x265"` (or `"h264_nvenc"` / `"hevc_nvenc"` if NVIDIA is also
present) instead.

#### Why the runtime libraries are mandatory

Both NVENC and QSV are **dispatcher architectures**: the encoder
implementation that actually programs the GPU lives in vendor-shipped
runtime libraries (`libnvidia-encode.so.1` for NVENC,
`libmfx-gen.so.1.2` for QSV). bilbycast cannot statically link them
in — they are GPU-architecture-specific binaries that Intel and
NVIDIA distribute as part of their driver stacks. This is the same
model OBS, GStreamer, FFmpeg, and every other QSV/NVENC consumer
follows.

If you skip the runtime install, hardware encoding fails at session
creation; CPU encoding (`x264` / `x265`) continues to work because
those libraries are statically linked into the `*-full` binary.

---

## Wire pacing

PCR-anchored / PTP-raster-anchored wire emission runs on every output
that owns a UDP socket directly: UDP, RTP (single-leg, FEC, 2022-7
dual-leg), 302M, ST 2110-20/-23/-30/-31/-40. SRT, RIST, RTMP, HLS,
CMAF, and WebRTC are unchanged — they have their own protocol-layer
pacing.

**The default release tier is `clock_nanosleep` on a SCHED_FIFO thread
(tier 4 below) — no qdisc, no PTP, no HW-PTP NIC, no env var required.**
That path handles compressed TS through at least 2 Gbps with sub-3 ms
PCR_AC max on commodity Linux. The kernel-paced **`SO_TXTIME` + ETF
qdisc** path (tiers 1–2) is opt-in via `BILBYCAST_ENABLE_TXTIME=1` and
only worth enabling for ST 2110-21 narrow profile, T-STD-strict
contribution receivers (Appear X10 / Cobalt 9202 / Cisco D9824 with
`PCR_AC` alarms enabled), or sustained CPU contention pushing tier-4
p99 above ~30 ms.

| Tier | Mechanism | Inter-packet jitter | Requires |
|---|---|---|---|
| 1 | SO_TXTIME + ETF qdisc + NIC HW offload | Sub-µs | Linux ≥ 4.19, ETF qdisc, PTP-disciplined HW-PTP NIC, `CAP_NET_ADMIN`, `BILBYCAST_ENABLE_TXTIME=1` |
| 2 | SO_TXTIME + software ETF qdisc | ~1–10 µs | Linux ≥ 4.19, ETF qdisc, `CAP_NET_ADMIN`, `BILBYCAST_ENABLE_TXTIME=1` |
| 4 ⭐ | `clock_nanosleep` on SCHED_FIFO | ~50–500 µs typical, ms-tail under load | systemd unit (`LimitRTPRIO=99`). **Default — no setup required.** |
| 5 | `clock_nanosleep` on SCHED_OTHER | ~1–5 ms | None — non-Linux, or Linux without the SCHED_FIFO grant |

Tier is logged on every output startup
(`wire-emit '<id>': starting (anchor=..., tier=...)`)
and surfaced on `OutputStats.wire_pacing_tier`.

The pre-2026-05-16 default of "try SO_TXTIME first, fall back to
clock_nanosleep" was reverted. On a host without ETF qdisc the kernel
accepts the `SO_TXTIME` setsockopt and the `SCM_TXTIME` cmsg silently
but emits each packet immediately on `sendmsg`, so the wire-emit thread
degenerated into a producer-paced loop while telemetry still reported
tier `so_txtime`. The inverted default removes that silent-degradation
trap.

### Enabling the SO_TXTIME tier (opt-in, four steps)

Only do this if you have one of the cases above. Enabling SO_TXTIME
without the full prerequisite stack produces *silent degradation*
worse than the default.

**Step 1: install the ETF qdisc on the egress NIC**

```bash
sudo bash packaging/setup-etf-qdisc.sh enp1s0   # name your egress NIC
```

The script installs `mqprio` at root + `etf clockid CLOCK_TAI delta
200000 offload skip_sock_check on` on the prioritized class. `offload`
enables NIC HW pacing on supported NICs (Mellanox CX-6/CX-7, Intel
E810, Intel i210); falls back to software ETF (~1–10 µs jitter) on
unsupported ones. `skip_sock_check on` is non-negotiable — without it
ARP / DHCP / ssh / every default UDP socket on the host gets dropped
at the qdisc.

Verify:

```bash
tc -s qdisc show dev enp1s0    # look for "etf" in the output
```

**Step 2: persist the qdisc across reboots via the shipped systemd
unit**

The one-shot `tc` call doesn't survive a reboot. Install the templated
`bilbycast-etf-qdisc@.service` so the qdisc lands at boot before the
edge starts:

```bash
sudo install -m 0644 packaging/bilbycast-etf-qdisc@.service \
    /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now bilbycast-etf-qdisc@enp1s0
```

Removal: `sudo systemctl disable --now bilbycast-etf-qdisc@enp1s0`.

**Step 3: PTP for tier-1 (ST 2110-21 + multi-edge coherence)**

Tier 1 requires `ptp4l` + `phc2sys` against a PTP grandmaster on a
HW-PTP NIC. Tier 2 (software ETF, no HW-PTP NIC, no PTP) caps out
around 1–10 µs jitter and works without this step.

**No `sudo systemctl ptp4l@…` commands needed in normal operation.**
`install-edge.sh` provisions a `bilbycast-ptp-helper` daemon with the
right capabilities; operators flip the node between PTP roles (Auto /
Grandmaster / Slave-only / Off) from the manager UI's per-node
**Time** page (`/nodes/{id}/time`) or by hand-editing
`/var/lib/bilbycast/ptp.conf`. Full operator runbook + security
analysis: [`ptp.md`](ptp.md).

The only thing the manual `apt` install gets you here is the
`linuxptp` packages the helper execs:

```bash
sudo apt install linuxptp
```

Then pick **Slave only** on the Time page and point it at your
grandmaster's interface. The helper applies the config within ~1 s
of the file mtime advancing. Use `phc2sys -w` (the helper's default)
not `-O 0`.

**Step 4: opt the edge in to SO_TXTIME**

Set `BILBYCAST_ENABLE_TXTIME=1` in the edge's environment. Production
via the env file consumed by the systemd unit:

```bash
# /etc/bilbycast/edge.env
BILBYCAST_ENABLE_TXTIME=1
```

Then `sudo systemctl restart bilbycast-edge`. The startup log should
now show `wire-emit '<id>': starting (anchor=Pcr, tier=so_txtime)`.
If it shows `tier=clock_nanosleep` instead, the setsockopt probe
failed — typically because `CAP_NET_ADMIN` isn't granted. The shipped
`packaging/bilbycast-edge.service` already includes the cap; standalone
runs need `sudo setcap cap_net_admin,cap_sys_nice+ep <binary>`.

### SCHED_FIFO grant (tier 4 default)

The shipped `packaging/bilbycast-edge.service` already includes
`RestrictRealtime=false` + `LimitRTPRIO=99`. The kernel allows
unprivileged `SCHED_FIFO` whenever the requested priority is at or
below `RLIMIT_RTPRIO`, so no capability grant is required when
running under systemd — this is what gives the default tier its
~50–500 µs jitter envelope. For `cargo run` / dev binary:

```bash
sudo setcap cap_sys_nice+ep target/debug/bilbycast-edge
# or run as root
```

Verify:

```bash
ps -eLo pid,tid,class,rtprio,comm | grep bilbycast-edge
# wire-emit-* threads should show class=FF, rtprio=50
```

Without the grant, threads run at `SCHED_OTHER` (tier 5) and a
debug-level log line shows the failure. Pacing still works at coarser
jitter (~1–5 ms typical), still inside the broadcast tier-2 envelope
on a lightly-loaded box.

For the full reference — anchor strategies, per-codec PCR_AC
expectations, FEC + 2022-7 dual-leg integration, the decision matrix
for when ETF actually earns its keep, and the per-symptom diagnostic
table — see [`wire-pacing.md`](wire-pacing.md).

---

## Securing the setup wizard

A fresh edge defaults to `setup_enabled: true` and exposes
`POST /setup` until the first successful manager registration
(after which the flag flips to `false` and the wizard returns
the disabled-page).

On first boot the node auto-generates a one-shot bearer token,
persists it (encrypted) into `secrets.json`, and prints it once
to **stdout** — look for the banner:

```
=== bilbycast-edge first-boot setup token ===
<64-hex-character token>
...
=================================================
```

A token that cannot be saved (a full disk) is logged as a warning and
the node starts anyway: the printed token gates the wizard until the
process exits, `--print-setup-token` cannot show it, and the next
start mints another. Saving it used to be fatal, so the node stopped
before it reached its manager or started a flow.

The token is required for any `POST /setup` arriving from a
**non-loopback** address (LAN or internet). Loopback callers
(`http://localhost:<port>/setup`, `127.0.0.1`, `[::1]`) bypass
the check — an operator who is already on the box has
authenticated by other means (SSH, local console).

Re-print the token any time before registration:

```bash
bilbycast-edge --config /etc/bilbycast/edge.json --print-setup-token
```

Use it from a remote browser by pasting it into the wizard's
**Setup Token** field. From the command line:

```bash
curl -k -X POST https://<node>:8443/setup \
     -H "Authorization: Bearer <printed-token>" \
     -H "Content-Type: application/json" \
     -d '{ "manager_urls": ["wss://manager.example.com:8443/ws/node"], … }'
```

The token is cleared automatically once the node successfully
registers with the manager; `/setup` itself starts returning
the disabled-wizard page from that point on.

**Known limitation:** the bypass classifies the request by its
TCP source IP. Reverse proxies / iptables NAT rules that rewrite
remote requests so they arrive on `127.0.0.1` will defeat the
gate. Avoid such setups in front of `/setup` on internet-facing
nodes.

---

## Building from source

### Linux (Ubuntu / Debian)

Common build-time dependencies:

```bash
sudo apt update
sudo apt install build-essential pkg-config cmake clang libclang-dev \
                  make libssl-dev nasm
```

Rust toolchain:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

For the full variant, also install the video encoder development
packages. libx264 + libx265 are **statically linked** (no runtime
`.so` dependency on the resulting binary):

```bash
# x265: libx265-dev ships libx265.a; libnuma-dev covers x265's `-lnuma`.
sudo apt install libx265-dev libnuma-dev
# x264: libx264-dev has no static .a on Debian/Ubuntu — build one from
# source and expose it on PKG_CONFIG_PATH (else build.rs warns and falls
# back to a non-portable dynamic link):
git clone --depth 1 https://code.videolan.org/videolan/x264.git /tmp/x264
( cd /tmp/x264 && ./configure --prefix="$HOME/x264-static" \
    --enable-static --enable-pic --disable-cli && make -j"$(nproc)" && make install )
export PKG_CONFIG_PATH="$HOME/x264-static/lib/pkgconfig:$PKG_CONFIG_PATH"
# x86_64 only: Intel oneVPL (QSV)
sudo apt install libvpl-dev

# NVENC headers — Ubuntu 24.04 doesn't ship nv-codec-headers as a package;
# install from source, pinned to a tag the vendored FFmpeg n9.0.3's configure accepts:
git clone --depth 1 --branch n12.2.72.0 \
  https://github.com/FFmpeg/nv-codec-headers.git /tmp/nv-codec-headers
sudo make -C /tmp/nv-codec-headers PREFIX=/usr/local install
```

Clone the repositories (bilbycast-edge plus its path-dependency
siblings) and build:

```bash
git clone https://github.com/<org>/bilbycast-edge.git
git clone https://github.com/<org>/bilbycast-libsrt-rs.git
git clone https://github.com/<org>/bilbycast-fdk-aac-rs.git --recurse-submodules
git clone https://github.com/<org>/bilbycast-ffmpeg-video-rs.git --recurse-submodules
git clone https://github.com/<org>/bilbycast-rist.git

cd bilbycast-edge
# Default build (no software video encoders) — the AGPL-only feature set.
# This is NOT published as a prebuilt artefact; building it yourself is the
# only way to get it:
cargo build --release

# Full build — matches the published `*-x86_64-linux-full` release. Bundles
# every video codec backend the edge knows about: encoders (x264 + x265 +
# NVENC + QSV + VAAPI) and HW decoders for the display output (NVDEC +
# QSV-decode + VAAPI-decode). The runtime probe activates only the backends
# the host can actually open. (The aarch64 full build omits QSV — Intel iGPU
# is x86_64-only.)
cargo build --release --features video-encoders-full
```

### macOS (development host only)

Dependencies:

```bash
xcode-select --install
brew install cmake pkg-config
# For the full variant (x264 / x265 only — no NVENC on macOS):
brew install x264 x265
```

Install the Rust toolchain the same way as Linux, then:

```bash
cargo build --release                                     # default
cargo build --release --features video-encoder-x264,video-encoder-x265   # full (no NVENC on mac)
```

NVENC is Linux-only. macOS hardware transcoding via VideoToolbox is
not yet wired — tracked as a future work item in
[docs/transcoding.md](transcoding.md).

### Windows

Pre-built libx264 / libx265 via MSYS2 + `pacman -S
mingw-w64-x86_64-x264 mingw-w64-x86_64-x265`, or use vcpkg. Detailed
Windows build documentation is out of scope for this release.

### Local-display output (`display` feature, Linux only)

The `display` feature lets a flow render its decoded video + audio to
a physical Linux KMS connector (HDMI / DisplayPort) plus an ALSA
audio device — a confidence monitor at the stadium / OB truck / MCR
without an external decoder appliance.

**On by default in every Linux build** — the published `*-linux-full`
artefact (x86_64 + aarch64) and any from-source build alike. The runtime library
(`libasound2`) ships with every modern Linux base install (`drm-rs`
is pure-Rust ioctls and connector enumeration uses `/sys/class/drm`
directly, so neither libdrm nor libudev are in the link graph). On
a headless host the feature stays dormant — `enumerate_displays()`
returns empty, the `"display"` capability isn't advertised, and the
manager UI hides the option per-node. So one binary works for both
confidence-monitor and headless deployments.

Build from source (Debian / Ubuntu):

```sh
sudo apt install libasound2-dev
cargo build --release           # display is on by default in release
```

**Device permissions.** The display output opens `/dev/dri/*` (KMS +
VAAPI) and `/dev/snd/*` (ALSA), which are group-gated on every Linux
distribution (`video` / `render` / `audio`). The packaged service
install handles this — `bilbycast-edge.service` carries
`SupplementaryGroups=video render audio` plus class-based
`DeviceAllow=` entries, and `install-edge.sh` adds the `bilbycast`
user to all three groups on every run. **If you run the binary
manually** (dev box, testbed, custom unit), the running user needs
the same membership:

```sh
sudo usermod -aG video,render,audio <user>   # takes effect on next login
```

Without `audio`, the failure is deceptive: desktop logins often work
anyway because systemd-logind grants a temporary ACL on `/dev/snd`
to the active local seat — which vanishes on reboot or when only SSH
sessions exist. Video keeps rendering (DRM is a separate path) while
every ALSA open fails, and alsa-lib reports the misleading
`ALSA lib confmisc.c: (snd_config_get_card) Cannot get card index for N`
— that is EACCES on `/dev/snd/controlCN`, not a missing sound card.
The edge raises Critical `display_audio_device_invalid` events and, after
10 consecutive failures, `display_audio_disabled_persistent_failure`
(see the event catalogue).

**Host prerequisites (NVIDIA GPUs + desktop systems).** The display
output is a bare KMS/DRM page-flip renderer — it programs a connector's
CRTC directly. Three host-level conditions trip up first-time setup;
none is a bilbycast bug, but all are required for the connector to light
up. (These are separate from, and additional to, the NVENC/NVDEC
transcoding prerequisites in *Running on an NVIDIA host* above.)

1. **NVIDIA: enable DRM kernel modesetting (`nvidia-drm.modeset=1`).**
   On hosts driving the panel through the NVIDIA proprietary driver, DRM
   modesetting is **off** unless the kernel was booted with
   `nvidia-drm.modeset=1`. Without it the `nvidia_drm` node comes up
   without KMS, so the edge's connector enumeration finds nothing: the
   connector does not appear in the manager's display dropdown and a
   configured display output fails with `display_device_invalid`. (If a
   connector *does* enumerate but the modeset is then rejected, you'll
   see Critical `display_mode_set_failed` instead.) Either way the panel
   never lights up. This is a general NVIDIA-on-Linux
   KMS requirement (every Wayland/DRM app needs it). AMD (`amdgpu`) and
   Intel (`i915`/`xe`) enable KMS by default and need no equivalent flag.

   ```sh
   # /etc/modprobe.d/nvidia-drm.conf
   options nvidia-drm modeset=1
   # rebuild initramfs (Debian/Ubuntu) and reboot:
   sudo update-initramfs -u && sudo reboot
   # verify after reboot (must print Y):
   cat /sys/module/nvidia_drm/parameters/modeset
   ```

   (Alternatively add `nvidia-drm.modeset=1` to `GRUB_CMDLINE_LINUX_DEFAULT`
   in `/etc/default/grub` and run `sudo update-grub`.)

   **Use a current NVIDIA driver.** Older driver branches paired with a
   newer kernel can initialise KMS but then fail to deliver page-flip
   completion interrupts — dmesg shows `[nvidia-drm] Flip event timeout
   on head 0` and the panel stays black. The edge now bounds the flip
   wait and raises a Warning `display_flip_timeout` (it no longer hangs)
   but cannot work around a driver that never completes flips. If you see
   `display_flip_timeout`, upgrade to a current driver branch
   (e.g. `nvidia-driver-580` or newer on recent kernels) and reboot.

2. **Stop the desktop compositor — it holds the DRM master.** Only one
   process can be DRM master of a connector at a time, and a running
   graphical session (GDM / a Wayland compositor / an X server) already
   holds it. While a compositor is active the edge cannot program the
   CRTC: it parks in a retry loop, emitting a Warning `display_output_waiting`
   event (`reason: "kms_busy"`) whose `kms_error_code` is `display_master_busy`
   ("another DRM master … already owns connector …"). **Run the edge on a
   headless host (no display manager), or stop the compositor first:**

   ```sh
   sudo systemctl stop gdm            # or gdm3 / sddm / lightdm
   # keep it off across reboots (recommended for a dedicated monitor):
   sudo systemctl set-default multi-user.target
   ```

   To return the box to a desktop later, **stop the edge first** — it
   holds the DRM master + CRTC for the lifetime of the display output and
   releases only on shutdown. If `bilbycast-edge` is still running, Xorg/
   GDM fails to acquire modesetting permission and GDM crash-loops:

   ```sh
   sudo systemctl stop bilbycast-edge
   sleep 2                            # let the DRM master release propagate
   sudo systemctl start gdm
   ```

3. **Console / VT noise (cosmetic).** The edge does not take over the
   Linux virtual terminal or the kernel console. After you stop the
   desktop session, the framebuffer console (fbcon) keeps owning the
   active VT (tty1) and the kernel `printk` ring keeps routing messages
   to it, so VT text and kernel DRM messages can appear over the picture.
   This is generic Linux behaviour. Tidy it at the OS level:

   ```sh
   sudo chvt 2                                   # move the text console off the displayed VT
   sudo sysctl -w kernel.printk='1 4 1 7'        # quiet kernel console logging
   # persist: echo "kernel.printk = 1 4 1 7" | sudo tee /etc/sysctl.d/99-bilbycast-display.conf
   ```

   For an unattended confidence monitor you can also pass `quiet`,
   `vt.global_cursor_default=0`, and/or `fbcon=map:1` on the kernel
   command line.

The schema is unconditional on every host (configs round-trip
cleanly), but the runtime spawner is `cfg(all(feature = "display",
target_os = "linux"))`. A build without the feature, or not for Linux
(a macOS dev build), refuses a `display` output at `start_output()` and
names `display_device_invalid` in the error's text only; no
`command_ack` carries it as its `error_code`.

`display-vaapi` / `display-nvdec` are placeholders for v2 hardware
decode and currently fail at compile time (so the manager UI can
advertise the future feature without us shipping unfinished code).

Configuration reference:
[`docs/configuration-guide.md`](configuration-guide.md#display-output-hdmi--displayport--alsa).
Event catalogue:
[`docs/events-and-alarms.md`](events-and-alarms.md#display-output-events-display).

---

## Troubleshooting / known issues

Most first-install problems come from a *manual* install missing a step the
`install-edge.sh` path already automates (see
[What the installer does for you](#what-the-installer-does-for-you)). This table
maps the common symptoms to cause and fix, and notes which the installer handles
for you.

| Symptom | Cause | Fix | Installer |
|---|---|---|---|
| Node starts but never appears in the manager | Registration token expired / already used, manager URL unreachable, or the manager's TLS cert isn't publicly trusted | Mint a fresh token; confirm the `wss://` URL is reachable from the node; for a self-signed/lab manager re-run with `--accept-self-signed`. Watch `journalctl -u bilbycast-edge -f`. | Health poll names the exact cause |
| `Failed to parse secrets file: EOF while parsing a value` at startup | `secrets.json` is a 0-byte file (e.g. `touch`ed by hand), not valid JSON | `printf '{}\n' > /opt/bilbycast/edge/secrets.json` then `chown bilbycast:bilbycast` + `chmod 0600` it | Seeds `{}` automatically |
| Media-player upload or replay recording fails with `Permission denied (os error 13)` | The `bilbycast` system account has no writable `$HOME`, so the binary's default media/replay path can't be created | Set `BILBYCAST_MEDIA_DIR` + `BILBYCAST_REPLAY_DIR` in `/etc/bilbycast/edge.env` to a bilbycast-owned dir (e.g. `/var/lib/bilbycast/edge/{media,replay}`), create them, `systemctl restart bilbycast-edge` | Pins both + creates the dirs (fresh install; `--upgrade-installer` heals an older node that has none) |
| HW encode/decode fails at session open (`EACCES`; QSV warns loudly; `vainfo` empty) | The running user isn't in the `render` (and `video`) group, so `/dev/dri/renderD*` is inaccessible | `sudo usermod -aG video,render <user>` and re-login (or restart the service) | Adds `bilbycast` to `video`/`render`/`audio` every run |
| Local-display ALSA opens fail (`Cannot get card index`), often only after a reboot or over SSH | Missing `audio` group membership — a desktop login masks it with a transient logind ACL that vanishes when headless | `sudo usermod -aG audio <user>` and re-login | Adds `audio` automatically |
| Full binary won't start on Ubuntu 26.04 / a newer LTS (missing `libx264.so.NNN` / `libx265.so.NNN`) | **Historical.** Older releases dynamically linked the codecs against an ABI-versioned SONAME that bumps every distro release | Use a current `*-linux-full` build — libx264/libx265 are now statically linked, so this failure class is gone | Downloads the current static-linked full variant |
| `cosign: command not found` / signature verify fails on an air-gapped host | No outbound access to fetch cosign or the Fulcio/Rekor roots | Pre-install `cosign` (`apt install cosign` or a pinned release) on the image; for fully offline installs, mirror the release assets and use the manual tarball path | Installs a pinned, checksum-verified cosign |

> **Why cosign is pinned, not "latest".** The installer downloads a specific
> `cosign` version (overridable via `COSIGN_VERSION=…`) and verifies it against
> that release's `cosign_checksums.txt` before trusting it. cosign is the tool
> that verifies the entire supply chain, so pinning + checksumming it is
> deliberate — "always fetch latest" would auto-pull a future release with no
> integrity gate. If a pinned version is ever yanked upstream, override
> `COSIGN_VERSION` or pre-install cosign from your distro.

When filing a report, include `journalctl -u bilbycast-edge -b --no-pager` and
the `--manager` URL + channel/variant you installed with.

---

## Verifying the licence profile of a binary

Knowing which variant you have matters for redistribution — the
`*-full` binary is an AGPL+GPL combined work, the default binary is
AGPL-only.

```bash
file bilbycast-edge
# libx264/libx265 are STATICALLY linked into the full variant, so `ldd`
# can no longer tell the variants apart (the full binary has no
# libx264.so/libx265.so dependency — that's the whole point). Check for the
# baked-in encoder symbols instead:
nm bilbycast-edge 2>/dev/null | grep -qE ' [Tt] x26[45]_encoder_open' \
  && echo 'full (AGPL+GPL combined — libx264/libx265 statically linked in)' \
  || echo 'default (AGPL only — no software video encoders)'
# (On a stripped binary `nm` shows nothing — fall back to the bundled NOTICE.)
```

The `NOTICE` file inside the tarball is the authoritative bundled-library
manifest: the full variant ships `NOTICE.full` (lists libx264 / libx265 +
the GPL terms); a default (from-source) build ships the AGPL-only `NOTICE`.

**Ask the binary directly.** `--print-capabilities` loads no config, opens
no socket and runs no hardware probe, so it is safe on a build runner or a
headless host — it prints one token per line and exits:

```bash
./bilbycast-edge --print-capabilities
# feature <name>     — a Cargo feature COMPILED IN (sdi-decklink, multiviewer, mxl, …)
# capability <name>  — the capability list evaluated COLD
```

The two lists answer different questions. `feature` is what the build
contains, which is the honest way to check whether a downloaded artefact
really has SDI or the multiviewer — the `ldd` and `nm` checks above only
speak to the statically linked encoders. `capability` is evaluated before
any boot probe, so probe-gated bits (`display`, `sdi-decklink`, the
`video-decoder-*` set) are absent here even when compiled in; the live
list a node advertises to the manager is on its health tick.

---

## Licensing summary

- Source code: [AGPL-3.0-or-later](../LICENSE).
- Commercial licence for OEMs / SaaS integrators: see
  [LICENSE.commercial](../LICENSE.commercial) — contact
  `contact@bilbycast.com`.
- **Commercial licence scope**: the Softside commercial licence
  covers the bilbycast source code only. It does not relicense
  libx264 / libx265, which remain GPL-2.0-or-later inside the
  `*-full` variant regardless of what commercial licence you hold
  for bilbycast. Commercial deployments that need to avoid GPL
  copyleft entirely should build the default (AGPL-only) variant from
  source, or build with `--features video-encoder-nvenc` and/or `--features
  video-encoder-qsv` only (NVENC's and QSV's API layers are both
  LGPL-compatible; NVIDIA / Intel cover the H.264 / H.265 patent
  pools at the hardware / driver layer).
- H.264 / H.265 patent licensing (MPEG-LA, Access Advance, Velos
  Media) is **your responsibility** in commercial deployments,
  regardless of which variant you choose. NVENC on NVIDIA hardware
  and QSV on Intel hardware are often the lowest-friction paths
  because NVIDIA / Intel pay the pools at the hardware layer.
