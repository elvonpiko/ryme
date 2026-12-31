#!/bin/sh
# Root only long enough to hand the data directory to the ryme user.
set -eu
data="${RYME_DATA:-/var/lib/ryme}"
case "${1:-}" in
  --drop|--drop=*|--lock|--unlock|--ban|--ban=*|--unban|--unban=*|--rotate|--status|--stats|--sign-sums)
    ;;
  *)
    mkdir -p "$data"
    if [ "$(id -u)" = "0" ]; then
      chown -R ryme:ryme "$data"
    fi
    ;;
esac
if [ "$(id -u)" = "0" ]; then
  exec setpriv \
    --no-new-privs \
    --reuid=ryme \
    --regid=ryme \
    --init-groups \
    --inh-caps=-all \
    --bounding-set=-all \
    /usr/local/bin/ryme-server "$@"
fi
exec /usr/local/bin/ryme-server "$@"
