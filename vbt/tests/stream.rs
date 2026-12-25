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
/// prefetch segments are missing, unless they are read once finished. Segments of fragmented
/// MP4 are lost without its header, which must come once and first. vbt must find the 720p
/// playlist without streamlink, and still get there through it when Twitch refuses the token
/// or the page is not Twitch's. Of a low-latency stream ffmpeg must get no picture that a frame
/// at each keyframe and one a second later do not need, also after many groups of 2.002 s. A
/// keyframe of over 64 KB must get one more still there, without which ffmpeg held it back for
/// 0.14 to 0.6 s. An ordinary stream that no stills are made for must get the same frames: with
/// its own, vbt and ffmpeg took 56.8 % of the CPU time at 1080p60 that they took before streams
/// were thinned, and 44.1 % with low latency. One with stills must keep its frames: with the
/// others, its scores would come 0.5 s later.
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
        if long {
            data.extend(SET);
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
    std::thread::spawn(move || {
        let live = format!("{LIVE}#EXT-X-TWITCH-PREFETCH:5p\n#EXT-X-TWITCH-PREFETCH:missing\n");
        let ended = format!("{LIVE}#EXTINF:0.250,live\n5\n#EXTINF:0.250,live\n6\n#EXT-X-ENDLIST\n");
        let mut playlists = [live.clone(), live, ended].into_iter().cycle();
        let grant = r#"{"data":{"streamPlaybackAccessToken":{"value":"t","signature":"s"}}}"#;
        let mut grants = [("200 OK", grant), ("401 Unauthorized", "{}")].into_iter();
        let renditions: String = ["1080p60", "720p60", "720p", "480p30"]
            .map(|name| {
                format!(
                    "#EXT-X-STREAM-INF:CODECS=\"avc1,mp4a\",STABLE-VARIANT-ID=\"{name}\"\n\
                    http://{address}/{}\n",
                    if name == "720p" { "live.m3u8" } else { name }
                )
            })
            .concat();
        for client in server.incoming() {
            let mut client = client.unwrap();
            let mut request = BufReader::new(&client);
            let head: Vec<_> = (&mut request)
                .lines()
                .map_while(|line| line.ok().filter(|line| !line.is_empty()))
                .collect();
            let path = head[0].split(' ').nth(1).unwrap();
            let (status, body) = match path {
                "/gql" => {
                    let mut request = serde_json::Deserializer::from_reader(request);
                    let query = serde_json::Value::deserialize(&mut request).unwrap();
                    assert_eq!(query["variables"]["login"], "channel");
                    let (status, body) = grants.next().unwrap();
                    (status, body.into())
                }
                path if path.starts_with("/api/v2/channel/hls/channel.m3u8?")
                    && path.contains("&sig=s&token=t&") =>
                {
                    ("200 OK", renditions.clone().into())
                }
                "/live.m3u8" => ("200 OK", playlists.next().unwrap().into()),
                "/large.m3u8" => ("200 OK", format!("{LARGE}#EXT-X-ENDLIST\n").into()),
                "/small.m3u8" => ("200 OK", SMALL.into()),
                "/low-latency.m3u8" => (
                    "200 OK",
                    format!("{LARGE}{SMALL}#EXT-X-TWITCH-PREFETCH:missing\n").into(),
                ),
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
    const OTHER_PAGE: &str = "https://example.invalid/live";
    // The frames show the pictures 4 and 13 of a group, or 0 and 9. Two more push out each, or
    // two stills, and three stills a keyframe of over 64 KB.
    for (page, resolved, passed) in [
        (PAGE, None, None),
        (PAGE, Some("live"), None),
        (OTHER_PAGE, Some("live"), None),
        (OTHER_PAGE, Some("small"), Some((STILLS..PICTURES, 16, 16))),
        (OTHER_PAGE, Some("large"), Some((0..STILLS, 12, 0))),
        (OTHER_PAGE, Some("low-latency"), Some((0..PICTURES, 12, 20))),
    ] {
        if let Some(name) = resolved {
            let answer = format!(r#"{{"type":"hls","url":"http://{address}/{name}.m3u8"}}"#);
            program(&dir, "streamlink", &format!("echo '{answer}'"));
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
        runs.push((std::fs::read(&fed).unwrap(), kinds, passed));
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
    assert_eq!(loads.get(), 6, "a stream was read without the readers");
    for (read, kinds, passed) in runs {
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
            assert_eq!(read, b"/header/2/4/5p/6");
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

    let run = |verbose: bool| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_vbt"));
        command
            .arg("--file")
            .arg("unused")
            .current_dir(&dir)
            .env("PATH", &dir)
            .env_remove("BACKEND_SOCKET")
            .env_remove("VIDEO_TOKEN_FILE")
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

/// Replays a clip of two groups and returns the number of stills that ffmpeg gets, the pictures by
/// their order of showing, and whether it had to wait a second for some. It gives no frames.
/// `size` is the part of the parameter set that says how large the pictures are.
fn replay_thinned(size: &[u8]) -> (usize, Vec<u8>, bool) {
    const GROUP: u8 = 20;
    // 9 pictures per second.
    const STEP: u32 = 10_000;
    const HOLE: u8 = 19;
    // The timestamps jump every eighth picture.
    const JUMP: u32 = 20 * 90_000;
    let mut clip = Vec::new();
    let mut tail = Vec::new();
    for at in 0..2 * GROUP {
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
            data.extend([&SET[..8], size, &SET[9..]].concat());
        }
        data.extend([0, 0, 1, unit, shown, shown]);
        let start = 900_000 + JUMP * u32::from(at / 8);
        let dts = start + STEP * u32::from(at);
        let pts = if at == GROUP {
            dts - 1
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

    let dir = std::env::temp_dir().join(format!("vbt-thin-{}", std::process::id()));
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
    let pictures: Vec<u8> = fed
        .windows(8)
        .filter(|w| w[..3] == [0, 0, 1] && w[4..] == [w[4]; 4])
        .map(|w| w[4])
        .collect();
    (
        fed.windows(4).filter(|w| *w == [0, 0, 1, 9]).count() - pictures.len(),
        pictures,
        ended.duration_since(begun).unwrap() >= Duration::from_secs(1),
    )
}

/// ffmpeg must get every picture a frame of the full decode is made from, whole: the picks
/// (here 4, 13, 22 and 31), one of them a non-reference picture (13), and the references
/// before them. Stills must follow each pick, or ffmpeg would hold it back. A PES packet starts
/// with the end of the picture before, and bytes are missing from one, after which the frames
/// must go on. So must they when the timestamps jump, as where ads were skipped, by the picture
/// length that the stream declares, and when a keyframe has a PTS before its DTS. A stream too
/// large for stills must have the first keyframe picked and the pictures whole seconds after it
/// (0, 9, 18, 27 and 36): with the other picks, vbt and ffmpeg took 52.7 % of the CPU time for a
/// 1080p60 recording that they took before streams were thinned. ffmpeg must also not get the
/// pictures of further frames before vbt has a frame: it decoded ahead, so that the replay peaked
/// at 55 to 58 MB, above half of the memory from before.
#[test]
fn test_replay_thins_to_the_pictures_the_frames_need() {
    // Four stills each after 4 and 22, and three after 13 and 31, which follow 14 and 32.
    assert_eq!(
        replay_thinned(&SET[8..9]),
        (
            14,
            vec![
                0, 2, 4, 6, 8, 10, 12, 14, 13, 20, 22, 24, 26, 28, 30, 32, 31, 34, 36, 38, 39,
            ],
            false
        )
    );
    // The size of 1080p.
    assert_eq!(
        replay_thinned(&[0x01, 0xe0, 0x08, 0x92]),
        (
            0,
            vec![
                0, 2, 4, 6, 8, 10, 9, 12, 14, 16, 18, 20, 22, 24, 26, 28, 27, 30, 32, 34, 36, 38,
                39,
            ],
            true
        )
    );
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
