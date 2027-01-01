<p align="center">
  <img src="ui/icon.svg" alt="ryme" width="104">
</p>

<h1 align="center">ryme</h1>

<p align="center">
  Minimal, low-latency self-hosted voice chat in Rust.<br>
  One server binary. One invite link. No accounts, no cert wizard, no Electron.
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
  <a href="https://ryme.chat/docs/">Docs</a> ·
  <a href="https://ryme.chat/docs/architecture">Architecture</a>
</p>

<p align="center">
  <img src="site/app.png" alt="Ryme desktop client showing Room 1 and Room 2" width="384">
</p>

## Specs (`v0.2.0`)

| Spec | Value |
| --- | --- |
| **Server binary** | `3.0 MB` stripped (`3,053,760 B`, Linux `x86_64`), single Rust binary, zero DB |
| **Server idle RAM** | `5.3 MiB` live `VmRSS` (`5,420 KiB`, bound on UDP+TCP, 4 workers) |
| **Client** | Native Rust + Slint (`22 MB` stripped Linux `x86_64`), no Electron |
| **Audio** | 48 kHz Opus (`20 ms`), pure-Rust WebRTC AEC3 (`sonora-aec3`), on-device RNNoise with one `Off` / `Balanced` / `Strong` control |
| **Transport** | QUIC datagrams (UDP `1542`) + TLS 1.3 TCP fallback after 300 ms · 14 B voice header · DSCP EF |
| **Compatibility** | Wire protocol v2 (decoupled from app patch/UI releases) |
| **Platforms** | Client: Windows 10+ (x64), macOS 12+ (arm64 / Intel), Linux x86_64. Server: Linux `x86_64`, `aarch64`, `armv7` & Docker |

*Field note: the reference server runs 24/7 on a Raspberry Pi Zero 2W (512 MB RAM).* See [ryme.chat/compare](https://ryme.chat/compare) for Ryme vs Mumble, TeamSpeak, and Discord.

## Quick start — Server

Binary install (Linux, Ed25519 + SHA-256 verified):

```sh
curl -fsSL https://ryme.chat/install | sh
```

Or Docker ([ghcr.io/elvonpiko/ryme-server:0.2.2](https://github.com/elvonpiko/ryme/pkgs/container/ryme-server)):

```sh
mkdir ryme && cd ryme
curl -fsSL https://ryme.chat/compose.yaml -o compose.yaml
printf 'RYME_PUBLIC=203.0.113.4:1542\n' > .env
docker compose up -d && docker compose logs ryme
```

Open **UDP and TCP `1542`**. Share the printed `https://ryme.chat/#…` invite.

Guides: [Server](https://ryme.chat/docs/server) · [Docker & playit](https://ryme.chat/docs/docker) · [Network](https://ryme.chat/docs/reach) · [Raspberry Pi](https://ryme.chat/docs/raspberry-pi).

## Quick start — Desktop client

Download from [ryme.chat](https://ryme.chat/#clients) or the [latest release](https://github.com/elvonpiko/ryme/releases/latest) (Windows `.exe`, macOS `.dmg`, Linux `.deb` / `.pkg.tar.zst`).

## Security & controls

- **Server-terminated TLS 1.3 (not E2EE):** Invites pin the server certificate; the server forwards encoded Opus without decoding or recording, and chat stays in memory only until the last peer leaves.
- **Host CLI** (local with `RYME_DATA`): `--status`, `--stats`, `--lock` / `--unlock`, `--drop <id>`, `--ban <card>` / `--unban <card>`, `--rotate` / `--new-invite`.
- **Optional health endpoint:** set `RYME_HEALTH_BIND` to serve `GET /health` JSON.

## Known limits

- Desktop only (no mobile or web clients).
- Voice and memory-only room chat (no video, screen share, or ACL trees).
- Global push-to-talk works on Windows; macOS/Linux use focused input (Wayland often restricts global keys).
- A locked server stays locked across a restart. People who were already in can come back. Strangers stay out until the lock is opened.

## Build & test

Requires **Rust 1.92+**. On Linux install `libfontconfig1-dev libxkbcommon-dev libxcb1-dev libasound2-dev`, a C compiler, and CMake (or set `OPUS_LIB_DIR`). Use `--features no-self-update` for distro packaging.

```sh
cargo test -p ryme-proto -p ryme-server
cargo test -p ryme
```

## License

[MIT](LICENSE). See [SECURITY.md](SECURITY.md), [CHANGELOG.md](CHANGELOG.md), and [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES).
