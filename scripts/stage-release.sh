#!/usr/bin/env bash
# GitHub Release assets are flat: the download name, manifest URL, and the
# filename consumed by sha256sum -c must refer to exactly the same file.
set -euo pipefail
root=$1
out=$2
mkdir "$out"
while IFS= read -r -d '' file; do
  name=$(basename "$file")
  case "$name" in
    *.AppImage|*.deb|*.rpm|*.dmg|*.app.tar.gz|*setup.exe|*.AppImage.sig|*.app.tar.gz.sig|*setup.exe.sig|*.cdx.json) ;;
    *) continue ;;
  esac
  if [[ -e "$out/$name" ]]; then
    echo "Duplicate release asset: $name" >&2
    exit 1
  fi
  cp "$file" "$out/$name"
done < <(find "$root" -type f -print0)
cp "$root/latest.json" "$out/latest.json"
(
  cd "$out"
  shopt -s nullglob
  for pattern in '*.AppImage' '*.deb' '*.rpm' '*.dmg' '*.app.tar.gz' '*setup.exe' '*.cdx.json'; do
    compgen -G "$pattern" >/dev/null || { echo "Missing release asset: $pattern" >&2; exit 1; }
  done
  sha256sum -- * > SHA256SUMS
  sha256sum -c SHA256SUMS
)
