# Deploying with systemd

This directory is an example of running vbt as a live writer under a systemd user unit.
Everything lives in one install directory, `~/vbt`; change the paths in `vbt.service` to
use another one.

| Piece | Path |
| --- | --- |
| unit | `~/.config/systemd/user/vbt.service` |
| binary | `~/vbt/vbt` |
| launch scripts | `~/vbt/launch-primary.sh` (live writer), `~/vbt/launch.sh` (shadow) |
| streamlink | `~/vbt/tools/` (a Python venv) |
| ffmpeg | `~/vbt/ffmpeg` (a static build of only what vbt uses) |
| runtime state | `~/vbt/data/` |

`data/` holds `video-token` (written by each live start, mode 600), `video-token.lock`
(locked by the running live writer), `vbt-events.jsonl`
(the `--events-file` ledger, append-only), `vbt.log` (the writer's stdout and stderr) and
`tag-crops/`, the team tag crops vbt learns at runtime. The shadow script writes
`shadow-events.jsonl`, `shadow.log` and its own `shadow-tag-crops/` there too, so a shadow
run never changes the live writer's crops. Deleting either crop directory is safe: the crops
are learned again from the next frames the OCR reads.

## Pinned tools

vbt runs `streamlink` and `ffmpeg` from `PATH`. The launch scripts set `PATH` to the two
pinned binaries and exit if either one resolves anywhere else or if ffmpeg lacks a filter they
look for:

- `~/vbt/tools/bin/streamlink`: streamlink in a venv. Do not use 8.6.1 or older: 8.6.2 fixes
  GHSA-j7pf-m7gx-jr33 (local file read via `file://` in DASH `Location` tags).
- `~/vbt/ffmpeg`: built by `deploy/build-ffmpeg.sh` with only what vbt uses.
  It takes about 12 MB of RSS less than a full static build, which works as well, at the same speed.
  It decodes only H.264 in MPEG-TS or MP4, which is what Twitch and YouTube send live. streamlink
  needs a full build to join separate video and audio streams, which live streams do not have.

vbt finds and reads a Twitch stream itself, but streamlink is still required. It resolves the
channel when vbt's own requests to Twitch fail, it resolves every source that is not Twitch, and it
reads the streams vbt cannot, such as encrypted ones.

Without a live match vbt runs alone, in 6 MB of RSS before the first match and 11 MB after one.
While it reads a 720p30 stream, vbt takes about 15 MB, 18 MB at its peak, and ffmpeg 26 to 29 MB.
When streamlink has to resolve the source, that adds just under 30 MB for a few seconds. A stream it
has to read keeps it running, at about 60 MB.

If `vbt.log` says on every connection that streamlink resolves the stream instead, Twitch no longer
accepts vbt's own requests, and the constants at the top of `vbt/src/hls.rs` need an update. Scores
still arrive meanwhile.

The scripts also set two glibc malloc variables, which all three programs read.
`MALLOC_MMAP_THRESHOLD_=131072` returns every freed buffer above 128 KiB to the system: glibc
otherwise raises that limit to the size of a video frame and keeps them. vbt always sets it for
ffmpeg, which saves 7 MB there. `MALLOC_ARENA_MAX=1` keeps the threads on one heap. In the
scripts the two save about 1 MB in vbt and 1 MB more in ffmpeg.

`RTEN_NUM_THREADS=1` is for `rten`, the library that runs the recognition model. vbt gives it a
thread pool of its own (`--scoreboard-threads`), but it also starts one with a thread
per physical core that stays idle. The variable makes that one thread.

Create `tools/` once. The venv's scripts have absolute shebangs, so moving or recreating
the directory breaks them. Upgrade streamlink in place and restart the unit.

## First install

Start in a checkout of this repository. `deploy/build-ffmpeg.sh` says what it needs, and takes a
minute or two:

```sh
mkdir -p ~/vbt ~/.config/systemd/user
cp deploy/vbt.service ~/.config/systemd/user/
deploy/build-ffmpeg.sh
cd ~/vbt && uv venv --python 3.11 tools
uv pip install --python tools/bin/python "streamlink==8.6.2"
systemctl --user daemon-reload
systemctl --user enable vbt.service
```

Uncomment `Environment=BACKEND_SOCKET=` in `~/.config/systemd/user/vbt.service`, set it to the
backend's Unix socket and run `systemctl --user daemon-reload` again.

## Release

Build in a checkout of this repository, then copy into the install directory:

```sh
git pull
cargo build --release -p vbt --bin vbt

install -m 755 target/release/vbt ~/vbt/vbt
install -m 755 deploy/launch-primary.sh deploy/launch.sh ~/vbt/

systemctl --user restart vbt.service
sleep 20                                         # longer than the unit's RestartSec
systemctl --user show vbt.service -p NRestarts   # expect 0
```

If `deploy/build-ffmpeg.sh` has changed since `~/vbt/ffmpeg` was built, run it again before the
restart. If the launch script exits, `NRestarts` rises and the reason is in
`journalctl --user -u vbt.service`.

Before a release that changes what vbt reads, run the new build next to the live writer during a
match and compare the two ledgers. Give it `--shadow` and an `--events-file` and `--tag-crops` of
its own.

A release does not touch `tools/` or `data/`. No previous binary is kept: to roll back,
check out the revision you want and repeat the release steps.

## When something fails

| Situation | What vbt does |
| --- | --- |
| Riot lists no live match | The stream stays closed. vbt keeps asking Riot. |
| The stream stalls or ends | A long ad break counts as a stall. A stall, or an end while Riot lists the match live, is a failure of that source: vbt stops ffmpeg and any streamlink, waits and connects again. After three failures in a row it leaves the source out for a while and takes the next one. The map goes on where it was. The waits are constants in `vbt/src/stream.rs`. |
| ffmpeg or the network falls further behind than the playlist reaches back, 30 s on Twitch | It logs that and goes on with the oldest segment still listed. |
| ffmpeg does not start | A failure too, but vbt tries again at once. |
| Riot's API fails | It keeps the last details, logs the failure and asks again. |
| The backend does not answer, or refuses | It logs that and writes again with the next change, or after 30 s. |
| No score can be read for 90 s | It publishes `error`, unless a pause is on. |
| Neither the series map order nor the strip names the map | It does not track the map and publishes nothing for it. |
| Riot swaps the sides | It publishes `error` for up to 120 s, then the corrected score. |
| vbt starts in the middle of a map | It publishes nothing until at least 60 s of reads agree. The [known limits](../README.md#known-limits) list what they need. |
| The recognition model does not load | It logs a warning, names maps from the templates and reads team tags only from the crops it has learned. With `--scoreboard-context` it exits. |

## Token file

Only one live writer runs per token file: a second one exits at startup and names the lock that the
first one holds. The backend's `VIDEO_TOKEN_FILE` must point at the same file as the tracker's
(`~/vbt/data/video-token`).
