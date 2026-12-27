<p align="center">
  <img src="ui/icon.svg" alt="ryme" width="104">
</p>

# ryme

Self-hosted voice chat for small groups. One person runs the server. Everyone else installs the client and opens the invite.

[ryme.chat](https://ryme.chat)

<p align="center">
  <img src="site/app.png" alt="Ryme after connecting, showing Room 1 and Room 2" width="384">
</p>

0.1.51 is this release. The client offers an update when the tag matches. This is an early beta.

## Where this is

Admission is checked, the microphone starts in a known state, and the limits below are written down. Headset unplug, Bluetooth, sleep and wake, and a clean-machine install still need a person at the machine.

## Privacy

The connection is encrypted to the server. The server ends that encryption and forwards the encoded audio. People in the room are not end-to-end encrypted to each other. The server does not mix or record the call. It logs startup, each admitted name and card, and connection failures to stderr. A systemd unit keeps those lines in the journal. Ryme does not rotate or expire them.

The card is the 16 hex digits on that admitted line. The client supplies it. It is this install's id for this server. It is not a cryptographic identity. `--ban` uses that card.

The invite pins the server and carries a separate admission token. `--new-invite` retires that token and leaves the certificate in place. People already connected stay. `--drop <id>` disconnects one session. `--lock` refuses new people; someone already in can reconnect, and `--unlock` opens the room. `--ban <card>` refuses that card until `--unban`. Those commands run on the machine that has the server's data directory. The host key stays there. Everyone with the invite is equal. There are no roles.

## Known limits

- Push-to-talk is one letter, V unless you choose another. Windows can see that key in other applications. macOS and a focused Linux window see it while Ryme is focused. Linux also reads the keyboard device when the session allows it. Wayland often does not. If the key cannot be read, push-to-talk stays closed.
- Soften noise removes fans, keyboards and hiss with RNNoise, a small neural network that runs on your computer.
- The client and the server have to be the same version. A mismatch is refused when joining, and says so.
- Phones and tablets are not supported.
- Headset unplug, sleep and wake, and upgrading a running app need a machine. Automated tests cover admission, a muted microphone, and a slow receiver.

## Security

See [SECURITY.md](SECURITY.md). The license is MIT. See [LICENSE](LICENSE). Distributed client builds use Slint under the royalty-free desktop license, with attribution. Third-party notices are in [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES).

## Server

Written in Rust. On Linux, including a Raspberry Pi.

The short start is the image [ghcr.io/elvonpiko/ryme-server](https://github.com/elvonpiko/ryme/pkgs/container/ryme-server), tagged with the release. Or install the binary and run it. Without `sudo`, the installer puts `ryme-server` in `~/.local/bin`:

```sh
curl -fsSL https://ryme.chat/install | sh
```

`RYME_PUBLIC` is the one host friends use: the public IP, or a domain that points at it. The server listens on UDP and TCP 1542 and prints `https://ryme.chat/#that-host/…`. The client tries QUIC first. After a moment it also tries TLS on the same TCP port. If TCP connects first, the call starts there and QUIC is still tried. Voice moves only after a datagram comes back. Speech that arrives too late is skipped instead of played late. The setup, the firewall, and a home router are on [ryme.chat](https://ryme.chat/docs/docker).

## Clients

The [latest release](https://github.com/elvonpiko/ryme/releases/latest) has a Windows setup, a Mac disk image, a Debian package, and an Arch package. ryme.chat offers the one for this computer.

## Contributing

Issues and pull requests are welcome. Keep a change small. See [CONTRIBUTING.md](CONTRIBUTING.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), and [CHANGELOG.md](CHANGELOG.md). Building needs Rust 1.92 or later. Linux also needs `libfontconfig1-dev libxkbcommon-dev libxcb1-dev libasound2-dev`, a C compiler, and CMake, or `OPUS_LIB_DIR` for a system libopus.

The window is `ui/app.slint`. The server is the `ryme-server` crate. `cargo test -p ryme-proto -p ryme-server` checks the protocol and the server. `cargo test -p ryme` checks the client. Set `RYME_SOUND=1` to also open the default sound device.
