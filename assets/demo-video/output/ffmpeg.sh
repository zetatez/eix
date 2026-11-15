#!/usr/bin/env bash
# Encode the 1080p demo for Bilibili from the committed frames, captions and
# audio mix. Nothing is downloaded; every input already lives in this repo.
#
#   assets/demo-video/output/ffmpeg.sh [out.mp4]
#
# The concat list is built from frames/manifest.txt (path<TAB>start<TAB>dur),
# so a scene is on screen for exactly the length the manifest states.
set -euo pipefail

ROOT="$(cd "$(dirname "$(readlink -f "$0")")/../../.." && pwd)"
FRAMES="$ROOT/assets/demo-video/frames"
AUDIO="$ROOT/assets/demo-video/audio"
OUT="$ROOT/assets/demo-video/output"
MP4="${1:-$OUT/eix-demo-1080p.mp4}"
SRT="$FRAMES/captions.srt"
MIX="$AUDIO/mix.wav"
FPS=30

mkdir -p "$OUT"
LIST="$(mktemp)"
trap 'rm -f "$LIST"' EXIT

total=0
last=""
while IFS=$'\t' read -r name start dur; do
    [ -n "$name" ] || continue
    printf "file '%s/%s'\nduration %s\n" "$FRAMES" "$name" "$dur" >>"$LIST"
    total=$((total + dur))
    last="$name"
done <"$FRAMES/manifest.txt"

# The concat demuxer takes the final frame's duration from a following "file"
# line, so the last entry is repeated with no duration of its own.
printf "file '%s/%s'\n" "$FRAMES" "$last" >>"$LIST"

if [ "$total" -ne 360 ]; then
    echo "manifest totals ${total}s, expected 360s" >&2
    exit 1
fi

ffmpeg -hide_banner -y \
    -f concat -safe 0 -i "$LIST" \
    -i "$MIX" \
    -i "$SRT" \
    -map 0:v:0 -map 1:a:0 -map 2:s:0 \
    -vf "scale=1920:1080:flags=lanczos,fps=${FPS},format=yuv420p" \
    -c:v libx264 -profile:v high -level 4.1 -preset slow -crf 19 \
    -g 60 -keyint_min 30 -sc_threshold 0 \
    -c:a aac -profile:a aac_low -b:a 192k -ar 48000 -ac 2 \
    -c:s mov_text -metadata:s:s:0 language=chi \
    -disposition:s:0 default \
    -movflags +faststart \
    -t "$total" \
    "$MP4"

echo "wrote $MP4"
