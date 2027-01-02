#!/bin/bash
# vbt live writer: ./vbt with the pinned streamlink, which PUTs scores to the
# backend over BACKEND_SOCKET, authenticating with the token in VIDEO_TOKEN_FILE.
cd "$(dirname "$0")" || exit 1
DIR="$(pwd -P)"

# vbt runs the first `streamlink` on PATH, so PATH starts with the pinned one.
STREAMLINK_BIN="$DIR/tools/bin/streamlink"
# streamlink ships inside the install directory; abort instead of falling back to a
# host-global tool.
if [ ! -x "$STREAMLINK_BIN" ]; then
  echo "launch-primary: missing $STREAMLINK_BIN; this install has no streamlink env (see deploy/README.md)" >&2
  exit 1
fi
PATH="$(dirname "$STREAMLINK_BIN"):/usr/local/bin:/usr/bin:/bin"
export PATH

# Freed frame-sized buffers go back to the system instead of staying in the heap, and the
# model library's own thread pool, which vbt does not use, gets one thread instead of one
# per core (see deploy/README.md).
export MALLOC_ARENA_MAX=1 MALLOC_MMAP_THRESHOLD_=131072 RTEN_NUM_THREADS=1

mkdir -p "$DIR/data"
export BACKEND_SOCKET="${BACKEND_SOCKET:?set BACKEND_SOCKET to the backend Unix socket}"
export VIDEO_TOKEN_FILE="$DIR/data/video-token"

exec nice -n 10 taskset -c 0 "$DIR/vbt" \
  --source https://www.twitch.tv/valorant \
  --source https://www.twitch.tv/valorant_emea \
  --source https://www.twitch.tv/valorant_americas \
  --source https://www.twitch.tv/valorant_pacific \
  --canonical --verbose \
  --events-file "$DIR/data/vbt-events.jsonl" \
  >> "$DIR/data/vbt.log" 2>&1
