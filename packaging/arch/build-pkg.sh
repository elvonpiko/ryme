#!/bin/sh
# Build an Arch package from the Linux client. Arguments: version binary icon256 output
set -eu

version=${1#v}
binary=$2
icon=$3
output=$4

if [ "$(id -u)" -eq 0 ]; then
  echo "makepkg cannot run as root." >&2
  exit 1
fi

if ! command -v makepkg >/dev/null 2>&1; then
  echo "makepkg is required to build the Arch package." >&2
  exit 1
fi

root=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
binary=$(CDPATH= cd -- "$(dirname "$binary")" && pwd)/$(basename "$binary")
icon=$(CDPATH= cd -- "$(dirname "$icon")" && pwd)/$(basename "$icon")
case "$output" in
  /*) ;;
  *) output=$(pwd)/$output ;;
esac

stage=$(mktemp -d)
cleanup() { rm -rf "$stage"; }
trap cleanup EXIT

sed "s/^pkgver=.*/pkgver=${version}/" "$root/packaging/arch/PKGBUILD" > "$stage/PKGBUILD"
install -m 0755 "$binary" "$stage/ryme"
install -m 0644 "$root/packaging/linux/ryme.desktop" "$stage/ryme.desktop"
install -m 0644 "$root/packaging/icon/ryme-48.png" "$stage/ryme-48.png"
install -m 0644 "$icon" "$stage/ryme-256.png"
install -m 0644 "$root/LICENSE" "$stage/LICENSE"
install -m 0644 "$root/THIRD_PARTY_LICENSES" "$stage/THIRD_PARTY_LICENSES"
install -m 0644 "$root/fonts/SpaceGrotesk-OFL.txt" "$stage/SpaceGrotesk-OFL.txt"
install -m 0644 "$root/crates/opusic-sys/opus/COPYING" "$stage/Opus-COPYING"
install -m 0644 "$root/packaging/arch/ryme.install" "$stage/ryme.install"

(
  cd "$stage"
  PACKAGER="Ryme <elvonpiko@gmail.com>" PKGDEST="$stage" makepkg -f --nodeps --noconfirm
)

built=
for candidate in "$stage"/ryme-"$version"-*-x86_64.pkg.tar.zst; do
  if [ -f "$candidate" ]; then
    built=$candidate
  fi
done
if [ -z "$built" ]; then
  echo "The Arch package was not produced." >&2
  exit 1
fi
install -m 0644 "$built" "$output"
