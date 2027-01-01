//! Stream loop tests.

use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize as _;
use tear_pbt::prelude::*;
use vbt::context::teams_match;
use vbt::hls::API_VARIABLE;
use vbt::stream::{self, SOURCE_BENCH, SOURCE_FAILURES, SourcePool};
use vbt::tracker::{Riot, ScoreMap, Sides, Team, Tracker};
use vbt_vision::templates::Templates;

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn test_source_pool_benches_and_recovers() {
    let mut pool = SourcePool::new(&["a".to_string(), "b".to_string()]);
    let now = Instant::now();

    assert_eq!(pool.choose(now), "a");
    pool.fail("a", now);
    pool.fail("a", now);
    assert!(pool.fail("a", now), "third failure should bench the source");
    assert_eq!(pool.choose(now), "b");
    pool.fail("b", now);
    pool.fail("b", now);
    pool.fail("b", now);
    assert_eq!(pool.choose(now), "", "all benched");
    let later = now + SOURCE_BENCH + Duration::from_secs(1);
    assert_eq!(pool.choose(later), "a", "after the bench expires");
}

/// What happens to the chosen source.
#[derive(Clone, Debug)]
enum Connection {
    Fails,
    Ends,
    Runs(u64),
}

// deploy/README.md: a source that fails three times in a row is left out for a while. No other
// source is, and the pool stays with one until then.
#[tear_pbt::test(runs = 1000)]
fn test_source_pool_leaves_out_only_what_failed_in_a_row() {
    let bench = SOURCE_BENCH.as_secs();
    let connections = gens::constant_from([
        Connection::Fails,
        Connection::Fails,
        Connection::Ends,
        Connection::Runs(1),
        Connection::Runs(bench - 1),
        Connection::Runs(bench),
    ]);
    property(gens::vec(connections, 0..=30), |_cx, connections| {
        let mut pool = SourcePool::new(&["a".to_string(), "b".to_string()]);
        let mut now = Instant::now();
        let mut failures = [0; 2];
        let mut out_until = [now; 2];
        let mut last = None;
        for connection in connections {
            let url = pool.choose(now);
            let free = out_until.map(|until| until <= now);
            let source = last
                .filter(|source: &usize| free[*source])
                .or_else(|| free.iter().position(|free| *free));
            prop_assert_eq!(&url, source.map_or("", |source| ["a", "b"][source]));
            last = source;
            match (connection, source) {
                (Connection::Runs(seconds), _) => now += Duration::from_secs(seconds),
                (_, None) => {}
                (Connection::Ends, Some(source)) => {
                    pool.success(&url);
                    failures[source] = 0;
                }
                (Connection::Fails, Some(source)) => {
                    failures[source] += 1;
                    let out = failures[source] == SOURCE_FAILURES;
                    prop_assert_eq!(pool.fail(&url, now), out);
                    if out {
                        failures[source] = 0;
                        out_until[source] = now + SOURCE_BENCH;
                    }
                }
            }
        }
    })
    .check();
}

// The context is bound by team codes, not match id.
#[test]
fn test_teams_match_binds_by_code() {
    let case = |wanted: &[&str], got: &[&str]| {
        (
            wanted.iter().map(ToString::to_string).collect::<Vec<_>>(),
            got.iter().map(ToString::to_string).collect::<Vec<_>>(),
        )
    };
    let (w, g) = case(&["LOUD", "EDG"], &["LOUD", "EDG"]);
    assert!(teams_match(&w, &g), "exact codes");
    let (w, g) = case(&["loud", " EDG "], &["LOUD", "EDG"]);
    assert!(teams_match(&w, &g), "case and space insensitive");
    let (w, g) = case(&["EDG"], &["LOUD", "EDG"]);
    assert!(teams_match(&w, &g), "a tag may stand in for a name");
    let (w, g) = case(&["LOUD", "EDG"], &["GAM", "DEL"]);
    assert!(!teams_match(&w, &g), "another match is refused");
    let (w, g) = case(&["LOUD"], &[]);
    assert!(!teams_match(&w, &g), "an empty response is refused");
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// Writes `script` as the shell program `name` in `dir`.
fn program(dir: &std::path::Path, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A Riot boundary with a live match. It counts how often the tracker asks for the match, which it
/// does with every frame.
struct Live(Arc<AtomicUsize>);

impl Riot for Live {
    fn live_now(&self) -> bool {
        true
    }

    fn has_event(&self) -> bool {
        false
    }

    fn match_id(&self) -> String {
        self.0.fetch_add(1, Ordering::SeqCst);
        String::new()
    }

    fn teams(&self) -> Vec<Team> {
        Vec::new()
    }

    fn sides(&self, _match_id: &str, _map_number: i64) -> Option<Sides> {
        None
    }

    fn listed_order(&self, _match_id: &str) -> Sides {
        Sides::default()
    }

    fn map_number(&self, maps_played: i64) -> i64 {
        maps_played + 1
    }

    fn game_state(&self, _map_number: i64) -> Option<String> {
        None
    }

    fn game_wins(&self) -> ScoreMap {
        ScoreMap::new()
    }

    fn best_of(&self) -> i64 {
        0
    }
}

/// The decoder must get every broadcast segment once, from three behind live up to the one Twitch
/// is still receiving, and no stitched ad: its frames would be read as broadcast. An ad ends
/// at its `END-DATE`, or the video after it is lost. So is every segment of a channel whose
/// prefetch segments are missing, unless they are read once finished. A truncated prefetch
/// segment must resume from the finished one without duplicating or dropping bytes. A failed
/// playlist request must back off for `RETRY`. A sequence at `u64::MAX` must be delivered once
/// without wrapping. vbt must find the 720p playlist without streamlink (including from
/// `#EXT-X-MEDIA` names, spaced attributes, and skipping portrait variants), prefer `live` over
/// smaller transcodes, report a 404 channel
/// as offline without calling streamlink, and still get there through streamlink when Twitch
/// refuses the token or the page is not Twitch's. Only a low-latency stream may be anchored at any
/// size: with others, scores would come 0.5 s later. The frames of a stream must reach the tracker.
/// When the prefetch segment after a truncated one could be read, vbt passed it on and dropped the
/// rest of the truncated one, up to 2 s of video.
#[test]
fn test_live_feeds_broadcast_segments_without_ads() {
    const LIVE: &str = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXT-X-DATERANGE:ID=\"a\",CLASS=\"twitch-stitched-ad\",DURATION=9.0,\
        START-DATE=\"2026-12-23T20:00:00.500Z\",END-DATE=\"2026-12-23T20:00:00.750Z\"\n\
        #EXT-X-PROGRAM-DATE-TIME:2026-12-23T20:00:00Z\n\
        #EXTINF:0.250,live\n1\n#EXTINF:0.250,live\n2\n#EXTINF:0.250,\n3\n#EXTINF:0.250,live\n4\n";
    let _guard = ENV_LOCK.lock().unwrap();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    let (retry_tx, retry_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let live = |second: &str| {
            format!("{LIVE}#EXT-X-TWITCH-PREFETCH:5p\n#EXT-X-TWITCH-PREFETCH:{second}\n")
        };
        let ended = format!("{LIVE}#EXTINF:0.250,live\n5\n#EXTINF:0.250,live\n6\n#EXT-X-ENDLIST\n");
        let mut playlists = [Some(live("missing")), None, Some(ended.clone())]
            .into_iter()
            .chain(
                [Some(live("6")), Some(live("6")), Some(ended)]
                    .into_iter()
                    .cycle(),
            );
        let mut error_at: Option<Instant> = None;
        let grant = r#"{"data":{"streamPlaybackAccessToken":{"value":"t","signature":"s"}}}"#;
        let mut channel_granted = false;
        let renditions: String = format!(
            "#EXT-X-STREAM-INF:CODECS=\"avc1,mp4a\", IVS-GROUPS=\"PORTRAIT\", \
            STABLE-VARIANT-ID=\"720p30\"\nhttp://{address}/portrait\n"
        ) + &["1080p60", "720p60", "720p", "480p30"]
            .map(|name| {
                format!(
                    "#EXT-X-STREAM-INF:CODECS=\"avc1,mp4a\", STABLE-VARIANT-ID=\"{name}\"\n\
                    http://{address}/{}\n",
                    if name == "720p" { "live.m3u8" } else { name }
                )
            })
            .concat();
        let source_renditions = format!(
            "#EXT-X-STREAM-INF:RESOLUTION=1920x1080,STABLE-VARIANT-ID=\"live\"\n\
            http://{address}/max-seq.m3u8\n\
            #EXT-X-STREAM-INF:RESOLUTION=854x480,STABLE-VARIANT-ID=\"480p30\"\n\
            http://{address}/480p30\n"
        );
        let media_renditions = format!(
            "#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"g720\",NAME=\"720p60 (source)\"\n\
            #EXT-X-STREAM-INF:CODECS=\"avc1,mp4a\",VIDEO=\"g720\"\n\
            http://{address}/last.m3u8\n"
        );
        for client in server.incoming() {
            let mut client = client.unwrap();
            let mut request = BufReader::new(&client);
            let head: Vec<_> = (&mut request)
                .lines()
                .map_while(|line| line.ok().filter(|line| !line.is_empty()))
                .collect();
            let path = head[0].split(' ').nth(1).unwrap();
            let (status, body): (&str, Vec<u8>) = match path {
                "/gql" => {
                    let mut request = serde_json::Deserializer::from_reader(request);
                    let query = serde_json::Value::deserialize(&mut request).unwrap();
                    let login = query["variables"]["login"].as_str().unwrap();
                    assert!(["channel", "source", "media", "offline"].contains(&login));
                    if login == "channel" && channel_granted {
                        ("401 Unauthorized", "{}".into())
                    } else {
                        if login == "channel" {
                            channel_granted = true;
                        }
                        ("200 OK", grant.into())
                    }
                }
                path if path.starts_with("/api/v2/channel/hls/channel.m3u8?")
                    && path.contains("&sig=s&token=t&") =>
                {
                    ("200 OK", renditions.clone().into())
                }
                path if path.starts_with("/api/v2/channel/hls/source.m3u8?")
                    && path.contains("&sig=s&token=t&") =>
                {
                    ("200 OK", source_renditions.clone().into())
                }
                path if path.starts_with("/api/v2/channel/hls/media.m3u8?")
                    && path.contains("&sig=s&token=t&") =>
                {
                    ("200 OK", media_renditions.clone().into())
                }
                path if path.starts_with("/api/v2/channel/hls/offline.m3u8?") => (
                    "404 Not Found",
                    br#"[{"type":"error","error":"Transcode does not exist"}]"#.to_vec(),
                ),
                "/live.m3u8" => {
                    if let Some(playlist) = playlists.next().unwrap() {
                        if let Some(at) = error_at.take() {
                            retry_tx.send(at.elapsed()).unwrap();
                        }
                        ("200 OK", playlist.into())
                    } else {
                        error_at = Some(Instant::now());
                        ("500 Internal Server Error", Vec::new())
                    }
                }
                "/max-seq.m3u8" => (
                    "200 OK",
                    "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:18446744073709551615\n\
                    #EXTINF:0.250,live\nlast\n#EXTINF:0.250,live\nwrapped\n#EXT-X-ENDLIST\n"
                        .into(),
                ),
                "/last.m3u8" => (
                    "200 OK",
                    "#EXTM3U\n#EXTINF:0.250,live\n1\n#EXT-X-ENDLIST\n".into(),
                ),
                "/small.m3u8" => (
                    "200 OK",
                    "#EXTM3U\n#EXTINF:2.200,live\nbars-720\n\
                    #EXT-X-TWITCH-PREFETCH:missing\n#EXT-X-ENDLIST\n"
                        .into(),
                ),
                "/large.m3u8" => (
                    "200 OK",
                    "#EXTM3U\n#EXTINF:2.200,live\nbars-1080\n#EXT-X-ENDLIST\n".into(),
                ),
                "/5p" => {
                    client
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n/5",
                        )
                        .unwrap();
                    continue;
                }
                "/5" => ("200 OK", b"/5p".to_vec()),
                "/bars-720" => ("200 OK", include_bytes!("bars-720.ts").to_vec()),
                "/bars-1080" => ("200 OK", include_bytes!("bars-1080.ts").to_vec()),
                "/missing" => ("404 Not Found", Vec::new()),
                segment => ("200 OK", segment.into()),
            };
            let length = body.len();
            write!(
                client,
                "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            client.write_all(&body).unwrap();
        }
    });
    let dir = std::env::temp_dir().join(format!("vbt-hls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let original = std::env::var_os("PATH");
    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        std::env::set_var("PATH", &dir);
        std::env::set_var(API_VARIABLE, format!("http://{address}"));
    }
    let runtime = runtime();
    let mut runs = Vec::new();
    const PAGE: &str = "https://www.twitch.tv/channel";
    const SOURCE_PAGE: &str = "https://www.twitch.tv/source";
    const MEDIA_PAGE: &str = "https://www.twitch.tv/media";
    const OFFLINE_PAGE: &str = "https://www.twitch.tv/offline";
    const OTHER_PAGE: &str = "https://example.invalid/live";
    const WHOLE: &str = "/2/4/5p/6";
    for (page, resolved, expected, low_latency) in [
        (PAGE, None, WHOLE, true),
        (PAGE, Some("live"), WHOLE, true),
        (SOURCE_PAGE, None, "/last", false),
        (MEDIA_PAGE, None, "/1", false),
        (OTHER_PAGE, Some("live"), WHOLE, true),
        (OFFLINE_PAGE, None, "", false),
    ] {
        if let Some(name) = resolved {
            let answer = format!(r#"{{"type":"hls","url":"http://{address}/{name}.m3u8"}}"#);
            program(&dir, "streamlink", &format!("echo '{answer}'"));
        } else {
            let _ = std::fs::remove_file(dir.join("streamlink"));
        }
        let (output, mut chunks) = tokio::sync::mpsc::channel(64);
        let feeder = runtime.spawn(vbt::hls::feed(page, output));
        let mut read = Vec::new();
        while let Some(chunk) = chunks.blocking_recv() {
            assert!(chunk.anchor_large);
            assert_eq!(chunk.low_latency, low_latency);
            read.extend(chunk.bytes);
        }
        let _ = runtime.block_on(feeder).unwrap();
        runs.push((String::from_utf8(read).unwrap(), expected));
    }
    let mut lives = Vec::new();
    for name in ["small", "large"] {
        let answer = format!(r#"{{"type":"hls","url":"http://{address}/{name}.m3u8"}}"#);
        program(&dir, "streamlink", &format!("echo '{answer}'"));
        let frames = Arc::new(AtomicUsize::new(0));
        let mut tracker = Tracker::new(
            Templates::load_embedded().unwrap(),
            None,
            Box::new(Live(frames.clone())),
            None,
            None,
        );
        let loads = Cell::new(0);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut lines = Vec::new();
        stream::live(
            runtime.handle(),
            &cancel,
            &mut tracker,
            &|_| {
                loads.set(loads.get() + 1);
                Ok(())
            },
            &Live(Arc::default()),
            &[OTHER_PAGE.to_string()],
            &mut |kind, url, _| {
                lines.push((kind.to_string(), url.to_string()));
                cancel.store(kind == "stream_failed", Ordering::SeqCst);
            },
        );
        lives.push((loads.get(), frames.load(Ordering::SeqCst) > 0, lines));
    }
    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        std::env::remove_var(API_VARIABLE);
        match original {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    let retry_gap = retry_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        retry_gap >= Duration::from_millis(200),
        "playlist 500 retried after {retry_gap:?}, expected RETRY backoff"
    );
    for (read, expected) in runs {
        assert_eq!(read, expected);
    }
    for live in lives {
        // Anchored, each has one frame more. Without readers every frame asks for them. The stream
        // ended while the match was still live.
        let lines =
            ["stream_connect", "stream_failed"].map(|kind| (kind.into(), OTHER_PAGE.into()));
        assert_eq!(live, (3, true, lines.to_vec()));
    }
}

/// The rows that the readers look at must be, bit for bit, those that ffmpeg 6.1.1 and 7.0.2 made of
/// the same pictures with `scale=1280:720:flags=fast_bilinear,format=rgb24`, which the templates and
/// the digit classifier were tuned on. The 720p clip shows the pictures that `fps=1:start_time=0`
/// picks. The 1080p clip is anchored and shows those at 0 and 1 s. Update the sums only with a
/// comparison of whole broadcasts.
///
/// ffmpeg 6.1.1 drew the clips, the larger one with `s=1920x1080`:
/// `ffmpeg -f lavfi -i smptehdbars=s=1280x720:r=5:d=2.2,rotate=t/9:c=teal -threads 1 -c:v libx264
/// -preset slow -crf 38 -pix_fmt yuv420p -pat_period 20 -sdt_period 20 bars-720.ts`
#[cfg(target_arch = "x86_64")]
#[test]
fn test_rows_are_those_of_the_ffmpeg_program() {
    const ROW: usize = 3 * vbt::tracker::FRAME_WIDTH;
    for (clip, sums) in [
        (
            "tests/bars-720.ts",
            [0x9b22_3539_064a_ff1f, 0x192d_f46e_0243_8fd8],
        ),
        (
            "tests/bars-1080.ts",
            [0xf367_a4f0_f5b5_d36e, 0xafa9_17d0_8657_476f],
        ),
    ] {
        let mut got = Vec::new();
        stream::play(clip, |frame| {
            let sum = stream::ROWS
                .into_iter()
                .flat_map(|rows| &frame.pix[rows.start * ROW..rows.end * ROW])
                .fold(1_u64, |sum, byte| {
                    sum.wrapping_mul(31).wrapping_add(u64::from(*byte))
                });
            got.push(sum);
            got.len() < sums.len()
        })
        .unwrap();
        assert_eq!(got, sums, "{clip}");
    }
}

/// `--verbose` must reach the DEBUG events: the fmt subscriber's own INFO default
/// gated them out before the `Targets` filter was ever consulted.
#[test]
fn test_verbose_logs_debug_lines() {
    let dir = std::env::temp_dir().join(format!("vbt-verbose-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Anything but a `.ts` file is read through ffmpeg.
    program(
        &dir,
        "ffmpeg",
        concat!(
            "exec /bin/cat '",
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bars-720.ts'"
        ),
    );
    let token = dir.join("should-not-exist-token");
    // A replay that decoded no picture ended without an error.
    std::fs::write(dir.join("empty.ts"), "").unwrap();
    assert!(stream::play(&dir.join("empty.ts").display().to_string(), |_| true).is_err());
    let run = |verbose: bool| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_vbt"));
        command
            .arg("--file")
            .arg("clip.mp4")
            .current_dir(&dir)
            .env("PATH", &dir)
            .env("BACKEND_SOCKET", dir.join("unused.sock"))
            .env("VIDEO_TOKEN_FILE", &token)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        if verbose {
            command.arg("--verbose");
        }
        let output = command.output().expect("spawn vbt");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "vbt exited with {}:\n{stderr}",
            output.status
        );
        assert!(!token.exists(), "replay wrote the live video token file");
        stderr
    };

    let verbose = run(true);
    assert!(
        verbose.contains("DEBUG"),
        "--verbose produced no DEBUG lines:\n{verbose}"
    );
    assert!(
        verbose.contains("frame"),
        "--verbose produced no frame line:\n{verbose}"
    );
    let quiet = run(false);
    assert!(
        !quiet.contains("DEBUG"),
        "DEBUG lines without --verbose:\n{quiet}"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // Every 720p reader crop box must lie inside the rows that are made, so nothing reads as black.
    use vbt::tracker::{FRAME_HEIGHT, FRAME_WIDTH};
    use vbt_vision::frame::Frame;
    use vbt_vision::regions;

    let frame = Frame::from_rgb(
        FRAME_WIDTH,
        FRAME_HEIGHT,
        vec![0; FRAME_WIDTH * FRAME_HEIGHT * 3],
    )
    .unwrap();
    let check = |name: &str, rect: vbt_vision::frame::Rect| {
        assert!(
            stream::ROWS
                .iter()
                .any(|rows| rect.top >= rows.start as i64 && rect.bottom <= rows.end as i64),
            "{name} rows {}..{} lie outside {:?}",
            rect.top,
            rect.bottom,
            stream::ROWS
        );
    };
    check("MAP_STRIP", regions::MAP_STRIP);
    for (name, rect) in [
        ("TIMER", regions::TIMER),
        ("SCORE_LEFT", regions::SCORE_LEFT),
        ("SCORE_RIGHT", regions::SCORE_RIGHT),
        ("REPLAY_BANNER", regions::REPLAY_BANNER),
        ("PAUSE_HEADER", regions::PAUSE_HEADER),
        ("PAUSE_CARD", regions::PAUSE_CARD),
        ("TEAM_LEFT", regions::TEAM_LEFT),
        ("TEAM_RIGHT", regions::TEAM_RIGHT),
    ] {
        check(name, frame.scale(rect));
    }
    #[cfg(feature = "scoreboard")]
    {
        use vbt_scoreboard::{geometry, tags};
        check("tags::TAG_LEFT", frame.scale(tags::TAG_LEFT));
        check("tags::TAG_RIGHT", frame.scale(tags::TAG_RIGHT));
        check("geometry::ROUND", frame.scale(geometry::ROUND));
        for right in [false, true] {
            for i in 0..5 {
                check(
                    "geometry::name_box",
                    frame.scale(geometry::name_box(right, i)),
                );
                for j in 0..3 {
                    check(
                        "geometry::cell_box",
                        frame.scale(geometry::cell_box(right, i, j)),
                    );
                }
            }
        }
    }

    let help = std::process::Command::new(env!("CARGO_BIN_EXE_vbt"))
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8(help.stdout).unwrap();
    let scripts = [
        include_str!("../../deploy/launch-primary.sh"),
        include_str!("../../deploy/launch.sh"),
    ];
    for word in scripts.concat().split_whitespace() {
        assert!(
            !word.starts_with("--") || help.split_whitespace().any(|flag| flag == word),
            "deploy/ passes {word}, which vbt does not have"
        );
    }
}

/// The streamlink that resolves a page vbt cannot must still be killed and reaped promptly on
/// cancellation (the SIGTERM handler sets this same flag), though it never writes. Linux only: it
/// checks `/proc` for it.
#[cfg(target_os = "linux")]
#[test]
fn test_cancel_reaps_a_blocked_streamlink() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = std::env::temp_dir().join(format!("vbt-blocked-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pid");
    program(
        &dir,
        "streamlink",
        &format!("echo $$ > {}\nexec /bin/sleep 10", pid_file.display()),
    );
    let original = std::env::var_os("PATH");
    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        std::env::set_var("PATH", &dir);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let worker = std::thread::spawn(move || {
        let mut tracker = Tracker::new(
            Templates::load_embedded().unwrap(),
            None,
            Box::new(vbt::riot::LiveRiot::default()),
            None,
            None,
        );
        stream::live(
            runtime().handle(),
            &flag,
            &mut tracker,
            &|_| Ok(()),
            &Live(Arc::default()),
            &["https://example.invalid/stream".to_string()],
            &mut |_, _, _| {},
        );
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        let pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
        if pid.ends_with('\n') {
            break pid;
        }
        assert!(Instant::now() < deadline, "streamlink was not launched");
        std::thread::sleep(Duration::from_millis(10));
    };
    let start = Instant::now();
    cancel.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "a blocked read delayed cancellation"
    );
    assert!(
        !std::path::Path::new(&format!("/proc/{}", pid.trim())).exists(),
        "streamlink was not reaped"
    );
    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        match original {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The replay map order trims entries and refuses out-of-range numbers.
#[test]
fn test_static_map_order_trims() {
    use vbt::context::StaticMapOrder;
    use vbt::tracker::MapOrder;
    let order = StaticMapOrder::new(vec![" Ascent ".to_string(), "Lotus".to_string()]);
    assert_eq!(order.map_name("", 1), "Ascent");
    assert_eq!(order.map_name("", 2), "Lotus");
    assert_eq!(order.map_name("", 0), "");
    assert_eq!(order.map_name("", 3), "");
}
