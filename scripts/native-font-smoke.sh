#!/usr/bin/env bash
set -euo pipefail

binary=$1
root=$(mktemp -d)
export FONTFERRY_SMOKE_ROOT="$root"
mkdir "$root/fixtures"
for version in 6.1 6.2; do
  curl -fsSL --retry 3 "https://github.com/tonsky/FiraCode/releases/download/$version/Fira_Code_v$version.zip" -o "$root/fixtures/$version.zip"
done
(
  cd "$root/fixtures"
  shasum -a 256 -c <<'SUMS'
0fca4e7393a0dfb7b975cb2738d5cab5eac87222c900f127a135ad856afc95cc  6.1.zip
0949915ba8eb24d89fd93d10a7ff623f42830d7c5ffc3ecbf960e4ecad3e3e79  6.2.zip
SUMS
)
if [[ $(uname -s) == Linux ]]; then
  export HOME="$root" XDG_DATA_HOME="$root/data" XDG_CACHE_HOME="$root/cache" XDG_CONFIG_HOME="$root/config"
fi
"$binary"
