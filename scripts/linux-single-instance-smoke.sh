#!/usr/bin/env bash
set -euo pipefail

binary=$1
name=io.github.teckc.fontferry.SingleInstance
path=/io/github/teckc/fontferry/SingleInstance
state=$(mktemp -d)
export XDG_CONFIG_HOME="$state/config"
export XDG_DATA_HOME="$state/data"
export XDG_CACHE_HOME="$state/cache"

"$binary" >"$state/primary.log" 2>&1 &
primary=$!
cleanup() {
  kill "$primary" 2>/dev/null || true
  wait "$primary" 2>/dev/null || true
  if [[ $1 != 0 ]]; then
    cat "$state/primary.log"
  fi
}
trap 'cleanup "$?"' EXIT

for ((attempt = 0; attempt < 100; attempt++)); do
  if gdbus introspect --session --dest "$name" --object-path "$path" 2>/dev/null \
    | grep 'ExecuteCallback' >/dev/null; then
    timeout 20s "$binary"
    kill -0 "$primary"
    echo "The second process forwarded to the primary instance and exited."
    exit 0
  fi
  kill -0 "$primary"
  sleep 0.2
done
echo "The primary instance did not register its D-Bus method." >&2
exit 1
