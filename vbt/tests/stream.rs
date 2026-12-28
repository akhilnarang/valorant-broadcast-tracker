//! Stream loop tests.

use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize as _;
use vbt::context::teams_match;
use vbt::hls::API_VARIABLE;
use vbt::ledger::Ledger;
use vbt::stream::{self, SOURCE_BENCH, SourcePool};
use vbt::tracker::{Riot, ScoreMap, Sides, Team, Tracker};
use vbt_vision::templates::Templates;

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A parameter set that declares 9 pictures a second: 18 fields.
const SET: [u8; 20] = [
    0, 0, 1, 0x67, 66, 0, 30, 0xda, 0x72, 0x10, 0, 0, 3, 0, 0x10, 0, 0, 3, 1, 0x28,
];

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

/// A Riot boundary that cancels the run on its second liveness check.
struct CancellingLive {
    checks: Arc<AtomicUsize>,
    cancel: vbt::cancel::CancellationFlag,
}

impl Riot for CancellingLive {
    fn live_now(&self) -> bool {
        let checks = self.checks.fetch_add(1, Ordering::SeqCst) + 1;
        if checks > 1 {
            self.cancel.store(true, Ordering::SeqCst);
        }
        true
    }

    fn has_event(&self) -> bool {
        false
    }

    fn match_id(&self) -> String {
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

// A connection attempt that fails to open must still leave a lifecycle line, so
// every source the runner tried is visible in a later debugging pass.
#[test]
fn test_failed_stream_open_records_stream_failed() {
    let _guard = ENV_LOCK.lock().unwrap();
    // An empty PATH makes ffmpeg unlaunchable, so opening the stream fails without
    // touching the network.
    let original = std::env::var_os("PATH");
    let empty = std::env::temp_dir().join(format!("vbt-empty-path-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        std::env::set_var("PATH", &empty);
    }

    let cancel: vbt::cancel::CancellationFlag = Arc::new(AtomicBool::new(false));
    let live = CancellingLive {
        checks: Arc::new(AtomicUsize::new(0)),
        cancel: cancel.clone(),
    };
    let mut tracker = Tracker::new(
        Templates::load_embedded().expect("templates"),
        None,
        Box::new(CancellingLive {
            checks: Arc::new(AtomicUsize::new(0)),
            cancel: cancel.clone(),
        }),
        None,
        None,
    );
    let ledger_path = std::env::temp_dir().join(format!(
        "vbt-stream-failed-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut ledger = Ledger::open(ledger_path.to_str().unwrap()).expect("open ledger");
    const SOURCE: &str = "https://example.invalid/stream";
    {
        let mut lifecycle =
            |kind: &str, url: &str, second: i64| ledger.lifecycle(kind, url, second);
        stream::live(
            runtime().handle(),
            &cancel,
            &mut tracker,
            &|_| Ok(()),
            &live,
            &[SOURCE.to_string()],
            &mut lifecycle,
        );
    }
    drop(ledger);

    let data = std::fs::read_to_string(&ledger_path).expect("read ledger");
    let _ = std::fs::remove_file(&ledger_path);
    let mut kinds = Vec::new();
    for raw in data.lines() {
        let line: serde_json::Value = serde_json::from_str(raw).expect("decode line");
        kinds.push(line["kind"].as_str().unwrap_or_default().to_string());
        if line["kind"] == "stream_failed" {
            assert_eq!(
                line["stream"], SOURCE,
                "stream_failed wants the attempted source"
            );
        }
    }
    assert!(
        kinds.len() >= 2 && kinds[0] == "stream_connect" && kinds[1] == "stream_failed",
        "ledger kinds = {kinds:?}, want a connect attempt followed by its failure"
    );

    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        match original {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }
    let _ = std::fs::remove_dir_all(&empty);
}

/// ffmpeg must get every broadcast segment once, from three behind live up to the one Twitch
/// is still receiving, and no stitched ad: its frames would be read as broadcast. An ad ends
/// at its `END-DATE`, or the video after it is lost. So is every segment of a channel whose
/// prefetch segments are missing, unless they are read once finished. A truncated prefetch
/// segment must resume from the finished one without duplicating or dropping bytes. A failed
/// playlist request must back off for `RETRY`. Segments of fragmented MP4 are lost without its
/// header, which must come once and first, and a header change mid-stream must reconnect. A
/// sequence at `u64::MAX` must be delivered once without wrapping. vbt must find the 720p
/// playlist without streamlink (including from `#EXT-X-MEDIA` names, spaced attributes, and
/// skipping portrait variants), prefer `live` over smaller transcodes, report a 404 channel
/// as offline without calling streamlink, and still get there through streamlink when Twitch
/// refuses the token or the page is not Twitch's. Of a low-latency stream ffmpeg must get no
/// picture that a frame at each keyframe and one a second later do not need, also after many
/// groups of 2.002 s. A keyframe of over 64 KB must get one more still there, without which
/// ffmpeg held it back for 0.14 to 0.6 s. An ordinary stream above 720p must get the same
/// frames: with its own, vbt and ffmpeg took 56.8 % of the CPU time at 1080p60 that they took
/// before streams were thinned, and 44.1 % with low latency. One with stills must keep its
/// frames: with the others, its scores would come 0.5 s later.
#[test]
fn test_live_feeds_broadcast_segments_without_ads() {
    const LIVE: &str = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXT-X-DATERANGE:ID=\"a\",CLASS=\"twitch-stitched-ad\",DURATION=9.0,\
        START-DATE=\"2026-12-23T20:00:00.500Z\",END-DATE=\"2026-12-23T20:00:00.750Z\"\n\
        #EXT-X-MAP:URI=\"header\"\n\
        #EXT-X-PROGRAM-DATE-TIME:2026-12-23T20:00:00Z\n\
        #EXTINF:0.250,live\n1\n#EXTINF:0.250,live\n2\n#EXTINF:0.250,\n3\n#EXTINF:0.250,live\n4\n";
    const LARGE: &str = "#EXTM3U\n#EXTINF:6.006,live\nlarge\n";
    const SMALL: &str = "#EXTINF:8.008,live\nsmall\n#EXT-X-ENDLIST\n";
    // In groups of 2.002 s, every picture a reference.
    const GROUP: u8 = 18;
    const PICTURES: u8 = 7 * GROUP;
    // From here on, in the segment of small pictures, the parameter set lets stills be made, and
    // the keyframes are over 64 KB.
    const STILLS: u8 = 3 * GROUP;
    let [mut large, mut small] = [Vec::new(), Vec::new()];
    for at in 0..PICTURES {
        let clip = if at < STILLS { &mut large } else { &mut small };
        let unit = if at % GROUP == 0 { 0x65 } else { 0x41 };
        let long = unit == 0x65 && at >= STILLS;
        let time = 900_000 + 10_010 * u32::from(at);
        let mut data = vec![0, 0, 0, 1, 9, 0xf0];
        if unit == 0x65 {
            if at < STILLS {
                data.extend([&SET[..8], &self::LARGE, &SET[9..]].concat());
            } else {
                data.extend(SET);
            }
        }
        data.extend([0, 0, 1, unit, at, at]);
        clip.extend(transport_packet(time, time, &data));
        if long {
            let mut rest = [0xff; 188];
            rest[..4].copy_from_slice(&[0x47, 0x01, 0x01, 0x10]);
            clip.extend(rest.repeat(360));
        }
    }
    let _guard = ENV_LOCK.lock().unwrap();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    let (retry_tx, retry_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let live = format!("{LIVE}#EXT-X-TWITCH-PREFETCH:5p\n#EXT-X-TWITCH-PREFETCH:missing\n");
        let ended = format!("{LIVE}#EXTINF:0.250,live\n5\n#EXTINF:0.250,live\n6\n#EXT-X-ENDLIST\n");
        let mut playlists = [Some(live.clone()), None, Some(ended.clone())]
            .into_iter()
            .chain(
                [Some(live.clone()), Some(live), Some(ended)]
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
            http://{address}/map-change.m3u8\n"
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
                "/map-change.m3u8" => (
                    "200 OK",
                    "#EXTM3U\n#EXT-X-MAP:URI=\"header\"\n#EXTINF:0.250,live\n1\n\
                    #EXT-X-MAP:URI=\"header2\"\n#EXTINF:0.250,live\n2\n#EXT-X-ENDLIST\n"
                        .into(),
                ),
                "/large.m3u8" => ("200 OK", format!("{LARGE}#EXT-X-ENDLIST\n").into()),
                "/small.m3u8" => ("200 OK", SMALL.into()),
                "/low-latency.m3u8" => (
                    "200 OK",
                    format!("{LARGE}{SMALL}#EXT-X-TWITCH-PREFETCH:missing\n").into(),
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
                "/large" => ("200 OK", large.clone()),
                "/small" => ("200 OK", small.clone()),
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
    let fed = dir.join("fed");
    // The rows that vbt reads of one black frame, then the input. Without `exec` the shell
    // holds the frame pipe open until the input ends.
    program(
        &dir,
        "ffmpeg",
        &format!(
            "/usr/bin/head -c 1198080 /dev/zero\n/bin/cat > {}",
            fed.display()
        ),
    );
    let original = std::env::var_os("PATH");
    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        std::env::set_var("PATH", &dir);
        std::env::set_var(API_VARIABLE, format!("http://{address}"));
    }
    let mut tracker = Tracker::new(
        Templates::load_embedded().unwrap(),
        None,
        Box::new(vbt::riot::LiveRiot::default()),
        None,
        None,
    );
    let loads = Cell::new(0);
    let mut runs = Vec::new();
    const PAGE: &str = "https://www.twitch.tv/channel";
    const SOURCE_PAGE: &str = "https://www.twitch.tv/source";
    const MEDIA_PAGE: &str = "https://www.twitch.tv/media";
    const OFFLINE_PAGE: &str = "https://www.twitch.tv/offline";
    const OTHER_PAGE: &str = "https://example.invalid/live";
    // The frames show the pictures 4 and 13 of a group, or 0 and 9. Two more push out each, or
    // two stills, and three stills a keyframe of over 64 KB.
    for (page, resolved, expected, passed) in [
        (PAGE, None, b"/header/2/4/5p/6".as_slice(), None),
        (PAGE, Some("live"), b"/header/2/4/5p/6".as_slice(), None),
        (SOURCE_PAGE, None, b"/last".as_slice(), None),
        (MEDIA_PAGE, None, b"/header/1".as_slice(), None),
        (
            OTHER_PAGE,
            Some("live"),
            b"/header/2/4/5p/6".as_slice(),
            None,
        ),
        (OFFLINE_PAGE, None, b"".as_slice(), None),
        (
            OTHER_PAGE,
            Some("small"),
            b"".as_slice(),
            Some((STILLS..PICTURES, 16, 16)),
        ),
        (
            OTHER_PAGE,
            Some("large"),
            b"".as_slice(),
            Some((0..STILLS, 12, 0)),
        ),
        (
            OTHER_PAGE,
            Some("low-latency"),
            b"".as_slice(),
            Some((0..PICTURES, 12, 20)),
        ),
    ] {
        std::fs::write(&fed, b"").unwrap();
        if let Some(name) = resolved {
            let answer = format!(r#"{{"type":"hls","url":"http://{address}/{name}.m3u8"}}"#);
            program(&dir, "streamlink", &format!("echo '{answer}'"));
        } else {
            let _ = std::fs::remove_file(dir.join("streamlink"));
        }
        let riot = CancellingLive {
            checks: Arc::new(AtomicUsize::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut kinds = Vec::new();
        stream::live(
            runtime().handle(),
            &cancel,
            &mut tracker,
            &|_| {
                loads.set(loads.get() + 1);
                Ok(())
            },
            &riot,
            &[page.to_string()],
            &mut |kind, _, _| {
                kinds.push(kind.to_string());
                cancel.store(kind == "stream_failed", Ordering::SeqCst);
            },
        );
        runs.push((std::fs::read(&fed).unwrap(), kinds, expected, passed));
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
    assert_eq!(loads.get(), 9, "a stream was read without the readers");
    for (read, kinds, expected, passed) in runs {
        if let Some((sent, passed, stills)) = passed {
            let pictures: Vec<u8> = read
                .windows(6)
                .filter(|w| w[..3] == [0, 0, 1] && [0x65, 0x41].contains(&w[3]) && w[4] == w[5])
                .map(|w| w[4])
                .collect();
            // The end of the stream passes on the rest.
            let needed = |at: &u8| {
                let passed = if *at < STILLS { passed } else { passed - 2 };
                at % GROUP < passed || *at >= sent.end - GROUP
            };
            let wanted: Vec<u8> = sent.clone().filter(needed).collect();
            assert_eq!(pictures, wanted);
            assert_eq!(
                read.windows(4).filter(|w| *w == [0, 0, 1, 9]).count() - pictures.len(),
                stills
            );
        } else {
            assert_eq!(read, expected);
        }
        // The stream ended while the match was still live.
        assert_eq!(kinds, ["stream_connect", "stream_failed"]);
    }
}

/// `--verbose` must reach the DEBUG events: the fmt subscriber's own INFO default
/// gated them out before the `Targets` filter was ever consulted.
#[test]
fn test_verbose_logs_debug_lines() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("vbt-verbose-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // The 312 rows that vbt reads of each of six black RGB24 frames; the scheduled
    // observation logs `frame` at DEBUG on every fifth second.
    let ffmpeg = dir.join("ffmpeg");
    std::fs::write(
        &ffmpeg,
        "#!/bin/sh\nexec /usr/bin/head -c 7188480 /dev/zero\n",
    )
    .unwrap();
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700)).unwrap();

    let token = dir.join("should-not-exist-token");
    let run = |verbose: bool| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_vbt"));
        command
            .arg("--file")
            .arg("unused")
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

    // The decode's `select` filter must pass on the exact strips in `stream::ROWS`, and every
    // 720p reader crop box must lie inside those strips so nothing reads as black.
    use vbt::tracker::{FRAME_HEIGHT, FRAME_WIDTH};
    use vbt_vision::frame::Frame;
    use vbt_vision::regions;

    let mut selected = Vec::new();
    for term in stream::DECODE_VF
        .split("select='")
        .nth(1)
        .unwrap()
        .split('\'')
        .next()
        .unwrap()
        .replace("STRIPS", &stream::STRIPS.to_string())
        .split('+')
    {
        let nums: Vec<usize> = term
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().unwrap())
            .collect();
        let (start, end) = if term.starts_with("lt(") {
            (0, nums[1])
        } else if term.starts_with("between(") {
            (nums[1], nums[2] + 1)
        } else if term.starts_with("gte(") {
            (nums[1], stream::STRIPS)
        } else {
            panic!("unexpected select term: {term}");
        };
        selected.push(start * stream::STRIP..end * stream::STRIP);
    }
    assert_eq!(selected.as_slice(), &stream::ROWS);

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

/// One picture's PES packet in one transport packet.
fn transport_packet(pts: u32, dts: u32, data: &[u8]) -> Vec<u8> {
    let ticks = |kind: u8, ticks: u32| {
        [
            kind << 4 | (ticks >> 29) as u8 & 0x0e | 1,
            (ticks >> 22) as u8,
            (ticks >> 14) as u8 | 1,
            (ticks >> 7) as u8,
            (ticks << 1) as u8 | 1,
        ]
    };
    let mut pes = vec![0, 0, 1, 0xe0, 0, 0, 0x80, 0xc0, 10];
    pes.extend(ticks(3, pts));
    pes.extend(ticks(1, dts));
    pes.extend_from_slice(data);
    let mut packet = vec![0x47, 0x41, 0x01, 0x30, 183 - pes.len() as u8, 0];
    packet.resize(188 - pes.len(), 0xff);
    packet.extend(pes);
    packet
}

/// The part of `SET` that says how large the pictures are, for 1080p.
const LARGE: [u8; 4] = [0x01, 0xe0, 0x08, 0x92];
/// High-profile 720p parameter set with a scaling matrix, 9 pictures a second.
const HIGH_SCALING: [u8; 25] = [
    0, 0, 1, 0x67, 100, 0, 31, 0xad, 0x84, 0x40, 0x74, 0x02, 0x80, 0x2d, 0xd0, 0x80, 0, 0, 3, 0,
    0x80, 0, 0, 9, 0x40,
];
/// High-profile 720p interlaced parameter set (`frame_mbs_only_flag = 0`), 9 pictures a second.
const INTERLACED: [u8; 23] = [
    0, 0, 1, 0x67, 100, 0, 31, 0xac, 0xe8, 0x05, 0x00, 0x5a, 0x50, 0x80, 0, 0, 3, 0, 0x80, 0, 0, 9,
    0x40,
];

/// Runs `vbt --file` against a mock ffmpeg that captures the thinned bytes, returning the
/// captured bytes and whether the replay waited at least a second.
fn run_thin_replay(clip: &[u8]) -> (Vec<u8>, bool) {
    let dir = std::env::temp_dir().join(format!(
        "vbt-thin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("clip.ts"), clip).unwrap();
    program(&dir, "ffmpeg", ": > begun\nexec /bin/cat > fed");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_vbt"))
        .args(["--file", "clip.ts"])
        .current_dir(&dir)
        .env("PATH", &dir)
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    let fed = std::fs::read(dir.join("fed")).unwrap();
    let [begun, ended] =
        ["begun", "fed"].map(|name| dir.join(name).metadata().unwrap().modified().unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(status.success());
    (
        fed,
        ended.duration_since(begun).unwrap() >= Duration::from_secs(1),
    )
}

/// Reads the 33-bit PES timestamps (PTS, DTS) from every video PES header in `ts`.
fn pes_timestamps(ts: &[u8]) -> Vec<(u64, u64)> {
    let ticks = |b: &[u8]| {
        (u64::from(b[0] >> 1 & 7) << 30)
            | (u64::from(b[1]) << 22)
            | (u64::from(b[2] >> 1) << 15)
            | (u64::from(b[3]) << 7)
            | u64::from(b[4] >> 1)
    };
    let mut out = Vec::new();
    for pkt in ts.as_chunks::<188>().0 {
        if pkt[0] != 0x47 || pkt[1] & 0x40 == 0 || pkt[3] & 0x10 == 0 {
            continue;
        }
        let adapt = if pkt[3] & 0x20 != 0 {
            1 + usize::from(pkt[4])
        } else {
            0
        };
        let Some(pl) = pkt.get(4 + adapt..) else {
            continue;
        };
        if pl.len() >= 19 && pl[..3] == [0, 0, 1] && (0xe0..=0xef).contains(&pl[3]) {
            out.push((ticks(&pl[9..14]), ticks(&pl[14..19])));
        }
    }
    out
}

/// Replays a clip of two groups and a keyframe of 1080p, and returns the number of stills that
/// ffmpeg gets, the pictures by their order of showing, and whether it had to wait a second for
/// some. It gives no frames. `sps` is the parameter set of the first two groups.
fn replay_thinned(sps: &[u8]) -> (usize, Vec<u8>, bool) {
    const GROUP: u8 = 20;
    // 9 pictures per second.
    const STEP: u32 = 10_000;
    const HOLE: u8 = 19;
    // The timestamps jump every eighth picture.
    const JUMP: u32 = 20 * 90_000;
    let mut clip = Vec::new();
    let mut tail = Vec::new();
    for at in 0..=2 * GROUP {
        // I0 P2 b1 P4 b3 ... P18 b17 P19
        let (shown, unit) = match at % GROUP {
            0 => (at, 0x65),
            19 => (at, 0x41),
            i if i % 2 == 1 => (at + 1, 0x41),
            _ => (at - 1, 0x01),
        };
        let mut data = std::mem::replace(&mut tail, vec![shown; 2]);
        data.extend([0, 0, 0, 1, 9, 0xf0]);
        if at % GROUP == 0 {
            if at < 2 * GROUP {
                data.extend(sps);
            } else {
                data.extend([&SET[..8], &LARGE, &SET[9..]].concat());
            }
        }
        data.extend([0, 0, 1, unit, shown, shown]);
        let start = 900_000 + JUMP * u32::from(at / 8);
        let dts = start + STEP * u32::from(at);
        let pts = if at == GROUP {
            dts - 1
        } else if at == 2 * GROUP {
            dts + 90_000
        } else {
            start + STEP * (u32::from(shown) + 1)
        };
        let packet = transport_packet(pts, dts, &data);
        clip.extend_from_slice(if shown == HOLE {
            &packet[10..]
        } else {
            &packet
        });
        // 8 KB more, so that the clip is not read as a whole.
        for _ in 0..44 {
            clip.extend([0x47, 0x01, 0x01, 0x10]);
            clip.extend([shown; 184]);
        }
    }
    clip.extend(transport_packet(0, 0, &tail));

    let (fed, waited) = run_thin_replay(&clip);
    let pictures: Vec<u8> = fed
        .windows(8)
        .filter(|w| w[..3] == [0, 0, 1] && w[4..] == [w[4]; 4])
        .map(|w| w[4])
        .collect();
    (
        fed.windows(4).filter(|w| *w == [0, 0, 1, 9]).count() - pictures.len(),
        pictures,
        waited,
    )
}

/// ffmpeg must get every picture a frame of the full decode is made from, whole: the picks
/// (here 4, 13, 22 and 31), one of them a non-reference picture (13), and the references
/// before them. Stills must follow each pick, or ffmpeg would hold it back. A PES packet starts
/// with the end of the picture before, and bytes are missing from one, after which the frames
/// must go on. So must they when the timestamps jump, as where ads were skipped, by the picture
/// length that the stream declares, and when a keyframe has a PTS before its DTS. The stills
/// after 39 must be those of its own parameter set, although the keyframe that lets go of it
/// brings one for larger pictures: with the new set, ffmpeg made a grey frame. A stream too
/// large for stills must have the first keyframe picked and the pictures whole seconds after it
/// (0, 9, 18, 27 and 36), and drop an un-delimited keyframe at EOF so a mid-IDR cut does not
/// emit a damaged pick: with the other picks, vbt and ffmpeg took 52.7 % of the CPU time for a
/// 1080p60 recording that they took before streams were thinned. ffmpeg must also not get the
/// pictures of further frames before vbt has a frame: it decoded ahead, so that the replay peaked
/// at 55 to 58 MB, above half of the memory from before. High-profile 720p streams with SPS
/// scaling matrices must still get stills, and interlaced 720p streams must stay unanchored
/// without stills. Negative timestamps must clamp instead of wrapping into 33-bit PES ticks, and
/// streams with >64 KB audio lead, split PES headers or error-flagged TS packets must still thin.
#[test]
fn test_replay_thins_to_the_pictures_the_frames_need() {
    let small_expected = vec![
        0, 2, 4, 6, 8, 10, 12, 14, 13, 20, 22, 24, 26, 28, 30, 32, 31, 34, 36, 38, 39, 40,
    ];
    // Four stills each after 4, 22 and 39, and three after 13 and 31, which follow 14 and 32.
    assert_eq!(replay_thinned(&SET), (18, small_expected.clone(), false));
    assert_eq!(
        replay_thinned(&HIGH_SCALING),
        (18, small_expected, false),
        "High-profile 720p with SPS scaling matrix must still make stills"
    );
    assert_eq!(
        replay_thinned(&INTERLACED),
        (
            0,
            vec![
                0, 2, 4, 6, 8, 10, 12, 14, 13, 16, 18, 20, 22, 24, 26, 28, 30, 32, 31, 34, 36, 38,
                39, 40,
            ],
            false
        ),
        "interlaced 720p must make no stills and stay unanchored without waiting"
    );
    assert_eq!(
        replay_thinned(&[&SET[..8], &LARGE, &SET[9..]].concat()),
        (
            0,
            vec![
                0, 2, 4, 6, 8, 10, 9, 12, 14, 16, 18, 20, 22, 24, 26, 28, 27, 30, 32, 34, 36, 38,
                39,
            ],
            true
        ),
        "1080p must anchor, pace, and drop an un-delimited EOF keyframe"
    );

    // Negative output timestamps (PTS = DTS - 2s and repeated -50ms DTS steps at t = 10h) must
    // clamp to 0 instead of wrapping into 33-bit ticks (~26.5h).
    let mut neg_clip = Vec::new();
    let ten_hours: u32 = 10 * 3600 * 90_000;
    for i in 0u32..42 {
        let dts = ten_hours - i * 4_500;
        let pts = if i == 1 { dts - 2 * 90_000 } else { dts };
        let mut data = vec![0, 0, 0, 1, 9, 0xf0];
        if i == 0 {
            data.extend(SET);
        }
        data.extend([0, 0, 1, if i == 0 { 0x65 } else { 0x41 }, i as u8, i as u8]);
        neg_clip.extend(transport_packet(pts, dts, &data));
    }
    let (fed, _) = run_thin_replay(&neg_clip);
    let stamps = pes_timestamps(&fed);
    assert_ne!(stamps.len(), 0);
    for (pts, dts) in stamps {
        assert!(
            pts < 10 * 90_000 && dts < 10 * 90_000,
            "wrapped timestamp: pts={pts} dts={dts}"
        );
    }

    // >64 KB audio lead + split 12B/7B PES header + TEI/adaptation-only noise must still thin
    // and emit every picture cleanly.
    let mut split_clip = Vec::new();
    // 100 KB of audio packets before the first video PES.
    let mut audio = [0xffu8; 188];
    audio[..4].copy_from_slice(&[0x47, 0x41, 0x02, 0x10]);
    audio[4..13].copy_from_slice(&[0, 0, 1, 0xc0, 0, 0, 0x80, 0x80, 5]);
    for _ in 0..560 {
        split_clip.extend_from_slice(&audio);
    }
    for i in 0u8..4 {
        let time = 900_000 + u32::from(i) * 3_000;
        let ticks = |kind: u8, t: u32| {
            [
                kind << 4 | (t >> 29) as u8 & 0x0e | 1,
                (t >> 22) as u8,
                (t >> 14) as u8 | 1,
                (t >> 7) as u8,
                (t << 1) as u8 | 1,
            ]
        };
        let mut pes = vec![0, 0, 1, 0xe0, 0, 0, 0x80, 0xc0, 10];
        pes.extend(ticks(3, time));
        pes.extend(ticks(1, time));
        // Packet 1 (PUSI=1): first 12 bytes of the 19-byte PES header.
        let mut p1 = vec![0x47, 0x41, 0x01, 0x30, 183 - 12, 0];
        p1.resize(188 - 12, 0xff);
        p1.extend_from_slice(&pes[..12]);
        split_clip.extend(p1);
        // Corrupt (TEI=1) and adaptation-only (0x20) packets on the video PID must be ignored.
        let mut tei = [0u8; 188];
        tei[..4].copy_from_slice(&[0x47, 0xc1, 0x01, 0x10]);
        split_clip.extend(tei);
        let mut adapt_only = [0xffu8; 188];
        adapt_only[..5].copy_from_slice(&[0x47, 0x01, 0x01, 0x20, 183]);
        split_clip.extend(adapt_only);
        // Packet 2 (PUSI=0): remaining 7 bytes of PES header + leading garbage + AUD + slice.
        let mut rest = pes[12..].to_vec();
        rest.extend([0xaa; 8]);
        rest.extend([0, 0, 0, 1, 9, 0xf0]);
        if i == 0 {
            rest.extend(SET);
        }
        rest.extend([0, 0, 1, if i == 0 { 0x65 } else { 0x41 }, i, i]);
        let mut p2 = vec![0x47, 0x01, 0x01, 0x30, 183 - rest.len() as u8, 0];
        p2.resize(188 - rest.len(), 0xff);
        p2.extend(rest);
        split_clip.extend(p2);
    }
    let (fed, _) = run_thin_replay(&split_clip);
    // Audio packets were stripped (thinned to PAT + PMT + PID 0x100) and all 4 pictures decoded.
    assert!(
        fed.len() < 4096,
        "expected thinned output, got {} bytes",
        fed.len()
    );
    let got: Vec<u8> = fed
        .windows(6)
        .filter(|w| w[..3] == [0, 0, 1] && [0x65, 0x41].contains(&w[3]) && w[4] == w[5])
        .map(|w| w[4])
        .collect();
    assert_eq!(got, vec![0, 1, 2, 3]);
}

/// Children that never write must still be killed and reaped promptly on cancellation (the
/// SIGTERM handler sets this same flag): the decoder, and the streamlink that resolves a page
/// vbt cannot. Linux only: it checks `/proc` for them.
#[cfg(target_os = "linux")]
#[test]
fn test_cancel_reaps_blocked_children() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = std::env::temp_dir().join(format!("vbt-blocked-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pids");
    for name in ["ffmpeg", "streamlink"] {
        program(
            &dir,
            name,
            &format!("echo $$ >> {}\nexec /bin/sleep 10", pid_file.display()),
        );
    }
    let original = std::env::var_os("PATH");
    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        std::env::set_var("PATH", &dir);
    }
    for (live, children) in [(false, 1), (true, 2)] {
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
            if live {
                let riot = CancellingLive {
                    checks: Arc::new(AtomicUsize::new(0)),
                    cancel: Arc::new(AtomicBool::new(false)),
                };
                stream::live(
                    runtime().handle(),
                    &flag,
                    &mut tracker,
                    &|_| Ok(()),
                    &riot,
                    &["https://example.invalid/stream".to_string()],
                    &mut |_, _, _| {},
                );
            } else {
                stream::replay(&flag, &mut tracker, "unused").unwrap();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let pids = loop {
            let pids = std::fs::read_to_string(&pid_file).unwrap_or_default();
            if pids.lines().count() == children {
                break pids;
            }
            assert!(Instant::now() < deadline, "launched only {pids:?}");
            std::thread::sleep(Duration::from_millis(10));
        };
        let start = Instant::now();
        cancel.store(true, Ordering::SeqCst);
        worker.join().unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "blocked read delayed cancellation"
        );
        for pid in pids.lines() {
            assert!(
                !std::path::Path::new(&format!("/proc/{pid}")).exists(),
                "child was not reaped"
            );
        }
        std::fs::remove_file(&pid_file).unwrap();
    }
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
