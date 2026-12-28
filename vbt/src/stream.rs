//! The stream pipeline: the HLS reader feeding ffmpeg for the live stream, the same decode for a
//! replay, the source pool, and the frame consumer.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, channel, sync_channel};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use vbt_vision::frame::Frame;
use vbt_vision::templates::Templates;

use crate::cancel::{CancellationFlag, cancelled, sleep_cancelled};
use crate::hls;
use crate::thin::Thinner;
use crate::tracker::Riot as RiotSource;
use crate::tracker::{FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH, Tracker, kind};

/// The decode's filter, exact but for the frame's size and the number of strips.
///
/// `start_time` repeats the first picture for the seconds before it. By default ffmpeg has
/// frames for those seconds only when there is audio, and they show the first pick. `untile`
/// cuts each frame into strips, `select` passes on [`ROWS`], and `format` converts only those
/// strips to RGB. ffmpeg queues up to eight of its outputs, which are far less than eight
/// frames this way. It also holds on to its last output, and a strip that is not a `copy`
/// keeps its whole frame.
pub const DECODE_VF: &str = "fps=1:start_time=0,scale=WIDTH:HEIGHT:flags=fast_bilinear,\
    untile=1xSTRIPS,select='lt(mod(n,STRIPS),2)+between(mod(n,STRIPS),6,7)+gte(mod(n,STRIPS),21)',\
    format=rgb24,copy";
pub const STRIPS: usize = 30;
/// The rows of a strip.
pub const STRIP: usize = FRAME_HEIGHT / STRIPS;
const _: () = assert!(FRAME_HEIGHT.is_multiple_of(STRIPS));
const _: () = assert!(STRIP == 24, "DECODE_VF and ROWS count strips of 24 rows");
/// The rows of a frame that some reader looks at, in the strips that `select` passes on.
pub const ROWS: [Range<usize>; 3] = [0..2 * STRIP, 6 * STRIP..8 * STRIP, 21 * STRIP..FRAME_HEIGHT];
/// Without it ffmpeg threads by the cores it may use, which costs memory and holds frames
/// back.
const ONE_THREAD: [&str; 2] = ["-threads", "1"];
/// What a pipe holds.
pub(crate) const PIPE_BYTES: usize = 1 << 16;
/// How long a replay waits for a frame before it gives ffmpeg more pictures.
const FRAME_WAIT: Duration = Duration::from_secs(1);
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

/// Reads the `ROWS` of exactly one RGB24 frame into `buf`, which is empty or the last
/// frame's. The other rows are black. A short read means the stream ended.
pub fn read_frame(reader: &mut impl Read, mut buf: Vec<u8>) -> io::Result<Frame> {
    if buf.is_empty() {
        // Fresh zero pages take no memory until they are written.
        buf = vec![0; FRAME_BYTES];
    }
    for rows in ROWS {
        reader.read_exact(&mut buf[rows.start * FRAME_WIDTH * 3..rows.end * FRAME_WIDTH * 3])?;
    }
    Frame::from_rgb(FRAME_WIDTH, FRAME_HEIGHT, buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Starts ffmpeg decoding the input that the options `input` name to raw frames for
/// [`read_frame`], as every mode does.
pub fn spawn_decoder(input: &[&str], stdin: Stdio) -> io::Result<(Child, ChildStdout)> {
    let mut decoder = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(ONE_THREAD)
        // A new picture size would otherwise start `fps` again, from second 0.
        .args(["-reinit_filter", "0"])
        .args(input)
        .args(["-an", "-vf"])
        .arg(
            DECODE_VF
                .replace("WIDTH", &FRAME_WIDTH.to_string())
                .replace("HEIGHT", &FRAME_HEIGHT.to_string())
                .replace("STRIPS", &STRIPS.to_string()),
        )
        .args(ONE_THREAD)
        // By default this queue behind the encoder holds eight strips.
        .args(["-thread_queue_size", "1"])
        // Every strip as it comes: a dropped or repeated one would shift all later frames.
        .args(["-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"])
        // Without a fixed threshold glibc keeps freed frames in its heaps: about 7 MB.
        .env("MALLOC_MMAP_THRESHOLD_", "131072")
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let frames = decoder
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("ffmpeg stdout unavailable"))?;
    Ok((decoder, frames))
}

/// Starts ffmpeg decoding what is written to its input.
fn spawn_piped_decoder() -> io::Result<(Child, ChildStdin, ChildStdout)> {
    // Before its first frame ffmpeg by default looks at 5 s of pictures, which a thinned
    // stream takes longer to fill, and it keeps room for 5 MB of them. The video of a stream
    // that is not thinned has to start within that too, or there are no frames.
    let input = [
        "-analyzeduration",
        "1000000",
        "-probesize",
        "1000000",
        "-i",
        "pipe:0",
    ];
    let (mut decoder, frames) = spawn_decoder(&input, Stdio::piped())?;
    let input = decoder
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("ffmpeg stdin unavailable"))?;
    Ok((decoder, input, frames))
}

/// One connection's ffmpeg, its frames and the task feeding it.
type Connection = (Child, ChildStdout, JoinHandle<io::Result<()>>);

/// Starts ffmpeg and the task that feeds it, so ffmpeg needs no network of its own.
pub fn open_stream(runtime: &Handle, url: &str) -> io::Result<Connection> {
    let (decoder, input, frames) = spawn_piped_decoder()?;
    let source = url.to_string();
    let feeder = runtime.spawn(async move { hls::feed(&source, input).await });
    Ok((decoder, frames, feeder))
}

/// Starts the decode of a file. A transport stream is thinned like the live one.
pub fn open_file(path: &str, received: Receiver<()>) -> io::Result<(Child, ChildStdout)> {
    if path
        .rsplit_once('.')
        .is_none_or(|(_, extension)| extension != "ts")
    {
        return spawn_decoder(&["-i", path], Stdio::null());
    }
    let file = File::open(path)?;
    let (decoder, input, frames) = spawn_piped_decoder()?;
    std::thread::spawn(move || {
        if let Err(error) = feed_file(file, input, &received)
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            tracing::warn!(%error, "reading the file failed");
        }
    });
    Ok((decoder, frames))
}

/// Writes a file through the thinner to ffmpeg. Above 720p it waits after the pictures of each
/// frame until that frame is received: ffmpeg would otherwise decode the next ones while it
/// scales the frame, and it keeps the memory for them.
fn feed_file(mut file: File, mut decoder: ChildStdin, received: &Receiver<()>) -> io::Result<()> {
    let mut thinner = Thinner::default();
    thinner.anchor_large = true;
    let mut buf = vec![0; PIPE_BYTES];
    let mut received_count = 0i64;
    let mut waited = 2i64;
    loop {
        match file.read(&mut buf)? {
            0 => return decoder.write_all(&thinner.finish()),
            read => decoder.write_all(&thinner.push(&buf[..read]))?,
        }
        received_count += received.try_iter().count() as i64;
        // ffmpeg gives the first frame only when it has looked at a second of pictures, so the
        // first wait is for the third one. A timed-out wait raises the floor without counting as
        // received, so a delayed receipt cannot be counted twice.
        while thinner.frames() > waited.max(received_count) {
            match received.recv_timeout(FRAME_WAIT) {
                Ok(()) => received_count += 1,
                Err(RecvTimeoutError::Timeout) => waited = thinner.frames(),
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }
}

/// Kills and reaps a connection attempt's processes.
pub fn stop_pipeline(children: &mut [Child]) {
    for child in children.iter_mut() {
        let _ = child.kill();
    }
    for child in children.iter_mut() {
        let _ = child.wait();
    }
}

/// Owns subprocesses so all returns (including I/O failures) kill and reap them.
pub(crate) struct Pipeline(pub(crate) Vec<Child>);

impl Drop for Pipeline {
    fn drop(&mut self) {
        stop_pipeline(&mut self.0);
    }
}

/// The consumer waits interruptibly; killing the decoder releases a blocked pipe
/// read before its thread is joined. The consumer sends each frame's buffer back for
/// the next read, so one frame is in memory at a time.
fn frame_reader(
    mut frames: Box<dyn Read + Send>,
) -> (
    Receiver<io::Result<Frame>>,
    SyncSender<Vec<u8>>,
    std::thread::JoinHandle<()>,
) {
    let (tx, rx) = sync_channel(0);
    let (spent, buffers) = sync_channel(1);
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        loop {
            let item = read_frame(&mut frames, buf);
            let failed = item.is_err();
            if tx.send(item).is_err() || failed {
                return;
            }
            match buffers.recv() {
                Ok(returned) => buf = returned,
                Err(_) => return,
            }
        }
    });
    (rx, spent, reader)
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

/// The reader thread's handoff and the consumer's outcome.
pub struct Consumption {
    pub outcome: Outcome,
    /// Frames this connection delivered, for the failure log.
    pub frames: u64,
    pub reader: std::thread::JoinHandle<()>,
}

/// Feeds frames to the tracker until the stream ends or fails. A stall, or a
/// premature EOF while a match is still live, is `Failed`, so the caller benches
/// that source instead of retrying it forever. The first frame loads the readers: before it,
/// they would add to the memory peak of a streamlink that resolves the page.
pub fn consume(
    cancel: &CancellationFlag,
    tracker: &mut Tracker,
    load: &dyn Fn(&mut Tracker) -> Result<(), String>,
    riot: &dyn RiotSource,
    frames: Box<dyn Read + Send>,
    second: &mut i64,
    started: Instant,
) -> Consumption {
    let (rx, spent, reader) = frame_reader(frames);

    let mut counted = 0u64;
    let mut deadline = Instant::now() + STALL_TIMEOUT;
    let outcome = loop {
        if cancelled(cancel) {
            break Outcome::Ended;
        }
        if !riot.live_now() {
            break Outcome::Ended;
        }
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Ok(frame)) => {
                counted += 1;
                // After a stall the pipe holds old frames; skipping ahead keeps
                // seconds on the wall clock.
                let elapsed = started.elapsed().as_secs() as i64;
                if elapsed > *second {
                    *second = elapsed;
                }
                if tracker.recognizer.is_none()
                    && let Err(error) = load(tracker)
                {
                    tracing::error!(%error, "loading the readers failed");
                    break Outcome::Failed;
                }
                tracker.step(*second, &frame);
                let _ = spent.send(frame.pix);
                *second += 1;
                deadline = Instant::now() + STALL_TIMEOUT;
            }
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    break Outcome::Failed;
                }
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
                if !cancelled(cancel) && riot.live_now() {
                    break Outcome::Failed;
                }
                break Outcome::Ended;
            }
        }
    };
    drop(rx);
    Consumption {
        outcome,
        frames: counted,
        reader,
    }
}

/// Feeds a local file through the same decode pipeline as the live stream.
pub fn replay(cancel: &CancellationFlag, tracker: &mut Tracker, path: &str) -> io::Result<()> {
    let (receipts, received) = channel();
    let (decoder, frames) = open_file(path, received)?;
    let mut pipeline = Pipeline(vec![decoder]);
    let (rx, spent, reader) = frame_reader(Box::new(frames));
    tracing::info!(file = path, "replay start");
    let mut second = 0i64;
    loop {
        if cancelled(cancel) {
            drop(rx);
            drop(pipeline);
            let _ = reader.join();
            return Ok(());
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Ok(frame)) => {
                let _ = receipts.send(());
                tracker.step(second, &frame);
                let _ = spent.send(frame.pix);
                second += 1;
            }
            Ok(Err(error)) => {
                tracing::info!(frames = second, error = %error, "replay read ended");
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(rx);
    let _ = reader.join();
    let status = loop {
        if cancelled(cancel) {
            return Ok(());
        }
        if let Some(status) = pipeline.0[0].try_wait()? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    if !status.success() {
        return Err(io::Error::other(format!("ffmpeg exited with {status}")));
    }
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
        let (decoder, frames, feeder) = match open_stream(runtime, &url) {
            Ok(opened) => opened,
            Err(error) => {
                tracing::warn!(stream = %url, error = %error, "open stream failed");
                pool.fail(&url, Instant::now());
                // The attempt still has an outcome: without this line the ledger
                // shows connects that never end, including the ones that benched
                // their source.
                lifecycle(kind::STREAM_FAILED, &url, second);
                continue;
            }
        };
        let mut pipeline = Pipeline(vec![decoder]);
        let consumption = consume(
            cancel,
            tracker,
            load,
            riot,
            Box::new(frames),
            &mut second,
            started,
        );
        // `stop_pipeline` kills ffmpeg, and a killed child's status says nothing about why it
        // died, so read its exit first. `None` means it was still running when the failure was
        // noticed.
        let ffmpeg_exit = pipeline.0[0].try_wait().ok().flatten();
        feeder.abort();
        let fed = runtime.block_on(feeder);
        stop_pipeline(&mut pipeline.0);
        let _ = consumption.reader.join();
        if cancelled(cancel) {
            return;
        }
        if consumption.outcome == Outcome::Failed {
            let benched = pool.fail(&url, Instant::now());
            lifecycle(kind::STREAM_FAILED, &url, second);
            tracing::warn!(
                stream = %url,
                second,
                benched,
                frames = consumption.frames,
                feed_error = fed.ok().and_then(Result::err).map(tracing::field::display),
                ?ffmpeg_exit,
                "stream failed"
            );
        } else {
            pool.success(&url);
            tracing::warn!(stream = %url, second, "stream ended; reconnecting");
        }
        if sleep_cancelled(cancel, RECONNECT) {
            return;
        }
    }
}
