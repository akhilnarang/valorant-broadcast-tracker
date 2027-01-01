#!/bin/bash
# vbt shadow reader: reads and logs everything, never writes the token or PUTs scores.
# Same pinned streamlink as launch-primary.sh; ledger and log live in data/.
cd "$(dirname "$0")" || exit 1
DIR="$(pwd -P)"

STREAMLINK_BIN="$DIR/tools/bin/streamlink"
# streamlink ships inside the install directory; abort instead of falling back to a
# host-global tool.
if [ ! -x "$STREAMLINK_BIN" ]; then
  echo "launch: missing $STREAMLINK_BIN; this install has no streamlink env (see deploy/README.md)" >&2
  exit 1
fi
PATH="$(dirname "$STREAMLINK_BIN"):/usr/local/bin:/usr/bin:/bin"
export PATH

# Freed frame-sized buffers go back to the system instead of staying in the heap, and the
# model library's own thread pool, which vbt does not use, gets one thread instead of one
# per core (see deploy/README.md).
export MALLOC_ARENA_MAX=1 MALLOC_MMAP_THRESHOLD_=131072 RTEN_NUM_THREADS=1

mkdir -p "$DIR/data"
unset BACKEND_SOCKET VIDEO_TOKEN_FILE
exec nice -n 10 taskset -c 0 "$DIR/vbt" \
  --source https://www.twitch.tv/valorant \
  --shadow --verbose \
  --events-file "$DIR/data/shadow-events.jsonl" \
  --tag-crops "$DIR/data/shadow-tag-crops" \
  >> "$DIR/data/shadow.log" 2>&1
