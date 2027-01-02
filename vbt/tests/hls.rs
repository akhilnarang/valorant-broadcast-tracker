//! Properties of the HLS reader. A local server answers `feed` as Twitch does, following a
//! generated history of a Twitch channel, and the tests read what the decoder would get.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::{Debug, Write as _};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::{Range, RangeInclusive};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize as _;
use tear_pbt::prelude::*;
use tokio::runtime::Runtime;
use vbt::hls::{API_VARIABLE, Chunk, feed};

/// How long a connection is watched: more than the 20.3 s that it can take to notice a silent
/// playlist, and less than the 30 s without a frame after which a connection counts as stalled.
const LIMIT: Duration = Duration::from_secs(23);
const OK: &str = "200 OK";
const NOT_FOUND: &str = "404 Not Found";

/// How the server answers one request.
#[derive(Clone, Copy, Debug, Default)]
enum Answer {
    #[default]
    Whole,
    /// Without a body.
    Status(&'static str),
    /// Promises the whole body and closes after this many bytes.
    Cut(usize),
    /// Never answers.
    Hang,
}

/// The answers to the requests for one path, in turn. The last one repeats.
type Answers = VecDeque<(Answer, Vec<u8>)>;

/// By path, the answers that are left and how many requests there were.
static PAGES: Mutex<BTreeMap<String, (Answers, usize)>> = Mutex::new(BTreeMap::new());

/// Runs the server and every reader, since the readers share one HTTP client.
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", server.local_addr().unwrap());
    // SAFETY: only Rust code reads the environment here, and std locks its accesses.
    unsafe {
        std::env::set_var(API_VARIABLE, &address);
        // There is no streamlink to fall back to.
        std::env::set_var("PATH", "");
    }
    std::thread::spawn(move || {
        for client in server.incoming() {
            let address = address.clone();
            std::thread::spawn(move || serve(client.unwrap(), &address));
        }
    });
    Runtime::new().unwrap()
});

fn serve(mut client: TcpStream, address: &str) {
    let mut request = BufReader::new(client.try_clone().unwrap());
    let head: Vec<_> = (&mut request)
        .lines()
        .map_while(|line| line.ok().filter(|line| !line.is_empty()))
        .collect();
    let Some(path) = head.first().and_then(|line| line.split(' ').nth(1)) else {
        return;
    };
    let (answer, body) = if path == "/gql" {
        // Closing a connection with unread data resets it.
        serde_json::Value::deserialize(&mut serde_json::Deserializer::from_reader(request))
            .unwrap();
        let grant = r#"{"data":{"streamPlaybackAccessToken":{"value":"t","signature":"s"}}}"#;
        (Answer::Whole, grant.into())
    } else if let Some(channel) = path.strip_prefix("/api/v2/channel/hls/") {
        let channel = channel.split('.').next().unwrap();
        let list =
            format!("#EXT-X-STREAM-INF:STABLE-VARIANT-ID=\"720p30\"\n{address}/{channel}/live\n");
        (Answer::Whole, list.into())
    } else {
        let mut pages = PAGES.lock().unwrap();
        let (answers, asked) = pages.get_mut(path).unwrap();
        *asked += 1;
        if answers.len() > 1 {
            answers.pop_front().unwrap()
        } else {
            answers[0].clone()
        }
    };
    let (status, length, sent) = match answer {
        Answer::Whole => (OK, body.len(), body.len()),
        Answer::Status(status) => (status, 0, 0),
        Answer::Cut(sent) => (OK, body.len(), sent.min(body.len())),
        Answer::Hang => {
            let _ = client.read(&mut [0]);
            return;
        }
    };
    // Fails if the reader has given up.
    let _ = write!(
        client,
        "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    );
    let _ = client.write_all(&body[..sent]);
}

/// Checks `rule` on many cases at once, since each of them mostly waits.
fn side_by_side<T: Clone + Debug + Sync + 'static>(
    case: Gen<T>,
    count: RangeInclusive<usize>,
    rule: fn(&T) -> Result<(), String>,
) {
    property(gens::vec(case, count), move |_cx, cases| {
        let wrong: Vec<String> = std::thread::scope(|scope| {
            let runs: Vec<_> = cases
                .iter()
                .map(|case| scope.spawn(move || rule(case)))
                .collect();
            runs.into_iter()
                .filter_map(|run| run.join().unwrap().err())
                .collect()
        });
        prop_assert!(wrong.is_empty(), "{}", wrong[0]);
    })
    .suppress_health_check(HealthCheck::TooSlow)
    .check();
}

/// One segment.
#[derive(Clone, Debug, Default, Arbitrary)]
struct Piece {
    #[arbitrary(with = gens::bool_with_prob(0.3))]
    ad: bool,
    /// The answer while Twitch is still receiving it.
    #[arbitrary(with = gens::frequency([
        (5, gens::constant(Answer::Whole)),
        (1, gens::constant(Answer::Status(OK))),
        (5, failure()),
    ]))]
    prefetch: Answer,
    /// The answers once it is finished, before it comes whole.
    #[arbitrary(with = failures())]
    finished: Vec<Answer>,
}

/// What the playlist answers to one request.
#[derive(Clone, Debug, Arbitrary)]
struct Look {
    /// How many segments are finished since the last one. With more than the window, some go by
    /// unlisted.
    #[arbitrary(with = gens::frequency([
        (3, gens::usize_range(0..=2)),
        (6, gens::constant(1)),
        (1, gens::usize_range(3..=9)),
    ]))]
    more: usize,
    /// How many are listed that Twitch is still receiving.
    #[arbitrary(with = gens::frequency([
        (3, gens::usize_range(0..=2)),
        (6, gens::constant(2)),
    ]))]
    prefetch: usize,
    /// It is the playlist from before the last one, as from another server.
    #[arbitrary(with = gens::bool_with_prob(0.1))]
    stale: bool,
    /// The request after it fails.
    #[arbitrary(with = gens::bool_with_prob(0.05))]
    error: bool,
}

/// A channel from the start of a connection to the end of the stream.
#[derive(Clone, Debug, Arbitrary)]
struct History {
    /// The number of the first segment.
    #[arbitrary(with = gens::constant_from([0, 1, 5_000_000_000]))]
    sequence: u64,
    /// How many finished segments the playlist lists.
    #[arbitrary(with = gens::usize_range(4..=6))]
    window: usize,
    #[arbitrary(with = gens::vec(Piece::arbitrary(), 1..=16))]
    pieces: Vec<Piece>,
    #[arbitrary(with = gens::vec(Look::arbitrary(), 1..=8))]
    looks: Vec<Look>,
}

fn failure() -> Gen<Answer> {
    gens::one_of([
        gens::constant(Answer::Status(NOT_FOUND)),
        gens::usize_range(1..=9).map(Answer::Cut),
    ])
}

fn failures() -> Gen<Vec<Answer>> {
    gens::frequency([
        (6, gens::constant(Vec::new())),
        (1, gens::vec(failure(), 1..=2)),
    ])
}

/// The finished and the prefetch segments that a playlist lists.
type List = (Range<usize>, Range<usize>);

fn body(at: usize) -> String {
    format!("<{at}:abcdef>")
}

impl History {
    /// The playlists in turn. The first one lists a finished segment. After the looks, the
    /// segments that are left finish one by one.
    fn lists(&self) -> Vec<List> {
        let all = self.pieces.len();
        let list = |end: usize, prefetch: usize| {
            let end = end.min(all);
            (
                end.saturating_sub(self.window)..end,
                end..all.min(end + prefetch),
            )
        };
        let mut lists: Vec<List> = Vec::new();
        let mut end = 1;
        for look in &self.looks {
            if look.stale && lists.len() > 1 {
                lists.push(lists[lists.len() - 2].clone());
            } else {
                end += look.more;
                lists.push(list(end, look.prefetch));
            }
        }
        lists.extend((end.min(all)..=all).map(|end| list(end, 0)));
        lists
    }

    fn playlist(&self, (finished, prefetch): &List, ended: bool) -> Vec<u8> {
        let first = self.sequence + finished.start as u64;
        let mut text = format!("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
        let mut ad = self.pieces[finished.start].ad;
        for at in finished.start..prefetch.end {
            let date = format!("2026-12-23T20:00:00.{:03}Z", at * 40);
            if self.pieces[at].ad != ad {
                ad = !ad;
                text.push_str("#EXT-X-DISCONTINUITY\n");
            }
            if ad {
                let _ = writeln!(
                    text,
                    "#EXT-X-DATERANGE:ID=\"stitched-ad-{at}\",START-DATE=\"{date}\",DURATION=0.040"
                );
            }
            let _ = if prefetch.contains(&at) {
                writeln!(text, "#EXT-X-TWITCH-PREFETCH:prefetch/{at}")
            } else {
                writeln!(
                    text,
                    "#EXT-X-PROGRAM-DATE-TIME:{date}\n#EXTINF:0.040,live\nfinished/{at}"
                )
            };
        }
        text.push_str(if ended { "#EXT-X-ENDLIST\n" } else { "" });
        text.into()
    }

    /// Reads the channel through these answers for its playlist. Returns how that ended, or
    /// `None` if it went on for [`LIMIT`], what the decoder got and how often the playlist was
    /// asked for.
    fn read(&self, playlists: Answers) -> (Option<Result<(), String>>, String, usize) {
        static CHANNELS: AtomicUsize = AtomicUsize::new(0);
        let channel = format!("channel{}", CHANNELS.fetch_add(1, Ordering::SeqCst));
        let live = format!("/{channel}/live");
        let answers = |failures: &[Answer], body: &str| -> Answers {
            let answers = failures.iter().chain([&Answer::Whole]);
            answers.map(|answer| (*answer, body.into())).collect()
        };
        let mut pages = PAGES.lock().unwrap();
        pages.insert(live.clone(), (playlists, 0));
        for (at, piece) in self.pieces.iter().enumerate() {
            let body = body(at);
            let finished = answers(&piece.finished, &body);
            pages.insert(format!("/{channel}/finished/{at}"), (finished, 0));
            let prefetch = [(piece.prefetch, body.into())].into();
            pages.insert(format!("/{channel}/prefetch/{at}"), (prefetch, 0));
        }
        drop(pages);
        let (output, mut chunks) = tokio::sync::mpsc::channel::<Chunk>(64);
        let source = format!("https://www.twitch.tv/{channel}");
        let (fed, got) = RUNTIME.block_on(async {
            let got = async {
                let mut got = Vec::new();
                while let Some(chunk) = chunks.recv().await {
                    got.extend(chunk.bytes);
                }
                got
            };
            tokio::join!(tokio::time::timeout(LIMIT, feed(&source, output)), got)
        });
        let got = String::from_utf8(got).unwrap();
        let fed = fed.ok().map(|fed| fed.map_err(|error| error.to_string()));
        (fed, got, PAGES.lock().unwrap()[&live].1)
    }

    /// What the decoder must get: the broadcast segments from three behind live on.
    fn wanted(&self) -> String {
        let start = self.lists()[0].0.end.saturating_sub(3);
        (start..self.pieces.len())
            .filter(|&at| !self.pieces[at].ad)
            .map(body)
            .collect()
    }

    fn arrives_once(&self) -> Result<(), String> {
        let lists = self.lists();
        let mut playlists = Answers::new();
        for (at, list) in lists.iter().enumerate() {
            playlists.push_back((Answer::Whole, self.playlist(list, at + 1 == lists.len())));
            if self.looks.get(at).is_some_and(|look| look.error) {
                playlists.push_back((Answer::Status("500 Internal Server Error"), Vec::new()));
            }
        }
        let (fed, got, _) = self.read(playlists);
        let wanted = self.wanted();
        if fed == Some(Ok(())) && got == wanted {
            Ok(())
        } else {
            Err(format!("{fed:?}\n got {got}\nwant {wanted}\n{self:?}"))
        }
    }
}

fn history() -> Gen<History> {
    History::arbitrary().map(|mut history| {
        let lists = history.lists();
        for (at, piece) in history.pieces.iter_mut().enumerate() {
            // Nothing is promised of a segment that was never listed as finished.
            piece.ad |= !lists.iter().any(|(finished, _)| finished.contains(&at));
        }
        history
    })
}

/// Of the segments that are listed as finished, the decoder must get every broadcast one whole, once
/// and in order, and no ad, through stale and failed playlists, requests that fail twice, prefetch
/// segments that are missing, empty or cut short, and segments that go by unlisted. Twitch lists
/// two prefetch segments at a time. When the first was missing or cut short and the second was
/// whole, vbt passed on the second and never asked for the finished first one, so up to 2 s of
/// video were missing. When both were cut short, the decoder got the first one again after a part of
/// the second.
#[tear_pbt::test(runs = 12, max_shrink_trials = 100)]
fn test_every_broadcast_segment_arrives_once() {
    side_by_side(history(), 1..=32, History::arrives_once);
}

/// A segment request that is never answered must be given up after 10 s and made again, before
/// the stream counts as stalled. No segment may be lost to it.
#[tear_pbt::test(runs = 1, max_shrink_trials = 2)]
fn test_a_request_that_hangs_is_made_again() {
    let hanging = gens::tuple((history(), gens::usize_range(0..=15), gens::bool())).map(
        |(mut history, at, finished)| {
            // After a hang the reader waits for seconds if a look finds no new segment.
            history.looks.truncate(3);
            let at = at % history.pieces.len();
            let piece = &mut history.pieces[at];
            if finished {
                piece.prefetch = Answer::Status(NOT_FOUND);
                piece.finished = vec![Answer::Hang];
            } else {
                piece.prefetch = Answer::Hang;
            }
            history
        },
    );
    side_by_side(hanging, 32..=32, History::arrives_once);
}

/// What the server answers for the playlist after the first time.
#[derive(Clone, Debug)]
enum Later {
    /// The same segments, numbered from here.
    List(u64),
    Other(Answer, &'static [u8]),
}

/// A playlist that lists no new segment for 18 s has ended, also when its numbers start again
/// from lower, or it is empty, not text or refused. Without an answer the network is down, and
/// the stream may go on after it. No old video may come again, and the reader may not ask in a
/// tight loop.
#[tear_pbt::test(runs = 1, max_shrink_trials = 2)]
fn test_a_silent_playlist_ends_the_connection() {
    let later = gens::constant_from([
        Later::List(100),
        Later::List(0),
        Later::List(97),
        Later::Other(Answer::Whole, b"#EXTM3U\n"),
        Later::Other(Answer::Whole, b"\xff"),
        Later::Other(Answer::Status(NOT_FOUND), b""),
        Later::Other(Answer::Status("403 Forbidden"), b""),
        Later::Other(Answer::Cut(0), b"#EXTM3U\n"),
        Later::Other(Answer::Hang, b""),
    ]);
    let case = gens::tuple((gens::usize_range(1..=6), gens::usize_range(0..=2), later));
    side_by_side(case, 32..=32, |(finished, prefetch, later)| {
        let mut history = History {
            sequence: 100,
            window: 6,
            pieces: vec![Piece::default(); finished + prefetch],
            looks: Vec::new(),
        };
        let list = (0..*finished, *finished..finished + prefetch);
        let first = history.playlist(&list, false);
        let (answer, text) = match *later {
            Later::List(sequence) => {
                history.sequence = sequence;
                (Answer::Whole, history.playlist(&list, false))
            }
            Later::Other(answer, text) => (answer, text.to_vec()),
        };
        let begun = Instant::now();
        let (fed, got, asked) = history.read([(Answer::Whole, first), (answer, text)].into());
        let quiet = begun.elapsed();
        let ends = !matches!(answer, Answer::Cut(_) | Answer::Hang);
        let read: String = (finished.saturating_sub(3)..list.1.end).map(body).collect();
        if fed == ends.then(|| Err("the playlist stopped advancing".to_string()))
            && quiet >= Duration::from_secs(18)
            && got == read
            && asked <= 90
        {
            Ok(())
        } else {
            Err(format!(
                "{later:?}: {fed:?} after {quiet:?} and {asked} requests, got {got}"
            ))
        }
    });
}
