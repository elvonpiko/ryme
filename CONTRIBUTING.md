# Contributing

Issues and pull requests are welcome. Keep a change small.

## Build

Building needs Rust 1.92 or later. Linux also needs `libfontconfig1-dev libxkbcommon-dev libxcb1-dev libasound2-dev`, a C compiler, and CMake, or `OPUS_LIB_DIR` for a system libopus. See [README.md](README.md).

The client and the server must be the same version.

## Tests

```sh
cargo test -p ryme-proto -p ryme-server
cargo test -p ryme
```

Set `RYME_SOUND=1` to also open the default sound device.

## Format

`cargo fmt` and `cargo clippy` are available. Run them before a pull request.

## Packagers

A client build with `--features no-self-update` does not download or install a release. Distro packagers can use that.
