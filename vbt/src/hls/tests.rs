//! Properties of the playlist parsers.

use std::fmt::Write as _;

use tear_pbt::prelude::*;
use time::macros::datetime;

use super::*;

/// How a playlist says that a segment is an ad.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ad {
    EndDate,
    Duration,
    PlannedDuration,
    Title,
}

/// A playlist must read back as what was printed: the numbers, addresses, durations and ads of
/// its segments, dated or not, and the segment to start with, three behind live or the first of
/// a finished stream. `END-DATE` goes before `DURATION`, and that before `PLANNED-DURATION`.
#[tear_pbt::test(runs = 2000)]
fn a_printed_playlist_reads_back() {
    let segment = gens::tuple((
        gens::constant_from([2000_u64, 1, 500, 2002, 6006]),
        gens::bool_with_prob(0.35),
        gens::bool(),
    ));
    let playlist = (
        gens::constant_from([0, 7, u64::MAX - 20]),
        gens::vec(segment, 1..=7),
        gens::usize_range(0..=2),
        gens::constant_from([Ad::EndDate, Ad::Duration, Ad::PlannedDuration, Ad::Title]),
        gens::constant_from(["CLASS=\"twitch-stitched-ad\"", "ID=\"stitched-ad-1\""]),
        gens::bool(),
        gens::constant_from(["\n", "\r\n"]),
    );
    property(
        playlist,
        |_cx, (first, list, prefetch, kind, name, ended, newline)| {
            let uri = |at| format!("https://example.invalid/{at}?a=b:c,d");
            let mut date = datetime!(2026-12-23 20:00 UTC);
            let mut text = format!("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
            let mut wanted = Vec::new();
            let listed =
                |at, duration, ad, prefetch| (duration, ad, prefetch, first + at as u64, uri(at));
            for (at, &(milliseconds, ad, dated)) in list.iter().enumerate() {
                let duration = Duration::from_millis(milliseconds);
                let length = duration.as_secs_f64();
                let [from, to] = [date, date + duration].map(|date| date.format(&Rfc3339).unwrap());
                date += duration;
                if ad && kind != Ad::Title {
                    let end = match kind {
                        Ad::EndDate => format!("END-DATE=\"{to}\",DURATION=99"),
                        Ad::Duration => format!("DURATION={length},PLANNED-DURATION=99"),
                        _ => format!("PLANNED-DURATION={length}"),
                    };
                    let _ = writeln!(text, "#EXT-X-DATERANGE:{name},START-DATE=\"{from}\",{end}");
                }
                if at == 0 || dated {
                    let _ = writeln!(text, "#EXT-X-PROGRAM-DATE-TIME:{from}");
                }
                let title = if ad && kind == Ad::Title {
                    "Amazon|1"
                } else {
                    "live"
                };
                let _ = write!(text, "#EXTINF:{length},{title}\n{}\n", uri(at));
                wanted.push(listed(at, duration, ad, false));
            }
            for at in list.len()..list.len() + prefetch {
                let _ = writeln!(text, "{PREFETCH}:{}", uri(at));
                wanted.push(listed(at, wanted[at - 1].0, false, true));
            }
            if ended {
                text.push_str("#EXT-X-ENDLIST\n");
            }
            let read = Playlist::parse(&text.replace('\n', newline));
            let behind = if ended { list.len() } else { 3 };
            let start = first + list.len().saturating_sub(behind) as u64;
            prop_assert_eq!(
                (read.ended, read.unsupported, read.start()),
                (ended, false, start)
            );
            let got: Vec<_> = read
                .segments
                .into_iter()
                .map(|s| (s.duration, s.ad, s.prefetch, s.sequence, s.uri))
                .collect();
            prop_assert_eq!(got, wanted, "{text}");
        },
    )
    .check();
}

/// No list of these tags with extreme, malformed or random values may make the parsers panic,
/// since a release build aborts on a panic.
#[tear_pbt::test(runs = 5000)]
fn no_text_panics() {
    let tag = gens::constant_from([
        "",
        "#EXTINF:",
        "#EXT-X-MEDIA-SEQUENCE:",
        "#EXT-X-PROGRAM-DATE-TIME:",
        "#EXT-X-DATERANGE:ID=\"stitched-ad-1\",START-DATE=\"9999-12-31T23:59:59Z\",DURATION=",
        "#EXT-X-DATERANGE:",
        "#EXT-X-TWITCH-PREFETCH:",
        "#EXT-X-MEDIA:GROUP-ID=\"g\",NAME=",
        "#EXT-X-STREAM-INF:VIDEO=\"g\",STABLE-VARIANT-ID=",
        "#EXT-X-STREAM-INF:RESOLUTION=1x720,FRAME-RATE=",
    ]);
    let value = gens::one_of([
        gens::constant_from([
            "18446744073709551615",
            "1e18",
            "1e400",
            "-1",
            "nan",
            "9999-12-31T23:59:59.999999999Z",
            "-9999-01-01T00:00:00Z",
            "4294967295p4294967295",
            "\"\u{df} (SOURCE)\"",
            "\"=\"",
            "A=\"b",
        ])
        .map(str::to_string),
        gens::string().max_len(12),
    ]);
    let line = gens::tuple((tag, value)).map(|(tag, value)| format!("{tag}{value}"));
    property(gens::vec(line, 0..=12), |_cx, lines| {
        let text = lines.join("\n");
        let _ = Playlist::parse(&text).start();
        let _ = rendition(&text);
    })
    .check();
}

/// The rendition must be the first of 720p30, 720p and 720p60 that the channel has, else the
/// source, else the largest, and never a portrait or an audio-only one, wherever its name is
/// given: `STABLE-VARIANT-ID`, the `#EXT-X-MEDIA` entry, or the resolution and frame rate.
#[tear_pbt::test(runs = 2000)]
fn the_rendition_is_the_best_there_is() {
    // Best first.
    const NAMES: [&str; 9] = [
        "720p30",
        "720p",
        "720p60",
        "chunked",
        "1440p60",
        "1080p60",
        "1080p30",
        "480p30",
        "audio_only",
    ];
    let variant = gens::tuple((
        gens::usize_range(0..=NAMES.len() - 1),
        gens::usize_range(0..=2),
        gens::bool_with_prob(0.2),
    ));
    property(gens::vec(variant, 0..=6), |_cx, variants| {
        let mut list = String::new();
        for &(rank, named, portrait) in &variants {
            let name = NAMES[rank];
            let info = match (named, name.split_once('p')) {
                (0, Some((height, ""))) => format!("RESOLUTION=1x{height}"),
                (0, Some((height, rate))) => format!("RESOLUTION=1x{height},FRAME-RATE={rate}.000"),
                (1, _) => {
                    let _ = writeln!(
                        list,
                        "#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"{name}\",NAME=\"{name} (source)\""
                    );
                    format!("VIDEO=\"{name}\"")
                }
                _ => format!("STABLE-VARIANT-ID=\"{name}\""),
            };
            let group = if portrait {
                ",IVS-GROUPS=\"portrait\""
            } else {
                ""
            };
            let _ = write!(list, "#EXT-X-STREAM-INF:{info}{group}\n{name}/{portrait}\n");
        }
        let wanted = variants
            .iter()
            .filter(|(.., portrait)| !portrait)
            .map(|(rank, ..)| *rank)
            .min()
            .map(|rank| NAMES[rank])
            .filter(|name| *name != "audio_only")
            .map(|name| (name.to_string(), format!("{name}/false")));
        let got = rendition(&list).map(|(name, address)| (name, address.to_string()));
        prop_assert_eq!(got, wanted, "{list}");
    })
    .check();
}
