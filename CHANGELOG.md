# Changelog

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
