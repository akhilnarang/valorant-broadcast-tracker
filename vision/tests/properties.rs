//! What the readers must hold to on real strips, overlays and tag plates changed in known ways,
//! and the learned tag crops under any order of lessons, restarts and damaged files.
//! What is read off a real picture is measured and not proven, so those tests fix the seed: a
//! failure comes from a change to the code. `PBT_SEED` and `PBT_MAX_RUNS` try other cases.

mod common;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use common::{frames_dir, load_named};
use tear_pbt::prelude::*;
use vbt_vision::frame::{Frame, Rect};
use vbt_vision::learned::{Crops, KEEP};
use vbt_vision::recognizer::Recognizer;
use vbt_vision::regions::{MAP_STRIP, PAUSE_CARD, PAUSE_HEADER, TEAM_LEFT};

/// Frames with the map their strip names and the tags of their two plates.
const FRAMES: [(&str, &str, [&str; 2]); 13] = [
    ("summit-5-12.png", "Summit", ["VIT", "LOUD"]),
    ("summit-12-4.jpg", "Summit", ["LOUD", "EDG"]),
    ("ge-vit-abyss-4322.jpg", "Abyss", ["GE", "VIT"]),
    ("prx-g2-lotus-ticker.jpg", "Lotus", ["PRX", "G2"]),
    ("lotus-occlusion-15979.jpg", "Lotus", ["LOUD", "EDG"]),
    ("haven-0-0.jpg", "Haven", ["LOUD", "VIT"]),
    ("split-0-0.jpg", "Split", ["NS", "VIT"]),
    ("bind-0-0.jpg", "Bind", ["LEV", "LOUD"]),
    ("fracture-0-0.jpg", "Fracture", ["PRX", "LEV"]),
    ("sunset-0-0.jpg", "Sunset", ["LOUD", "NRG"]),
    ("pearl-0-0.jpg", "Pearl", ["FUT", "VIT"]),
    ("breeze-0-0.jpg", "Breeze", ["BST", "G2"]),
    ("corrode-0-0.jpg", "Corrode", ["PRX", "NS"]),
];

static RECOGNIZER: LazyLock<Recognizer> = LazyLock::new(|| Recognizer::new().unwrap());

/// A byte that looks random, the same for the same `seed` and `i`.
fn noise(seed: u64, i: usize) -> u8 {
    let z = (seed ^ i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((z ^ (z >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9) >> 56) as u8
}

/// The pixel box `r` of `f`, with the picture moved right and down in it.
fn moved(f: &Frame, r: Rect, (dx, dy): (i64, i64)) -> Frame {
    f.crop_raw(Rect::new(
        r.left - dx,
        r.top - dy,
        r.right - dx,
        r.bottom - dy,
    ))
}

/// `f` with every channel multiplied by `gain` and then raised by `lift`.
fn relit(mut f: Frame, (gain, lift): (f64, f64)) -> Frame {
    for v in &mut f.pix {
        *v = (f64::from(*v) * gain + lift).round() as u8;
    }
    f
}

/// A gain and a lift that keep every level inside 0 to 255.
fn light(dimmest: f64) -> Gen<(f64, f64)> {
    gens::tuple((gens::f64_range(dimmest..=1.0), gens::f64_range(0.0..=1.0)))
        .map(|(gain, lift)| (gain, lift * 255.0 * (1.0 - gain)))
}

fn shift(x: i64, y: i64) -> Gen<(i64, i64)> {
    gens::tuple((gens::i64_range(-x..=x), gens::i64_range(-y..=y)))
}

/// The strip names its map when it is moved by up to 8 pixels across and 1 up or down and has lost
/// up to half its contrast.
#[tear_pbt::test(runs = 300, seed = 1)]
fn a_moved_strip_keeps_its_map() {
    let frames = FRAMES.map(|f| load_named(&frames_dir(), f.0));
    property(
        (
            gens::usize_range(0..=FRAMES.len() - 1),
            shift(8, 1),
            light(0.5),
        ),
        |_cx, (i, by, light)| {
            let strip = relit(moved(&frames[i], MAP_STRIP, by), light);
            let (name, map, _) = FRAMES[i];
            prop_assert_eq!(RECOGNIZER.map(&strip), map, "{name}");
        },
    )
    .check();
}

/// A pause overlay up to a pixel off reads as its own kind, and as its own kind or as nothing when
/// it has lost up to half its contrast. A frame without an overlay never reads as a pause.
#[tear_pbt::test(runs = 300, seed = 1)]
fn a_pause_overlay_reads_as_its_own_kind() {
    const PAUSES: [(&str, &str); 10] = [
        ("tech-pause-2610.jpg", "tech_pause"),
        ("tech-pause-gear-5445.jpg", "tech_pause"),
        ("timeout-8385.jpg", "timeout"),
        ("halftime-6000.jpg", "halftime"),
        ("lotus-half-time.jpg", "halftime"),
        ("halftime-card-2790.jpg", "halftime"),
        ("halftime-card-vit-loud-5190.jpg", "halftime"),
        ("countdown-card-5835.jpg", ""),
        ("stage-3712.jpg", ""),
        ("falsegame-084018.png", ""),
    ];
    let frames = PAUSES.map(|p| load_named(&frames_dir(), p.0));
    property(
        (
            gens::usize_range(0..=PAUSES.len() - 1),
            shift(1, 1),
            gens::option(light(0.5)),
        ),
        |_cx, (i, by, light)| {
            let f = &frames[i];
            let [header, card] = [PAUSE_HEADER, PAUSE_CARD]
                .map(|r| relit(moved(f, f.scale(r), by), light.unwrap_or((1.0, 0.0))));
            let (read, ok) = RECOGNIZER.pause(&header, &card);
            let (name, kind) = PAUSES[i];
            prop_assert!(
                read.kind == kind || light.is_some() && !ok,
                "{name} shows {kind:?}: {read:?}"
            );
        },
    )
    .check();
}

/// Crops learned from 2 to 12 real plates name a plate as the team it shows or as none, whichever
/// two teams are expected and whether or not the shown one was learned.
#[tear_pbt::test(runs = 500, seed = 1)]
fn learned_crops_never_name_another_team() {
    let frames = FRAMES.map(|f| load_named(&frames_dir(), f.0));
    let tag = |(i, side): (usize, usize)| FRAMES[i].2[side];
    let plate = || {
        gens::tuple((
            gens::usize_range(0..=FRAMES.len() - 1),
            gens::usize_range(0..=1),
        ))
    };
    property(
        (
            gens::vec(plate(), 2..=12),
            gens::usize_range(0..=FRAMES.len() - 1),
            plate(),
            plate(),
        ),
        |_cx, (lessons, i, a, b)| {
            let mut store = Crops::open(None).unwrap();
            for (frame, side) in lessons {
                let mut codes = [""; 2];
                codes[side] = tag((frame, side));
                store.learn(&frames[frame], codes).unwrap();
            }
            let read = store.read(&frames[i], &[tag(a), tag(b)].map(String::from));
            let (name, _, tags) = FRAMES[i];
            for (got, shown) in [&read.left, &read.right].into_iter().zip(tags) {
                prop_assert!(
                    got.is_empty() || got == shown,
                    "{name} shows {shown}: {read:?}"
                );
            }
        },
    )
    .check();
}

const CODES: [&str; 2] = ["TL", "G2"];
/// The top rows of a frame at 720p and at 1080p.
const SIZES: [(usize, usize); 2] = [(1280, 60), (1920, 90)];

/// A frame of `SIZES[size]` whose left tag plate shows one of the made-up tags 0 to 7.
fn drawn_tag(tag: usize, size: usize) -> Frame {
    let (w, h) = SIZES[size];
    let mut f = Frame::from_rgb(w, h, vec![30; w * h * 3]).unwrap();
    let r = f.scale(TEAM_LEFT);
    for y in r.top..r.bottom {
        for x in r.left..r.right {
            let (column, row) = ((x - r.left) / 4, (y - r.top) / 4);
            // The first row and column are ink on every tag, so only the shape differs.
            if column == 0 || row == 0 || noise(tag as u64, (row * 32 + column) as usize) < 100 {
                let i = (y as usize * w + x as usize) * 3;
                f.pix[i..i + 3].fill(250);
            }
        }
    }
    f
}

/// Dates a saved crop, since files saved within one clock tick have no order.
fn date(path: &Path, seconds: u64) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

#[derive(Clone, Debug)]
enum Step {
    Teach {
        code: usize,
        tag: usize,
        size: usize,
    },
    /// Restart, after cutting the n-th saved crop in half.
    Restart(Option<usize>),
}

/// The store holds the last [`KEEP`] crops taught per code and frame size, in memory and on
/// disk, through up to 20 lessons and restarts. A damaged file loses its own crop only. A plate
/// whose tag was taught for both codes is ambiguous, so it reads as neither.
#[tear_pbt::test(runs = 150)]
fn the_store_holds_the_last_crops_taught() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("crop-store");
    let teach = gens::tuple((
        gens::usize_range(0..=1),
        gens::usize_range(0..=7),
        gens::usize_range(0..=1),
    ))
    .map(|(code, tag, size)| Step::Teach { code, tag, size });
    let restart = gens::option(gens::usize_range(0..=11)).map(Step::Restart);
    let step = gens::frequency([(4, teach), (1, restart)]);
    property(gens::vec(step, 1..=20), |_cx, steps| {
        let _ = fs::remove_dir_all(&dir);
        let mut store = Crops::open(Some(&dir)).unwrap();
        // The tags taught per code and size with their files, oldest first.
        let mut held: [[Vec<(usize, PathBuf)>; 2]; 2] = Default::default();
        for (n, step) in steps.into_iter().enumerate() {
            match step {
                Step::Teach { code, tag, size } => {
                    store
                        .learn(&drawn_tag(tag, size), [CODES[code], ""])
                        .unwrap();
                    let newest = fs::read_dir(&dir)
                        .unwrap()
                        .map(|e| e.unwrap().path())
                        .max_by_key(|path| path.metadata().unwrap().modified().unwrap())
                        .unwrap();
                    date(&newest, n as u64 + 1);
                    let crops = &mut held[code][size];
                    crops.push((tag, newest));
                    if crops.len() > KEEP {
                        crops.remove(0);
                    }
                }
                Step::Restart(damage) => {
                    let mut left = damage.unwrap_or(usize::MAX);
                    for crops in held.iter_mut().flatten() {
                        if left < crops.len() {
                            let (_, path) = crops.remove(left);
                            let bytes = fs::read(&path).unwrap();
                            fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
                            date(&path, 0);
                            break;
                        }
                        left -= crops.len();
                    }
                    store = Crops::open(Some(&dir)).unwrap();
                }
            }
            for (size, (_, h)) in SIZES.into_iter().enumerate() {
                let taught = |code: usize, tag| held[code][size].iter().any(|crop| crop.0 == tag);
                for tag in 0..8 {
                    let read = store.read(&drawn_tag(tag, size), &CODES.map(String::from));
                    let want = match [0, 1].map(|code| taught(code, tag)) {
                        [true, false] => CODES[0],
                        [false, true] => CODES[1],
                        _ => "",
                    };
                    prop_assert_eq!(&read.left, want, "tag {tag} at {h}: {read:?}");
                }
                for code in CODES {
                    let saved = fs::read_dir(&dir).into_iter().flatten().filter(|e| {
                        let name = e.as_ref().unwrap().file_name();
                        name.to_string_lossy().starts_with(&format!("{code}_{h}_"))
                    });
                    prop_assert!(saved.count() <= KEEP && store.count(code, h) <= KEEP);
                }
            }
        }
    })
    .check();
    let _ = fs::remove_dir_all(&dir);
}
