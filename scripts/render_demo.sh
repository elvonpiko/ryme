#!/usr/bin/env bash
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
TMP_FRAMES="$(mktemp -d "${TMPDIR:-/tmp}/ryme-demo-frames.XXXXXX")"
trap 'rm -rf "$TMP_FRAMES"' EXIT

cargo run --release --locked --manifest-path "$REPO/tools/render-demo/Cargo.toml" -- \
  "$TMP_FRAMES" "$REPO/site/app.png"

ffmpeg -y -loglevel error \
  -framerate 24 \
  -i "$TMP_FRAMES/frame_%04d.png" \
  -c:v libwebp_anim \
  -pix_fmt yuva420p \
  -lossless 0 \
  -compression_level 6 \
  -quality 82 \
  -loop 0 \
  "$REPO/site/app-demo.webp"

ls -lh "$REPO/site/app-demo.webp" "$REPO/site/app.png"
