//! The stream pipeline: the HLS reader feeding the decoder for the live stream, the same decode for a
//! replay, the source pool, and the frame consumer.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::mpsc::channel;
use tokio::time::error::Elapsed;
use vbt_decode::{Decoder, Picture};
use vbt_vision::frame::Frame;
use vbt_vision::templates::Templates;

use crate::cancel::{CancellationFlag, cancelled, sleep_cancelled};
use crate::hls;
use crate::thin::{CLOCK, Step, Thinner};
use crate::tracker::Riot as RiotSource;
use crate::tracker::{FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH, Tracker, kind};

/// The rows of a frame that some reader looks at. The others stay black.
pub const ROWS: [Range<usize>; 3] = [0..48, 144..192, 504..FRAME_HEIGHT];
pub(crate) const READ_BYTES: usize = 1 << 16;
/// How long without a frame counts as a stalled stream. No frames arrive during an ad break,
/// so one this long counts as a stall.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Benches a source after this many consecutive failures.
pub const SOURCE_FAILURES: u32 = 3;
/// How long a benched source stays out of rotation.
pub const SOURCE_BENCH: Duration = Duration::from_secs(120);
/// How long to wait before the next connection attempt.
pub const RECONNECT: Duration = Duration::from_secs(10);

/// The sources tried in order; Twitch's global channel first.
pub const DEFAULT_SOURCES: [&str; 3] = [
    "https://www.twitch.tv/valorant",
    "https://www.twitch.tv/valorant_br",
    "https://www.youtube.com/@ValorantEsports/live",
];

/// Why a stream stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ended,
    Failed,
}

/// Makes one frame per second of a transport stream.
pub struct Video {
    pub(crate) thinner: Thinner,
    steps: std::vec::IntoIter<Step>,
    decoder: Decoder,
    /// The last picture of each second that is to come, and when it is shown.
    pictures: BTreeMap<i64, (i64, Picture)>,
    /// The second of the next frame, and the first one that is not over.
    second: i64,
    current: i64,
    /// The last frame, and whether there was one.
    frame: Frame,
    shown: bool,
}

impl Video {
    pub fn new() -> io::Result<Video> {
        Ok(Video {
            thinner: Thinner::default(),
            steps: Vec::new().into_iter(),
            decoder: Decoder::new()?,
            pictures: BTreeMap::new(),
            second: 1,
            current: 1,
            frame: Frame {
                w: FRAME_WIDTH,
                h: FRAME_HEIGHT,
                // Fresh zero pages take no memory until they are written.
                pix: vec![0; FRAME_BYTES],
            },
            shown: false,
        })
    }

    /// Takes the next bytes of the stream, once [`Video::frame`] has no more frames.
    pub fn push(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.steps = self.thinner.push(bytes)?.into_iter();
        Ok(())
    }

    pub fn finish(&mut self) {
        self.steps = std::mem::take(&mut self.thinner).finish().into_iter();
    }

    /// Decodes up to the next frame. `None` means that it needs more bytes.
    pub fn frame(&mut self) -> io::Result<Option<&Frame>> {
        loop {
            // A second without a picture shows the last frame again. The seconds before the first
            // picture show that picture.
            if self.second < self.current && (self.shown || !self.pictures.is_empty()) {
                let later = self.pictures.split_off(&(self.second + 1));
                let over = std::mem::replace(&mut self.pictures, later);
                let first = self.pictures.first_key_value().filter(|_| !self.shown);
                if let Some((_, (_, picture))) = over.last_key_value().or(first) {
                    for rows in ROWS {
                        self.decoder
                            .scale(picture, &mut self.frame.pix, FRAME_WIDTH, rows)?;
                    }
                }
                self.shown = true;
                self.second += 1;
                return Ok(Some(&self.frame));
            }
            match self.steps.next() {
                Some(Step::Frame) => self.current += 1,
                Some(Step::Picture(data, shown)) => {
                    let second = (shown + CLOCK / 2) / CLOCK;
                    // A reference can come after its second is over. A later picture was shown then.
                    if let Some(picture) = self.decoder.decode(&data)
                        && second >= self.second
                        && self
                            .pictures
                            .get(&second)
                            .is_none_or(|last| last.0 <= shown)
                    {
                        self.pictures.insert(second, (shown, picture));
                    }
                }
                None => return Ok(None),
            }
        }
    }
}

/// Decodes a file and hands its frames to `show` until that returns `false`. ffmpeg turns a file
/// whose name does not end in `.ts` into a transport stream.
pub fn play(path: &str, mut show: impl FnMut(&Frame) -> bool) -> io::Result<()> {
    let mut ffmpeg = None;
    let ts = path
        .rsplit_once('.')
        .is_some_and(|(_, extension)| extension == "ts");
    let mut input: Box<dyn Read> = if ts {
        Box::new(File::open(path)?)
    } else {
        let copy = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-i", path])
            .args(["-map", "0:v:0", "-c", "copy", "-f", "mpegts", "pipe:1"])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| {
                io::Error::other(format!("a file not named .ts needs ffmpeg: {error}"))
            })?;
        let Pipeline(copy) = ffmpeg.insert(Pipeline(copy));
        Box::new(
            copy.stdout
                .take()
                .ok_or_else(|| io::Error::other("ffmpeg stdout unavailable"))?,
        )
    };
    let mut video = Video::new()?;
    // Above 720p a `.ts` replay is anchored like the live stream. Other files show the pictures at
    // the half seconds.
    video.thinner.anchor_large = ts;
    let mut buf = vec![0; READ_BYTES];
    loop {
        let read = input.read(&mut buf)?;
        if read == 0 {
            video.finish();
        } else {
            video.push(&buf[..read])?;
        }
        while let Some(frame) = video.frame()? {
            if !show(frame) {
                return Ok(());
            }
        }
        if read == 0 {
            break;
        }
    }
    if let Some(Pipeline(copy)) = &mut ffmpeg {
        let status = copy.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!("ffmpeg exited with {status}")));
        }
    }
    if !video.shown {
        return Err(io::Error::other(
            "no frame: the video cannot be decoded, or it is shorter than half a second",
        ));
    }
    Ok(())
}

/// Owns a subprocess so all returns (including I/O failures) kill and reap it.
pub(crate) struct Pipeline(pub(crate) Child);

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Picks a stream source, benching one that keeps failing.
#[derive(Debug, Clone)]
pub struct SourcePool {
    sources: Vec<String>,
    failures: BTreeMap<String, u32>,
    until: BTreeMap<String, Instant>,
    current: String,
}

impl SourcePool {
    pub fn new(sources: &[String]) -> SourcePool {
        SourcePool {
            sources: sources.to_vec(),
            failures: BTreeMap::new(),
            until: BTreeMap::new(),
            current: String::new(),
        }
    }

    /// Returns the current source, dropping benched ones back in when their bench
    /// expires.
    pub fn choose(&mut self, now: Instant) -> String {
        let mut available: Vec<String> = Vec::with_capacity(self.sources.len());
        for url in &self.sources {
            if let Some(deadline) = self.until.get(url) {
                if *deadline > now {
                    continue;
                }
                self.until.remove(url);
                self.failures.insert(url.clone(), 0);
            }
            available.push(url.clone());
        }
        if available.is_empty() {
            return String::new();
        }
        if available.contains(&self.current) {
            return self.current.clone();
        }
        self.current = available[0].clone();
        self.current.clone()
    }

    /// Records a failure and benches the source once it is exhausted. Returns
    /// whether the source was benched.
    pub fn fail(&mut self, url: &str, now: Instant) -> bool {
        let failures = self.failures.entry(url.to_string()).or_insert(0);
        *failures += 1;
        if *failures < SOURCE_FAILURES {
            return false;
        }
        self.until.insert(url.to_string(), now + SOURCE_BENCH);
        self.current.clear();
        true
    }

    pub fn success(&mut self, url: &str) {
        self.failures.insert(url.to_string(), 0);
    }
}

/// Decodes what it receives and feeds the frames to the tracker until the stream ends or fails. Returns
/// which, and how many frames there were. A stall, or a premature end while a match is still live, is
/// `Failed`, so the caller benches that source instead of retrying it forever. The first frame loads
/// the readers: before it, they would add to the memory peak of a streamlink that resolves the page.
fn consume(
    receive: &mut dyn FnMut() -> Result<Option<hls::Chunk>, Elapsed>,
    cancel: &CancellationFlag,
    tracker: &mut Tracker,
    load: &dyn Fn(&mut Tracker) -> Result<(), String>,
    riot: &dyn RiotSource,
    second: &mut i64,
    started: Instant,
) -> io::Result<(Outcome, u64)> {
    let mut video = Video::new()?;
    let mut counted = 0;
    let mut deadline = Instant::now() + STALL_TIMEOUT;
    loop {
        if cancelled(cancel) || !riot.live_now() {
            return Ok((Outcome::Ended, counted));
        }
        let received = receive();
        let ended = matches!(received, Ok(None));
        match received {
            Ok(Some(chunk)) => {
                video.thinner.anchor = chunk.low_latency;
                video.thinner.anchor_large = chunk.anchor_large;
                video.push(&chunk.bytes)?;
            }
            Ok(None) => video.finish(),
            Err(_) => {}
        }
        while let Some(frame) = video.frame()? {
            counted += 1;
            // After a stall old frames come first; skipping ahead keeps seconds on the wall clock.
            *second = (*second).max(started.elapsed().as_secs() as i64);
            if tracker.recognizer.is_none()
                && let Err(error) = load(tracker)
            {
                tracing::error!(%error, "loading the readers failed");
                return Ok((Outcome::Failed, counted));
            }
            tracker.step(*second, frame);
            *second += 1;
            deadline = Instant::now() + STALL_TIMEOUT;
        }
        if ended || Instant::now() >= deadline {
            let failed = !cancelled(cancel) && riot.live_now();
            return Ok((
                if failed {
                    Outcome::Failed
                } else {
                    Outcome::Ended
                },
                counted,
            ));
        }
    }
}

/// Feeds a local file through the same decode as the live stream.
pub fn replay(cancel: &CancellationFlag, tracker: &mut Tracker, path: &str) -> io::Result<()> {
    tracing::info!(file = path, "replay start");
    let mut second = 0i64;
    // Ctrl-C in a terminal ends ffmpeg too, and its exit code then looks like a failure.
    if let Err(error) = play(path, |frame| {
        tracker.step(second, frame);
        second += 1;
        !cancelled(cancel)
    }) && !cancelled(cancel)
    {
        return Err(error);
    }
    tracing::info!(frames = second, "replay ended");
    Ok(())
}

/// Opens the live stream while Riot lists a live match, rotating sources and
/// reconnecting when the stream ends or stalls. A rerun between matches is therefore never
/// read as live. `load` gives the tracker its readers, which it has only while a stream is
/// open: they are most of the memory it needs without one. `lifecycle` receives the stream
/// lifecycle lines; they go only to the events-file ledger.
pub fn live(
    runtime: &Handle,
    cancel: &CancellationFlag,
    tracker: &mut Tracker,
    load: &dyn Fn(&mut Tracker) -> Result<(), String>,
    riot: &dyn RiotSource,
    sources: &[String],
    lifecycle: &mut dyn FnMut(&str, &str, i64),
) {
    let started = Instant::now();
    let mut second = 0i64;
    let mut pool = SourcePool::new(sources);
    loop {
        if cancelled(cancel) {
            return;
        }
        if tracker.recognizer.take().is_some() {
            tracker.templates = Templates::default();
            tracker.tag_reader = None;
            tracker.scoreboard = None;
        }
        if !riot.live_now() {
            // A poll that lists a live match unparks this thread, and so does a signal.
            std::thread::park();
            continue;
        }
        let url = pool.choose(Instant::now());
        if url.is_empty() {
            // Every source is benched; wait for the shortest bench to expire.
            tracing::warn!("all stream sources benched");
            if sleep_cancelled(cancel, RECONNECT) {
                return;
            }
            continue;
        }
        tracing::info!(stream = %url, second, "connecting");
        lifecycle(kind::STREAM_CONNECT, &url, second);
        let (output, mut chunks) = channel(1);
        let source = url.clone();
        let feeder = runtime.spawn(async move { hls::feed(&source, output).await });
        let consumed = consume(
            &mut || {
                runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(1), chunks.recv()).await
                })
            },
            cancel,
            tracker,
            load,
            riot,
            &mut second,
            started,
        );
        feeder.abort();
        let fed = runtime.block_on(feeder);
        if cancelled(cancel) {
            return;
        }
        if let Ok((Outcome::Ended, _)) = consumed {
            pool.success(&url);
            tracing::warn!(stream = %url, second, "stream ended; reconnecting");
        } else {
            let benched = pool.fail(&url, Instant::now());
            lifecycle(kind::STREAM_FAILED, &url, second);
            tracing::warn!(
                stream = %url,
                second,
                benched,
                frames = consumed.as_ref().map_or(0, |(_, frames)| *frames),
                decode_error = consumed.err().map(tracing::field::display),
                feed_error = fed.ok().and_then(Result::err).map(tracing::field::display),
                "stream failed"
            );
        }
        if sleep_cancelled(cancel, RECONNECT) {
            return;
        }
    }
}
