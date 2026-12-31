<p align="center">
  <img src="ui/icon.svg" alt="ryme" width="104">
</p>

<h1 align="center">ryme</h1>

<p align="center">
  Lightweight self-hosted voice chat alternative to Mumble and TeamSpeak, written in Rust.<br>
  One server binary. One invite link. No accounts, no certificate wizard, no Electron.
</p>

<p align="center">
  <a href="https://github.com/elvonpiko/ryme/actions/workflows/ci.yml"><img src="https://github.com/elvonpiko/ryme/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/elvonpiko/ryme/releases/latest"><img src="https://img.shields.io/github/v/release/elvonpiko/ryme" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-D9F078" alt="MIT License"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/rust-1.92%2B-orange" alt="Rust 1.92+"></a>
</p>

<p align="center">
  <a href="https://ryme.chat">ryme.chat</a> ·
  <a href="https://ryme.chat/compare">Compare</a> ·
  <a href="https://ryme.chat/docs/raspberry-pi">Raspberry Pi Guide</a> ·
  <a href="https://ryme.chat/docs/architecture">Architecture</a>
</p>

<p align="center">
  <img src="site/app.png" alt="Ryme after connecting, showing Room 1 and Room 2" width="384">
</p>

## Highlights

| Area | What Ryme ships |
| --- | --- |
| **Audio codec & latency** | 48 kHz Opus (`10 ms` ultra-low-latency / `20 ms` standard), lock-free `rtrb` rings, adaptive jitter cushion (`10 ms` floor) |
| **Echo cancellation** | Pure-Rust PBFDAF acoustic echo cancellation with double-talk detection and residual echo suppression |
| **Noise suppression** | Continuous on-device RNNoise (`Off` / `Balanced` / `Strong`) |
| **Transport & QoS** | QUIC datagrams on UDP 1542, automatic TLS 1.3 TCP fallback on the same port after 300 ms, DSCP EF QoS marking |
| **Server architecture** | Single Rust binary, zero database, lock-free `RwLock<Arc<[Recipient]>>` voice fanout, configurable `RYME_WORKERS` |
| **Compatibility** | Decoupled wire protocol v2—clients and servers stay compatible across patch and UI releases |
| **Onboarding** | Certificate-pinned `https://ryme.chat/#…` invite links (fragment never leaves the browser), no accounts |
| **Platforms** | Desktop clients: Windows 10+ (x64), macOS 12+ (arm64 / Intel), Linux x86_64 (Debian / Arch). Server: Linux `x86_64`, `aarch64`, `armv7` (Raspberry Pi Zero 2W, Pi 4, Pi 5) & Docker |

Release **0.1.51**. See [ryme.chat/compare](https://ryme.chat/compare) for an honest comparison against Mumble, TeamSpeak, and Discord.

## Quick start — Server

Install the Ed25519-verified binary on Linux (including Raspberry Pi Zero 2W, Pi 4, and Pi 5). Without `sudo`, it installs to `~/.local/bin`:

```sh
curl -fsSL https://ryme.chat/install | sh
```

Or run via Docker ([ghcr.io/elvonpiko/ryme-server](https://github.com/elvonpiko/ryme/pkgs/container/ryme-server)):

```sh
mkdir ryme && cd ryme
curl -fsSL https://ryme.chat/compose.yaml -o compose.yaml
printf 'RYME_PUBLIC=203.0.113.4:1542\n' > .env
docker compose up -d
docker compose logs ryme
```

Open **UDP and TCP 1542** on your firewall and router. The server prints one `https://ryme.chat/#<host>/…` invite. Full guides: [Raspberry Pi](https://ryme.chat/docs/raspberry-pi) · [Server](https://ryme.chat/docs/server) · [Docker & playit](https://ryme.chat/docs/docker) · [Network](https://ryme.chat/docs/reach).

### Benchmarking on your own hardware

Measure real `VmRSS` and multi-thread CPU% (idle, 10 speakers, 25 speakers) with the repo harness:

```sh
cargo build --release --manifest-path bench/load/Cargo.toml
./bench/measure.sh 'ryme://127.0.0.1:1542/<86-char-token>'
```

## Quick start — Desktop client

Download the installer for your OS from [ryme.chat](https://ryme.chat/#clients) or the [latest release](https://github.com/elvonpiko/ryme/releases/latest) (Windows `.exe`, macOS arm64/Intel `.dmg`, Linux `.deb` / `.pkg.tar.zst`).

## Privacy & moderation

- **Server-terminated TLS 1.3 (not E2EE):** Connections are encrypted between each client and your server using the certificate pinned in the invite link. The server validates the 14-byte header, stamps the speaker ID, and forwards encoded Opus without decoding or recording. Participants are not end-to-end encrypted to each other.
- **Minimal state:** No accounts and no persistent chat history (chat stays in memory only while someone is in the room). Logs go to stderr (`journalctl -u ryme-server` under systemd) with startup info, admitted names/cards, and connection failures.
- **Host controls** (run locally against `RYME_DATA`): `--new-invite` / `--rotate` (retires old link, keeps connected users), `--lock` / `--unlock`, `--drop <id>`, `--ban <card>` / `--unban <card>`, `--status`. A card is a client-supplied per-server ID, not a cryptographic identity.

## Known limits

- Desktop only: phones, tablets, and web browsers are not supported.
- Voice and ephemeral room chat only (no video, screen share, or role/ACL trees).
- Push-to-talk uses a single key (`V` by default). Windows hooks it globally; macOS sees it while focused; Linux reads the keyboard device when permitted (Wayland often restricts global input).
- Headset unplug, Bluetooth transitions, sleep/wake, and clean-machine installs benefit from continued testing on real hardware.

## Building from source

Requires **Rust 1.92+**. On Linux, also install `libfontconfig1-dev libxkbcommon-dev libxcb1-dev libasound2-dev`, a C compiler, and CMake (or set `OPUS_LIB_DIR` for system libopus). Distro packagers can disable self-update with `--features no-self-update`.

```sh
cargo test -p ryme-proto -p ryme-server
cargo test -p ryme
```

Set `RYME_SOUND=1` to include the default audio device in client tests. UI lives in `ui/app.slint`; server lives in `crates/ryme-server`; wire format lives in `crates/ryme-proto`.

## Security & license

See [SECURITY.md](SECURITY.md), [CONTRIBUTING.md](CONTRIBUTING.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), and [CHANGELOG.md](CHANGELOG.md). Licensed under [MIT](LICENSE). Distributed clients use Slint under the royalty-free desktop license with attribution; third-party notices (including Opus BSD-3) are in [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES).
