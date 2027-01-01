# Changelog

## 0.2.2

- The noise remover's output is one 10 ms frame late. The kept original is delayed to match, so a softened voice is no longer heard twice.
- Echo cancellation is rebuilt only when the microphone or the speakers change, not on every shortage or stall, so people on speakers stop hearing themselves.
- The level and the voice detector no longer follow what is left of an echo.
- A gap in playback fades instead of clicking.
- The playback margin grows when the machine runs short and is given back afterwards.
- A dropped call is retried for about two minutes, including when the network is down.
- A lost welcome no longer locks someone out as "already here".
- A locked server lets people who were already in back after a restart. Strangers stay out.
- A call that moves from TCP to QUIC keeps the same seat. The others do not see a leave and a join, mute stays, and the chat already on screen is not shown again.
- Opening chat focuses the text field. Escape leaves chat.
- The Status copy row, the audio counters, the second noise switch, and Speakerphone are gone.
- Noise suppression is one Off / Balanced / Strong control. Old saved settings still load.

## 0.2.1

- Replaced custom AEC with pure-Rust WebRTC AEC3 (`sonora-aec3`) and fixed render-ring alignment for clean headset pass-through and stronger echo cancellation.
- Locked outgoing audio to 20 ms Opus and removed the 10 ms toggle (existing configs stay backwards-compatible).
- Hardened jitter cushion and TLS/TCP transport: 40 ms initial cushion, 35 ms TCP floor, calmer speech time-scaling, 240 ms TCP voice queue, and task abort fixes on control flush timeouts.
- Expanded 4-speaker TLS/TCP and QUIC chaos tests, slow-TCP isolation tests, and cross-platform CI verification.

## 0.2.0

- Pure-Rust adaptive acoustic echo cancellation (AEC) with 0–400 ms delay tracking, double-talk preservation, nonlinear harmonic suppression, and rapid glitch recovery.
- Continuous RNNoise noise suppression with `Off`, `Balanced`, and `Strong` modes so keyboard and mouse clicks are softened during active speech.
- Optional 10 ms ultra-low-latency Opus frames, dynamic Opus frame decoding, zero-allocation limiter/cushion paths, and a tighter 10 ms jitter floor.
- Clean cross-OS shutdown with a 1,500 ms hard-exit watchdog, wakeable audio/tray threads, minimize-to-tray when in a call, `Ctrl+Q`/`Cmd+Q` quit, and live call telemetry (`QUIC`/`TLS` badge, RTT, jitter, loss).
- Wire protocol v2 decoupled from app version, read-mostly `VoiceRoutes` fanout without locking `World`, DSCP `EF` QoS marking on UDP and TCP sockets, `RYME_WORKERS`, `--stats`, optional `/health`, and deterministic logout ACK.
- Strict invite URL port/hostname checks (including bracketed IPv6 links on `ryme.chat`), hardened systemd and multi-arch Docker configs, and expanded AEC/latency/fuzz/stress test suites.

## 0.1.51

- The site shows a new screenshot and Open Graph image.
- Unknown site paths get a 404 page.
- Site docs name the card and say a new invite leaves people already connected.
- README, SECURITY, contributing notes, a code of conduct, and issue templates.
- A failed update download no longer leaves the package behind.
- Distro packagers can build the client with `--features no-self-update`.
- The Windows installer pins the Visual C++ redistributable hash.
- CI checks formatting and Clippy.
- The download page shows the Slint attribution badge.
- Binary packages ship the Opus BSD-3 notice.
- Docs name the log location, the Rust version, Docker upgrade and backup, and that a ban uses a client-supplied card.
- The home page marks the client as an early beta next to Download, and Why Ryme notes Element, Matrix, and WebRTC.
- The published install command pipes the POSIX script to `sh`.
- Host control accepts at most eight loopback connections at once.

## 0.1.50

- Connecting, opening the client, or following an invite now shows the room list. A click joins the room, even when the server has only one room.
- Voice stays shut until that click is confirmed, so a first join is no longer silent.
- The signed checksum file now names the release version.
- Each server sees a different card for the same install. Old bans keyed by the previous card no longer match.
- One address can no longer take every handshake or connection slot.
- Pre-auth path probes are rate-limited.
- Reconnect grants stay bounded.

## 0.1.49

- The client offers an update when the release tag matches.
