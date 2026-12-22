#!/usr/bin/env bash
# Generates small test clips for the local Stash. Idempotent: existing clips are kept.
# Usage: dev/make-clips.sh <out_dir> [count]
set -euo pipefail
out=${1:?usage: make-clips.sh <out_dir> [count]}
count=${2:-24}
command -v ffmpeg >/dev/null || { echo "ffmpeg is required" >&2; exit 1; }
mkdir -p "$out"
sizes=(640x360 854x480 1280x720)
for i in $(seq 1 "$count"); do
  f=$(printf '%s/clip-%02d.mp4' "$out" "$i")
  [[ -s $f ]] && continue
  size=${sizes[$(( i % ${#sizes[@]} ))]}
  dur=$(( 6 + (i * 7) % 40 ))
  ffmpeg -loglevel error -y -f lavfi -i "testsrc2=size=${size}:rate=24:duration=${dur}" \
    -f lavfi -i "sine=frequency=$(( 200 + i * 20 )):duration=${dur}" \
    -c:v libx264 -preset ultrafast -crf 35 -pix_fmt yuv420p -c:a aac -b:a 32k -shortest "$f"
done
echo "$(ls "$out" | wc -l) clips in $out"
