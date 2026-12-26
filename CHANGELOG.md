# Changelog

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
