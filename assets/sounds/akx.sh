#!/bin/sh
# Re-import the bundled sounds from akx/Notifications (Aarni Koskela; CC0,
# see CREDITS): download them at a fixed commit, bring each to the level of
# the synthesized ones (level.py) and encode it to assets/sounds/<name>.oga.
# Needs curl, python3 and ffmpeg (with libvorbis).
# Usage: assets/sounds/akx.sh [Original_Name...]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
commit=db184d33834a94028b6600d155d312ce7b704e8d
base="https://raw.githubusercontent.com/akx/Notifications/$commit/OGG"

# akx's name -> ours: lowercase, "_" -> "-"; Doorbell and Glass are taken
# by synthesized sounds.
ours() {
    case $1 in
        Doorbell) echo doorbell2 ;;
        Glass) echo glass2 ;;
        *) echo "$1" | tr 'A-Z_' 'a-z-' ;;
    esac
}

all="Alarmed Beeper Belligerent Calm Chord Chord2 Chord2_Rev Cloud Doorbell
Enharpment Flit_Flute Glass Glisten Glitch Information_Bell Information_Block
Jinja Jinja2 Koto Modular Newsflash Newsflash_Bright PizzaBox Polite
Ponderous Reverie Sharp Sonar Taptap Tech Unphased Unstrung WahsUp
Whistleronic Whistleronic-Down Woodblock"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for src in ${*:-$all}; do
    curl -sfL "$base/$src.ogg" -o "$tmp/in.ogg" || { echo "cannot download $src" >&2; exit 1; }
    ch=$(ffprobe -v error -select_streams a:0 -show_entries stream=channels -of csv=p=0 "$tmp/in.ogg")
    gain=$(ffmpeg -nostdin -loglevel error -i "$tmp/in.ogg" -f f32le -ar 48000 - |
        python3 -I "$here/level.py" "$ch")
    out="$here/$(ours "$src").oga"
    ffmpeg -nostdin -y -loglevel error -i "$tmp/in.ogg" -af "volume=${gain}dB" \
        -c:a libvorbis -q:a 5 -map_metadata -1 -fflags +bitexact -flags:a +bitexact "$out"
    echo "$out ($gain dB)"
done
