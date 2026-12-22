#!/bin/sh
# Starts the recs shim: a static binary that runs on glibc and musl (Alpine) Stash alike.
# Stash may unpack plugins without the executable bit, so set it if missing.
bin="$(dirname "$0")/bin/recs-shim"
[ -x "$bin" ] || chmod +x "$bin" 2>/dev/null
exec "$bin" "$@"
