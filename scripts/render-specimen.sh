#!/usr/bin/env bash
# Input files come from the same validated, extracted default package as an install.
set -euo pipefail
output=$1 id=$2 version=$3
shift 3
mkdir -p "$output"
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
mkdir "$root/fonts"
for font in "$@"; do
  ln -s "$(realpath "$font")" "$root/fonts/$(basename "$font")"
done
# No system fallback: never label a substitute face as the author's type.
export FONTCONFIG_FILE="$root/fonts.conf"
printf '<fontconfig><dir>%s/fonts</dir><cachedir>%s/cache</cachedir></fontconfig>\n' "$root" "$root" > "$FONTCONFIG_FILE"
file=$(fc-match -f '%{file}' ':weight=regular:slant=roman')
test -f "$file"
family=$(fc-scan -f '%{family[0]}' "$file")
test -n "$family"
case "$id" in
  jetbrains-mono|fira-code|monaspace|cascadia-code) text='Aa 01 != {}' ;;
  inter|source-sans|source-serif) text='Ag Type 012' ;;
  *) text='字渡 山水 01' ;;
esac
pango-view --no-display --background=transparent --foreground='#171717' --margin=2 \
  --hinting=none --pixels --font="$family 68" --text="$text" --output="$output/$id.png"
printf '%s\t%s\t%s\t%s\n' "$id" "$version" "$family" "$text" >> "$output/specimens.tsv"
