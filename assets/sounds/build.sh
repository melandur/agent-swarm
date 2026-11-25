#!/bin/sh
# Regenerate the synthesized notification sounds (assets/sounds/*.oga) from
# generate.py (akx.sh makes the others): synthesize the WAVs, encode them to
# Ogg Vorbis. Needs python3 and ffmpeg (with libvorbis).
# Usage: assets/sounds/build.sh [name...]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
python3 -I "$here/generate.py" "$tmp" "$@" >/dev/null
for wav in "$tmp"/*.wav; do
    name=$(basename "$wav" .wav)
    ffmpeg -nostdin -y -loglevel error -i "$wav" -c:a libvorbis -q:a 5 \
        -map_metadata -1 -fflags +bitexact -flags:a +bitexact "$here/$name.oga"
    echo "$here/$name.oga"
done
