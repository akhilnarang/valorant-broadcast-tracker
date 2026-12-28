//! The HLS reader. It resolves a Twitch channel or video to its media playlist with the
//! requests streamlink makes, and has streamlink do it when that fails and for other pages.
//! It then follows the playlist and writes its segments to the decoder, so no Python process
//! stays resident. Stitched ads are skipped by streamlink's rules. Every stream is thinned on
//! its way to the decoder.
//!
//! A score is published 3.0 s after it changes (1.9 s on a low-latency channel), against
//! 6.5 s through streamlink's defaults.

use std::collections::HashMap;
use std::io;
use std::mem;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue, ORIGIN, REFERER, USER_AGENT};
use reqwest::{Client, Response, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::mpsc::{Sender, channel};

use crate::stream::{PIPE_BYTES, Pipeline, STALL_TIMEOUT};
use crate::thin::Thinner;

const STREAMLINK: &str = "streamlink";
/// Only these pages are resolved without streamlink.
const TWITCH: &str = "twitch.tv/";
/// The renditions asked for, best first. 720p reads the same scores as 1080p for under half
/// the decode cost.
const QUALITY: &str = "720p30,720p,720p60,best";
/// streamlink's name for the largest rendition.
const BEST: &str = "best";

/// Grants the token that a list of renditions is asked for with.
const TOKEN_API: &str = "https://gql.twitch.tv";
/// Lists the renditions.
const PLAYLIST_API: &str = "https://usher.ttvnw.net";
/// Test-only: the address of a server to use for both.
pub const API_VARIABLE: &str = "VBT_TWITCH_API";
/// The public client id, stored query and page of Twitch's own player, and the browser's
/// name, all as streamlink sends them. If every connection logs `resolving with streamlink
/// instead`, copy these again from streamlink's Twitch plugin.
const CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const TOKEN_QUERY: &str = "ed230aa1e33e07eebb8928504583da78a5173989fadfb1ac94be06a04f3cdbe9";
const PLAYER: &str = "https://player.twitch.tv";
const BROWSER: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:157.0) Gecko/20100101 Firefox/157.0";
/// The answer for a channel that is not live.
const OFFLINE: &str = "Can not find channel";
const OFFLINE_ERROR: &str = "the channel is offline";
const TRUE: &str = "true";
const SOURCE_VARIANTS: [&str; 3] = ["chunked", "live", "source"];
/// The largest playlist or `streamlink --json` answer read into memory.
const MAX_TEXT: usize = 2 << 20;
/// A connection starts this many finished segments behind live, so that it reads the current
/// score without waiting for new video.
const LIVE_EDGE: usize = 3;
/// How early to look for the next segment, and how soon to look again.
const RELOAD: Duration = Duration::from_millis(50);
/// How soon to ask again for a playlist or segment that could not be read.
const RETRY: Duration = Duration::from_millis(250);
/// A playlist that lists no new segment for this long has ended: three of Twitch's target
/// durations, as streamlink counts it.
const QUIET: Duration = Duration::from_secs(18);
/// Tries per listed segment.
const ATTEMPTS: u32 = 3;
/// The longest wait for a connection or for more of a response, so that a request that
/// hangs is made again before the stream counts as stalled.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The longest try to resolve a page. It leaves streamlink more than [`STREAMLINK_TIMEOUT`].
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long until streamlink gives up on a request that hangs.
const STREAMLINK_TIMEOUT: Duration = Duration::from_secs(20);
// Each of them passes before the stream counts as stalled.
const _: () = assert!(
    TIMEOUT.as_secs() < STALL_TIMEOUT.as_secs()
        && QUIET.as_secs() < STALL_TIMEOUT.as_secs()
        && RESOLVE_TIMEOUT.as_secs() + STREAMLINK_TIMEOUT.as_secs() < STALL_TIMEOUT.as_secs()
);

/// The tag naming a segment Twitch is still receiving.
const PREFETCH: &str = "#EXT-X-TWITCH-PREFETCH";

/// streamlink's `--json` answer for one stream.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Resolved {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    headers: HashMap<String, String>,
    error: String,
}

/// One media segment of a playlist.
struct Segment {
    sequence: u64,
    uri: String,
    /// The header of the fragmented MP4 that the segment continues.
    map: Option<String>,
    duration: Duration,
    ad: bool,
    prefetch: bool,
}

/// The parts of a media playlist the reader follows.
#[derive(Default)]
struct Playlist {
    ended: bool,
    /// Encrypted or byte-range segments, which are left to streamlink.
    unsupported: bool,
    segments: Vec<Segment>,
}

/// A playlist and the address it came from, which its segments' addresses are relative to.
type Fetched = (Url, Playlist);

/// A stream's media playlist: the client to read it with, its address and the first read, if
/// there was one.
type Found = (Client, Url, Option<Fetched>);

/// The decoder's input.
struct Decoder {
    input: ChildStdin,
    thinner: Thinner,
    /// The fragmented MP4 header written last.
    map: Option<Url>,
}

impl Decoder {
    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.map.is_some() {
            return self.input.write_all(bytes).await;
        }
        self.input.write_all(&self.thinner.push(bytes)).await
    }
}

/// Feeds the stream of the page `source` to the decoder until the stream ends or fails.
/// streamlink pipes a stream this reader does not support.
pub async fn feed(source: &str, input: std::process::ChildStdin) -> io::Result<()> {
    let mut decoder = Decoder {
        input: ChildStdin::from_std(input)?,
        thinner: Thinner::default(),
        map: None,
    };
    if !read(source, &mut decoder).await? {
        pipe(source, &mut decoder).await?;
    }
    decoder.input.write_all(&decoder.thinner.finish()).await
}

/// Starts streamlink for the stream of the page `source`. Dropping it kills and reaps it.
fn streamlink(options: &[&str], source: &str) -> io::Result<(Pipeline, ChildStdout)> {
    let mut streamlink = Command::new(STREAMLINK)
        .args(options)
        .args([source, QUALITY])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = streamlink.stdout.take();
    let streamlink = Pipeline(vec![streamlink]);
    let stdout = stdout.ok_or_else(|| io::Error::other("streamlink stdout unavailable"))?;
    Ok((streamlink, ChildStdout::from_std(stdout)?))
}

/// Copies the stream that streamlink writes to the decoder.
async fn pipe(source: &str, decoder: &mut Decoder) -> io::Result<()> {
    tracing::info!(stream = source, "streamlink pipes this stream");
    let (mut streamlink, mut stdout) = streamlink(
        &[
            "--stdout",
            // Since streamlink 7.2.0 `--quiet` suppresses errors too, hiding the
            // reason a stream failed; warnings go to the inherited stderr.
            "--loglevel",
            "warning",
            "--stream-segment-timeout",
            &STREAMLINK_TIMEOUT.as_secs().to_string(),
            // By default the playlist is read once per target duration, which for Twitch
            // is every third segment.
            "--hls-playlist-reload-time",
            "segment",
            "--twitch-low-latency",
        ],
        source,
    )?;
    let mut buf = vec![0; PIPE_BYTES];
    loop {
        match stdout.read(&mut buf).await? {
            0 => break,
            read => decoder.write(&buf[..read]).await?,
        }
    }
    let status = loop {
        match streamlink.0[0].try_wait()? {
            Some(status) => break status,
            None => tokio::time::sleep(RETRY).await,
        }
    };
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("streamlink exited with {status}")))
    }
}

/// Reads an HLS stream to its end, or returns `false` when streamlink has to.
async fn read(source: &str, decoder: &mut Decoder) -> io::Result<bool> {
    let mut found = None;
    if source.contains(TWITCH) {
        let resolved = tokio::time::timeout(RESOLVE_TIMEOUT, resolve(source)).await;
        match resolved.unwrap_or_else(|late| Err(late.into())) {
            Ok(resolved) => found = Some(resolved),
            Err(offline) if offline.kind() == io::ErrorKind::NotFound => return Err(offline),
            Err(error) => {
                tracing::warn!(stream = source, ?error, "resolving with streamlink instead");
            }
        }
    }
    if found.is_none() {
        found = resolve_with_streamlink(source).await?;
    }
    let Some((client, playlist_url, first)) = found else {
        return Ok(false);
    };

    // Holds the segments' numbers and addresses, not their data: that is only read when the
    // decoder takes it.
    let (listed, mut unread) = channel(LIVE_EDGE);
    let write = async {
        let mut next = 0_u128;
        let mut partial: Option<(u64, usize)> = None;
        while let Some((sequence, map, low_latency, prefetch, url)) = unread.recv().await {
            if u128::from(sequence) < next {
                continue;
            }
            if next == 0 && partial.is_none() {
                decoder.thinner.anchor = low_latency;
                decoder.thinner.anchor_large = true;
            }
            if let Some(map) = map {
                match decoder.map.as_ref() {
                    Some(old) if old != &map => {
                        return Err(io::Error::other("the MP4 header changed"));
                    }
                    None => {
                        decoder.map = Some(map.clone());
                        let (written, complete) = copy(&client, map, decoder, 0, ATTEMPTS).await?;
                        if !complete || written == 0 {
                            return Err(io::Error::other("the MP4 header cannot be read"));
                        }
                    }
                    Some(_) => {}
                }
            }
            let start = partial
                .filter(|(seq, _)| *seq == sequence)
                .map_or(0, |(_, written)| written);
            let attempts = if prefetch { 1 } else { ATTEMPTS };
            let (written, complete) = copy(&client, url, decoder, start, attempts).await?;
            if written > 0 {
                if complete || !prefetch {
                    partial = None;
                    next = u128::from(sequence) + 1;
                } else {
                    partial = Some((sequence, written));
                }
            }
        }
        Ok(())
    };
    Ok(tokio::try_join!(follow(&client, &playlist_url, first, listed), write)?.0)
}

/// Finds the media playlist of a Twitch channel or video, and the client to read it with. A
/// channel that is not live is `NotFound`.
async fn resolve(source: &str) -> io::Result<Found> {
    let (live, id) = page(source).ok_or_else(|| io::Error::other("not a channel or a video"))?;
    let (grant, path, [signature_name, token_name]) = if live {
        let path = format!("api/v2/channel/hls/{}", id.to_lowercase());
        ("streamPlaybackAccessToken", path, ["sig", "token"])
    } else {
        let path = format!("vod/v2/{id}");
        ("videoPlaybackAccessToken", path, ["nauthsig", "nauth"])
    };
    let client = twitch_client(live)?;
    let api = |address: &str| std::env::var(API_VARIABLE).unwrap_or_else(|_| address.to_string());

    let answer: Value = client
        .post(format!("{}/gql", api(TOKEN_API)))
        .header("Client-ID", CLIENT_ID)
        .json(&json!({
            "operationName": "PlaybackAccessToken",
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": TOKEN_QUERY}},
            "variables": {
                "isLive": live,
                "login": if live { id } else { "" },
                "isVod": !live,
                "vodID": if live { "" } else { id },
                "playerType": "embed",
                "platform": "site",
            },
        }))
        .send()
        .await
        .map_err(hidden)?
        .json()
        .await
        .map_err(hidden)?;
    let granted = &answer["data"][grant];
    let (Some(signature), Some(token)) = (granted["signature"].as_str(), granted["value"].as_str())
    else {
        return Err(io::Error::other(format!("no access token: {answer}")));
    };

    let response = client
        .get(format!("{}/{path}.m3u8", api(PLAYLIST_API)))
        .query(&[
            ("platform", "web"),
            // Any number.
            ("p", &OffsetDateTime::now_utc().microsecond().to_string()),
            ("allow_source", TRUE),
            ("allow_audio_only", TRUE),
            ("playlist_include_framerate", TRUE),
            ("multigroup_video", TRUE),
            ("supported_codecs", "h264"),
            (signature_name, signature),
            (token_name, token),
        ])
        .query(live.then_some(("fast_bread", "True")).as_slice())
        .send()
        .await
        .map_err(hidden)?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(io::Error::new(io::ErrorKind::NotFound, OFFLINE_ERROR));
    }
    let list = read_text(response).await?;
    if list.contains(OFFLINE) {
        return Err(io::Error::new(io::ErrorKind::NotFound, OFFLINE_ERROR));
    }
    let (name, address) = rendition(&list)
        .ok_or_else(|| io::Error::other(format!("no rendition to read: {status}")))?;
    let url = Url::parse(address).map_err(io::Error::other)?;
    // The list of a stream that has just ended can still name its playlists.
    let first = fetch(&client, &url).await.map_err(|(_, error)| error)?;
    if first.1.segments.is_empty() {
        return Err(io::Error::other("the playlist is empty"));
    }
    tracing::info!(stream = source, rendition = name, "resolved");
    Ok((client, url, Some(first)))
}

/// Has streamlink find the media playlist. `None` means it is not an HLS stream.
async fn resolve_with_streamlink(source: &str) -> io::Result<Option<Found>> {
    let (streamlink, stdout) = streamlink(&["--loglevel", "none", "--json"], source)?;
    let mut answer = Vec::new();
    tokio::time::timeout(
        STREAMLINK_TIMEOUT,
        stdout.take(MAX_TEXT as u64 + 1).read_to_end(&mut answer),
    )
    .await
    .unwrap_or_else(|late| Err(late.into()))?;
    drop(streamlink);
    if answer.len() > MAX_TEXT {
        return Err(io::Error::other("streamlink output is too large"));
    }
    let resolved: Resolved = serde_json::from_slice(&answer)?;
    if !resolved.error.is_empty() {
        return Err(io::Error::other(resolved.error));
    }
    if resolved.kind != "hls" {
        return Ok(None);
    }
    let mut headers = HeaderMap::try_from(&resolved.headers).map_err(io::Error::other)?;
    // This client decodes none.
    headers.remove(ACCEPT_ENCODING);
    let url = Url::parse(&resolved.url).map_err(io::Error::other)?;
    Ok(Some((client(headers)?, url, None)))
}

/// Reuses the Twitch client across reconnects so TLS state and keep-alive pools stay warm.
fn twitch_client(live: bool) -> io::Result<Client> {
    static LIVE: OnceLock<Client> = OnceLock::new();
    static VOD: OnceLock<Client> = OnceLock::new();
    cached_client(if live { &LIVE } else { &VOD }, || {
        let mut headers = HeaderMap::from_iter([(USER_AGENT, HeaderValue::from_static(BROWSER))]);
        if live {
            headers.insert(REFERER, HeaderValue::from_static(PLAYER));
            headers.insert(ORIGIN, HeaderValue::from_static(PLAYER));
        }
        headers
    })
}

/// The client for one connection, which sends `headers` with every request.
fn client(headers: HeaderMap) -> io::Result<Client> {
    if headers.is_empty() {
        static DEFAULT: OnceLock<Client> = OnceLock::new();
        return cached_client(&DEFAULT, HeaderMap::new);
    }
    build_client(headers)
}

fn cached_client(
    slot: &OnceLock<Client>,
    headers: impl FnOnce() -> HeaderMap,
) -> io::Result<Client> {
    if let Some(cached) = slot.get() {
        return Ok(cached.clone());
    }
    let built = build_client(headers())?;
    Ok(slot.get_or_init(|| built).clone())
}

fn build_client(headers: HeaderMap) -> io::Result<Client> {
    Client::builder()
        .default_headers(headers)
        .connect_timeout(TIMEOUT)
        .read_timeout(TIMEOUT)
        .build()
        .map_err(io::Error::other)
}

/// The error without its URL, which can carry the session's token.
fn hidden(error: reqwest::Error) -> io::Error {
    io::Error::other(error.without_url())
}

/// Whether a Twitch page is a live channel or a video, and its name or number. Clips and the
/// like are `None`.
fn page(source: &str) -> Option<(bool, &str)> {
    let (site, path) = source.split_once(TWITCH)?;
    if !["https://www.", "https://"].contains(&site) {
        return None;
    }
    let path = path.split('?').next()?.trim_end_matches('/');
    match path.split_once('/') {
        None => Some((true, path)),
        Some(("videos", id)) => Some((false, id)),
        Some(_) => None,
    }
}

/// The name and address of the rendition streamlink would pick for `QUALITY`. It names each
/// from its variant id, matching `#EXT-X-MEDIA` entry, or resolution and frame rate; skips
/// portrait streams; and ranks source variants above transcodes by height plus frame rate.
fn rendition(list: &str) -> Option<(String, &str)> {
    fn strip_source(name: &str) -> &str {
        const SOURCE: &str = " (source)";
        name.len()
            .checked_sub(SOURCE.len())
            .filter(|&at| name.is_char_boundary(at) && name[at..].eq_ignore_ascii_case(SOURCE))
            .map_or(name, |at| &name[..at])
    }
    let mut media = HashMap::new();
    for line in list.lines() {
        let Some(info) = line.strip_prefix("#EXT-X-MEDIA:") else {
            continue;
        };
        let info = attributes(info);
        if info
            .get("TYPE")
            .is_none_or(|kind| kind.eq_ignore_ascii_case("VIDEO"))
            && let (Some(group), Some(name)) = (info.get("GROUP-ID"), info.get("NAME"))
        {
            media.insert(*group, *name);
        }
    }
    let mut renditions = Vec::new();
    let mut lines = list.lines();
    while let Some(line) = lines.next() {
        let Some(info) = line.strip_prefix("#EXT-X-STREAM-INF:") else {
            continue;
        };
        let info = attributes(info);
        let Some(address) = lines.next() else {
            break;
        };
        if info
            .get("IVS-GROUPS")
            .is_some_and(|group| group.eq_ignore_ascii_case("portrait"))
        {
            continue;
        }
        let height = info
            .get("RESOLUTION")
            .and_then(|res| res.split_once('x')?.1.parse::<u32>().ok());
        let name = info
            .get("STABLE-VARIANT-ID")
            .copied()
            .or_else(|| {
                info.get("VIDEO")
                    .and_then(|video| media.get(video).copied())
            })
            .map(|name| strip_source(name).to_string())
            .or_else(|| {
                let height = height?;
                match info
                    .get("FRAME-RATE")
                    .and_then(|rate| rate.parse::<f64>().ok())
                {
                    Some(fps) if fps.is_finite() && fps > 0.0 => {
                        Some(format!("{height}p{}", fps.round() as u32))
                    }
                    _ => Some(format!("{height}p")),
                }
            });
        if let Some(name) = name {
            renditions.push((name, height, address));
        }
    }
    let size = |(name, height, _): &(String, Option<u32>, &str)| -> Option<u32> {
        if name.eq_ignore_ascii_case("audio_only") {
            return None;
        }
        if SOURCE_VARIANTS
            .iter()
            .any(|source| name.eq_ignore_ascii_case(source))
        {
            return Some(100_000_u32.saturating_add(height.unwrap_or(0)));
        }
        let (height, rate) = name.split_once('p')?;
        let height: u32 = height.parse().ok()?;
        Some(height.saturating_add(rate.parse().unwrap_or(0)))
    };
    QUALITY.split(',').find_map(|wanted| {
        if wanted == BEST {
            let largest = renditions.iter().max_by_key(|r| size(r))?;
            return size(largest).map(|_| (largest.0.clone(), largest.2));
        }
        renditions
            .iter()
            .find(|r| r.0.eq_ignore_ascii_case(wanted))
            .map(|r| (r.0.clone(), r.2))
    })
}

/// Sends on every new segment but the ads until the stream ends, beginning with the playlist
/// that was read `first`, if any. A prefetch segment is sent on again once it is finished,
/// since it may not have been readable before. Returns `false` when the playlist is not
/// supported.
async fn follow(
    client: &Client,
    url: &Url,
    mut first: Option<Fetched>,
    listed: Sender<(u64, Option<Url>, bool, bool, Url)>,
) -> io::Result<bool> {
    let mut finished: Option<u128> = None;
    let mut prefetched: Option<u128> = None;
    let mut advanced = Instant::now();
    // When to look for the next segment. That is early by one RELOAD after a look in vain, and
    // by twice as much each time that the first look finds the segment, which can have been
    // listed for a while then. So a new connection looks again at once.
    let mut due = Instant::now();
    let mut early = QUIET;
    loop {
        let requested = Instant::now();
        let margin = mem::replace(&mut early, RELOAD);
        let read = match first.take() {
            Some(read) => Ok(read),
            None => fetch(client, url).await,
        };
        let floor = if read.is_ok() { RELOAD } else { RETRY };
        let answered = match read {
            Ok((_, playlist)) if playlist.unsupported => return Ok(false),
            Ok((base, playlist)) => {
                let ended = playlist.ended;
                let start = u128::from(playlist.start());
                // One that is an ad counts too, since a connection can begin in a break.
                let low_latency = playlist.segments.iter().any(|segment| segment.prefetch);
                for segment in playlist.segments {
                    let next = if segment.prefetch {
                        &mut prefetched
                    } else {
                        &mut finished
                    };
                    let seq = u128::from(segment.sequence);
                    // A prefetch segment that looks like an ad is judged again on the next read:
                    // the end of an ad break is a discontinuity too.
                    if seq < next.unwrap_or(start) || (segment.prefetch && segment.ad) {
                        continue;
                    }
                    if !segment.prefetch && next.is_some_and(|next| next < seq) {
                        // The playlist lists the last 30 s.
                        tracing::warn!(?next, segment.sequence, "segments went by unread");
                    }
                    *next = Some(seq + 1);
                    due = requested + segment.duration.saturating_sub(margin);
                    early = QUIET.min(margin * 2);
                    if !segment.ad {
                        let address = |uri: &String| base.join(uri).map_err(io::Error::other);
                        let map = segment.map.as_ref().map(address).transpose()?;
                        let listing = (
                            segment.sequence,
                            map,
                            low_latency,
                            segment.prefetch,
                            address(&segment.uri)?,
                        );
                        // Fails only once the writer has, which ends this too.
                        let _ = listed.send(listing).await;
                    }
                    advanced = Instant::now();
                }
                if ended {
                    return Ok(true);
                }
                true
            }
            Err((answered, error)) => {
                tracing::warn!(?error, "playlist request failed");
                answered
            }
        };
        // Without an answer the network is down, not the stream, which may go on after it.
        if answered && advanced.elapsed() >= QUIET {
            return Err(io::Error::other("the playlist stopped advancing"));
        }
        // An overdue segment is asked for less often the later it gets.
        tokio::time::sleep_until(due.max(requested + floor.max(due.elapsed() / 8)).into()).await;
    }
}

/// Reads a response body as UTF-8 text, capped at [`MAX_TEXT`] bytes.
async fn read_text(mut response: Response) -> io::Result<String> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_TEXT as u64)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "playlist is too large",
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(hidden)? {
        if body.len().saturating_add(chunk.len()) > MAX_TEXT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "playlist is too large",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Reads the playlist, after any redirect. The error flag tells whether the server answered.
async fn fetch(client: &Client, url: &Url) -> Result<Fetched, (bool, io::Error)> {
    let response = client
        .get(url.clone())
        .send()
        .await
        .and_then(Response::error_for_status)
        .map_err(|error| (error.is_status(), hidden(error)))?;
    let base = response.url().clone();
    let text = read_text(response)
        .await
        .map_err(|error| (error.kind() == io::ErrorKind::InvalidData, error))?;
    Ok((base, Playlist::parse(&text)))
}

/// Copies one segment to the decoder as it arrives, starting after `written` bytes, and returns
/// the total bytes written and whether the response ended cleanly. A new try skips the bytes
/// already written, since a segment's content does not change.
async fn copy(
    client: &Client,
    url: Url,
    decoder: &mut Decoder,
    mut written: usize,
    attempts: u32,
) -> io::Result<(usize, bool)> {
    let mut attempt = 1;
    loop {
        let mut skip = written;
        let response = client.get(url.clone()).send().await;
        let error = match response.and_then(Response::error_for_status) {
            Ok(mut response) => loop {
                match response.chunk().await {
                    Ok(Some(mut chunk)) => {
                        let fresh = chunk.split_off(skip.min(chunk.len()));
                        skip -= chunk.len();
                        decoder.write(&fresh).await?;
                        written += fresh.len();
                    }
                    Ok(None) => return Ok((written, true)),
                    Err(error) => break error,
                }
            },
            Err(error) => error,
        };
        // The URL carries the session's token; it stays out of the log.
        tracing::warn!(attempt, written, error = ?error.without_url(), "segment request failed");
        if attempt == attempts {
            // Past a cut ffmpeg finds its way in a transport stream, but not in an MP4.
            return if written > 0 && attempts == ATTEMPTS && decoder.map.is_some() {
                Err(io::Error::other("an MP4 fragment was cut short"))
            } else {
                Ok((written, false))
            };
        }
        attempt += 1;
        tokio::time::sleep(RETRY).await;
    }
}

impl Playlist {
    /// The segment a connection starts with. A finished stream is read from its beginning.
    fn start(&self) -> u64 {
        let finished = self.segments.iter().filter(|s| !s.prefetch).count();
        let edge = if self.ended { finished } else { LIVE_EDGE };
        self.segments
            .get(finished.saturating_sub(edge))
            .map_or(0, |s| s.sequence)
    }

    /// Marks the segments Twitch stitched in as ads: those titled `Amazon` or dated inside a
    /// stitched-ad date range. A low-latency channel also lists the segments Twitch is still
    /// receiving; after a discontinuity those are ads.
    fn parse(text: &str) -> Playlist {
        let mut playlist = Playlist::default();
        let mut sequence = Some(0_u64);
        let mut date: Option<OffsetDateTime> = None;
        let mut ads: Vec<(OffsetDateTime, Option<OffsetDateTime>)> = Vec::new();
        let mut map = None;
        let mut info = (Duration::ZERO, "");
        let mut discontinuity = false;
        for line in text.lines().map(str::trim) {
            let (tag, value) = line.split_once(':').unwrap_or((line, ""));
            match tag {
                "#EXT-X-MEDIA-SEQUENCE" => sequence = Some(value.parse().unwrap_or(0)),
                "#EXT-X-ENDLIST" => playlist.ended = true,
                "#EXT-X-BYTERANGE" => playlist.unsupported = true,
                "#EXT-X-MAP" => {
                    let attributes = attributes(value);
                    playlist.unsupported |= attributes.contains_key("BYTERANGE");
                    map = attributes.get("URI").map(ToString::to_string);
                }
                "#EXT-X-KEY" => playlist.unsupported |= !value.contains("METHOD=NONE"),
                "#EXT-X-PROGRAM-DATE-TIME" => date = OffsetDateTime::parse(value, &Rfc3339).ok(),
                "#EXT-X-DATERANGE" => ads.extend(ad_range(value)),
                "#EXTINF" => {
                    let (duration, title) = value.split_once(',').unwrap_or((value, ""));
                    info = (seconds(duration).unwrap_or_default(), title);
                }
                "#EXT-X-DISCONTINUITY" => discontinuity = true,
                "#EXT-X-TWITCH-LIVE-SEQUENCE" => {
                    discontinuity &= playlist.segments.last().is_none_or(|s| s.ad);
                }
                _ if line.is_empty() || (line.starts_with('#') && tag != PREFETCH) => {}
                _ => {
                    let Some(current) = sequence else {
                        continue;
                    };
                    let prefetch = tag == PREFETCH;
                    // A prefetch segment has no tags of its own: it is taken to last as long
                    // as the one before.
                    let (duration, title) = info;
                    let in_ad = |date: OffsetDateTime| {
                        ads.iter()
                            .any(|(start, end)| *start <= date && end.is_none_or(|end| date < end))
                    };
                    playlist.segments.push(Segment {
                        sequence: current,
                        uri: if prefetch { value } else { line }.to_string(),
                        map: map.clone(),
                        duration,
                        ad: title.contains("Amazon")
                            || date.is_some_and(in_ad)
                            || (prefetch && discontinuity),
                        prefetch,
                    });
                    info.1 = "";
                    sequence = current.checked_add(1);
                    // The date of a segment that is listed without one. streamlink works it out
                    // for prefetch segments only.
                    date = date.and_then(|date| after(date, duration));
                    discontinuity &= prefetch;
                }
            }
        }
        playlist
    }
}

/// The span of a Twitch stitched-ad date range, or `None` for any other date range. One
/// without an end is still open.
fn ad_range(value: &str) -> Option<(OffsetDateTime, Option<OffsetDateTime>)> {
    let attributes = attributes(value);
    if attributes.get("CLASS") != Some(&"twitch-stitched-ad")
        && !attributes
            .get("ID")
            .is_some_and(|id| id.starts_with("stitched-ad-"))
    {
        return None;
    }
    let instant = |name| OffsetDateTime::parse(attributes.get(name)?, &Rfc3339).ok();
    let length = |name| seconds(attributes.get(name)?);
    let start = instant("START-DATE")?;
    let end = instant("END-DATE").or_else(|| {
        let duration = length("DURATION").or_else(|| length("PLANNED-DURATION"))?;
        after(start, duration)
    });
    Some((start, end))
}

/// The attributes of a playlist tag.
fn attributes(mut list: &str) -> HashMap<&str, &str> {
    let mut attributes = HashMap::new();
    while let Some((name, tail)) = list.split_once('=') {
        let (value, tail) = match tail.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
            None => tail.split_at(tail.find(',').unwrap_or(tail.len())),
        };
        attributes.insert(name.trim(), value);
        list = tail.trim_start_matches([',', ' ']);
    }
    attributes
}

fn seconds(value: &str) -> Option<Duration> {
    Duration::try_from_secs_f64(value.parse().ok()?).ok()
}

fn after(date: OffsetDateTime, duration: Duration) -> Option<OffsetDateTime> {
    date.checked_add(duration.try_into().ok()?)
}
