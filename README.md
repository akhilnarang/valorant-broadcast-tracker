# vbt: Valorant broadcast tracker

Reads the live round score of VALORANT esports broadcasts off the stream at one frame per
second and sends each new score to
[val-esports-backend](https://github.com/akhilnarang/val-esports-backend).

The tracker is one native Rust binary. Stream decode, the score state machine, Riot
polling, the series map order and publishing run in one process. All image assets (score
glyphs, the digit classifier, strip and pause templates) and the optional scoreboard model
are embedded at build time. Nothing team-specific ships: team tags are read by OCR and by
tag crops the tracker learns while it runs.

## How it works

```text
Twitch HLS ─► read ─► thin ─► decode: 1 fps 1280x720 RGB ─► track ─► val-esports-backend
                                                              ▲      (Unix socket)
                                        Riot esports API (teams, sides, map results)
```

Every frame, vbt reads both score plates by template matching, with a small digit
classifier as a second opinion. A score must read the same twice and normally moves one
round at a time. Anything else waits for more evidence. Riot's esports API supplies the
teams and sides; the on-screen team tags only check that the video is this match. The map name comes from the series map order or the on-screen `CURRENT:`
strip. Tech pauses, timeouts and half-time are read from their overlays. When vbt cannot
trust what it sees it publishes `status: error`.

vbt finds and reads the Twitch stream itself and decodes only the pictures that one frame per second
needs, with FFmpeg's H.264 decoder, which is built in. streamlink steps in where that fails, and it
finds the streams of other sites. The stream is only opened while Riot lists a live match.
[docs/ledger.md](docs/ledger.md) describes the file that `--events-file` writes.

## Workspace

```text
decode/      vbt-decode: FFmpeg's H.264 decoder and scaler, built from source and linked in
vision/      vbt-vision: frames, regions, the exact resampler, plate classifier,
             map-strip anchor and pause recognizer, learned team tag crops
scoreboard/  vbt-scoreboard: readers over the PP-OCRv6 recognition model for the
             buy-phase table, the map strip's name and the team tags
vbt/         the tracker library, the `vbt` binary and `vbt-probe`
assets/      embedded image assets: glyphs, recognizer weights and templates
testdata/    test fixtures; the images are fetched by scripts/fetch-testdata.sh
scripts/     check.sh, which runs every check, and what it uses
deploy/      example systemd unit and launch scripts
```

## Build and test

Runs on Linux only. rustup installs the toolchain that `rust-toolchain.toml` pins. At runtime vbt
needs `streamlink`, and `ffmpeg` only to replay files whose names do not end in `.ts`.

The test images and the scoreboard model are not in git. Fetch the images once before running the
tests; the script needs `curl`, `zstd` and `sha256sum`:

```sh
scripts/fetch-testdata.sh                  # or pass it a local copy of the archive
```

`decode/build.rs` downloads the source of FFmpeg with `curl` and builds its H.264 decoder and its
scaler, once each for debug, release and clippy. That takes a minute or two each time and needs
`xz`, `gcc`, `make` and, on x86_64, `nasm`. Set `VBT_FFMPEG_SOURCE` to the absolute path of a local
copy to skip the download.

`scoreboard/build.rs` downloads the model with `curl` on the first build. To skip the download, set
`VBT_SCOREBOARD_MODEL` to the absolute path of a local copy, or build vbt with
`--no-default-features`. That build has no OCR, so it reads no team tags and never joins a map in
progress.

```sh
scripts/check.sh                           # every check that CI runs, or: scripts/check.sh tests
cargo build --release -p vbt --bin vbt     # target/release/vbt
```

## Run

Any 720p or 1080p recording of the official VCT broadcast works with `--file`. A replay
uses no network and publishes nothing.

```sh
# Replay a file; append one JSON line per tracked event and print canonical lines.
target/release/vbt --file clip.mp4 --canonical --events-file events.jsonl

# Replay with the veto's series order standing in (--map-order is replay-only):
target/release/vbt --file clip.mp4 --map-order Sunset,Split,Ascent

# Live, publishing over BACKEND_SOCKET with the token in VIDEO_TOKEN_FILE
# (both from the environment or a .env in the working directory). Unless both are set, vbt
# runs, publishes nothing and says nothing about it:
target/release/vbt

# Shadow: read everything, never write the token or PUT scores; the ledger goes to
# shadow.jsonl (to stdout without --events-file). It uses the live writer's BACKEND_SOCKET and
# VIDEO_TOKEN_FILE only to ask for the series map order, and reads the token file again for
# each request. Without them it takes map names from the strip alone:
target/release/vbt --shadow --events-file shadow.jsonl

# In-process buy-phase scoreboard. ctx.json has the two teams and their rosters:
# {"teams": [{"tag": "TL", "players": ["nAts", ...]}, {"tag": "G2", "players": ["leaf", ...]}]}
target/release/vbt --file clip.mp4 --scoreboard-context ctx.json
```

`vbt-scoreboard` runs the scoreboard reader on its own. Its flags and the framing of `--serve` are in
the module doc of [scoreboard/src/main.rs](scoreboard/src/main.rs).

Publishing needs a running val-esports-backend whose `VIDEO_TOKEN_FILE` points at the same file
as the tracker's.

`target/release/vbt --help` lists the other flags.

`vbt-probe` prints what each reader sees, for debugging:

```sh
cargo build --release -p vbt --bin vbt-probe
target/release/vbt-probe --rgb DIR [--teams G2,TL]   # decoded .rgb + .json dumps; --teams adds the OCR tag read
target/release/vbt-probe --video clip.mp4 [--teams G2,TL]
```

## Deployment

[deploy/](deploy/) has a systemd user unit and launch scripts that pin streamlink. See
[deploy/README.md](deploy/README.md) for the layout and the `VIDEO_TOKEN_FILE` contract with
val-esports-backend.

## Push contract

The tracker writes to val-esports-backend over its Unix socket; the backend's `VideoScore` schema
defines the body. `vbt/tests/push.rs` compares this example with a real one.

```json
{
  "status": "ok",
  "observed_at": 1790501615,
  "map_number": 2,
  "teams": [
    {"code": "EDG", "name": "EDward Gaming", "score": 5, "side": "red"},
    {"code": "LOUD", "name": "LOUD", "score": 8, "side": "blue"}
  ],
  "pause": {"kind": "tech_pause", "since": 120}
}
```

- **Request**: `PUT /api/v1/video/score`. Only the answer `204` counts as stored. The backend
  answers `401` to a bad or missing token and `422` to an invalid body. The tracker gives up after 2 s,
  logs any other answer, and tries again with the next write.
- **When**: at once when the score, the status, the map number, a side or the pause changes, and
  otherwise every 30 s. It writes only while Riot lists the match live, a map is tracked and the stream
  delivers frames. Nothing announces the end of a match.
- `observed_at` is the time of the write in Unix seconds.
- `teams` is sorted by code. `side` is `blue` for the team on the broadcast's left score plate and `red`
  for the right, as the tracker publishes it, so a side correction is a new state even at a tied score.
- `pause` is present from a `tech_pause`, a `timeout` or a `halftime` until play returns. `since` is
  seconds since the tracker started, not Unix time: it only tells two pauses apart. A `reason` can
  follow.
- `status` is `ok` while a read has matched within 90 s, or a pause is on. It is `error` once the map
  has ended, while a suspect score is held, while a side reversal is pending, while consistent reads
  have disagreed with the tracked score for 20 s (at least 3 of them), and after 90 s without a match.
  A pause lifts only the last of these.
- A body with `error` still carries a score: the last tracked one, during a hold the one before it, and
  during a pending reversal the last published score and sides. While a reversal is pending on a map
  that has not been published yet, nothing is written.
- **Auth**: at startup the tracker writes a random token to `VIDEO_TOKEN_FILE` (mode 600) and sends it as
  `X-Video-Token`; the backend compares it with that file. A live run sends the same token when it
  fetches `GET /api/v1/video/context?codes=<riot codes>` for the series map order. A 404 leaves the
  strip as the name source.

## Known limits

- If Riot initially reports swapped sides, a wrong winner can be published until Riot
  reverses them (3 m 39 s in the worst observed reversal), or for the whole map if Riot
  never reverses a wrong attribution, or reverses it too late: a reversal still pending when
  the map ends is never applied. The correction publishes the corrected score as a
  new state, which replaces the wrong one; it cannot take back the publications already
  sent. A reversal is applied only after Riot has reported it for 120 s, and the tracker
  reports `error` while one is pending. The tracker never withholds scores at map start
  waiting for a reversal.
- A tracker that starts mid-map joins only after 60 s of corroborated reads (Riot's
  in-progress game with explicit sides, this match's tags in Riot's order, a stable non-zero
  score, and a strip that names the game and agrees with the series map order). Until then
  nothing is published for that map. A strip that names nothing cannot join, and a pause
  overlay resets the series, so a mid-map start around a pause takes at least 60 s of
  unpaused reads to adopt. A team whose tag the OCR cannot read on that broadcast, and has
  no learned crop for, cannot join either.
- A map stays untracked, and unpublished, while neither strip reader can read its name (a new
  HUD, a covered strip). Only a map whose 0-0 the tracker sees can take its name from the series
  map order instead.
- Only one stream at a time, so one live match.
- Only H.264 video can be read, live or from a file. A stream or a `.ts` file must be MPEG-TS with
  access unit delimiters, which is what Twitch sends: anything else, such as fragmented MP4 segments,
  is not read, and mostly fails with `not an H.264 transport stream`.
- SIGINT and SIGTERM do not end a replay from a pipe while the pipe is silent.
- A `.ts` recording with more than 512 KB of audio before its video (about 35 s at 96 kbit/s,
  20 s at 160 kbit/s) fails with `not an H.264 transport stream`. Copy the video to an MP4 file first:
  `ffmpeg -analyzeduration 100M -probesize 100M -i clip.ts -map 0:v -c copy clip.mp4`.

## Licence

The code is MIT licensed; see [LICENSE](LICENSE). The scoreboard model is Apache-2.0, the FFmpeg
libraries in the binary are LGPL-2.1-or-later, and the broadcast frames and crops belong to Riot
Games; see [NOTICE](NOTICE).

vbt isn't endorsed by Riot Games and doesn't reflect the views or opinions of Riot Games
or anyone officially involved in producing or managing Riot Games properties. Riot Games,
and all associated properties are trademarks or registered trademarks of Riot Games, Inc.
