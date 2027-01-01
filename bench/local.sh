#!/bin/sh
# Load one server on this machine and print its CPU, memory, delay and loss.
#
#   cargo build --release -p ryme-server
#   cargo build --release --manifest-path bench/load/Cargo.toml
#   ./bench/local.sh PEOPLE SECONDS [TALKERS] [TCP]
#
# The server is pinned to CORES (default 0,1) with two workers, as on a Pi Zero
# 2W. That is only an approximation: a desktop core is many times faster, has
# AES instructions the Pi does not have, and loopback has no radio. Use it to
# compare two builds, never as a number for the Pi. measure.sh is for the Pi.

set -eu

here=$(cd "$(dirname "$0")/.." && pwd)
server=${SERVER:-$here/target/release/ryme-server}
load=${LOAD:-$here/bench/load/target/release/ryme-load}
cores=${CORES:-0,1}
rest=${REST:-2-$(($(nproc) - 1))}
port=${PORT:-21542}

data=$(mktemp -d)
RYME_DATA=$data/data RYME_BIND=127.0.0.1:$port RYME_PUBLIC='' RYME_WORKERS=${WORKERS:-2} \
  taskset -c "$cores" "$server" >"$data/out" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; rm -rf "$data"' EXIT INT TERM

invite=''
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  invite=$(grep -o 'https://ryme.chat/#[^ ]*' "$data/out" | head -n 1 || true)
  [ -n "$invite" ] && break
  sleep 0.1
done
[ -n "$invite" ] || { cat "$data/out" >&2; exit 1; }

RYME_PID=$pid taskset -c "$rest" "$load" "$invite" "$@"
