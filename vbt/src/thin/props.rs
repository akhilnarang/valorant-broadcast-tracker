//! Properties of the thinner over generated streams. They can be decoded: every picture sets
//! one block and repeats the others, so a frame shows whether the references before it were there.

use tear_pbt::prelude::*;

use vbt_decode::Decoder;

use super::{
    BEFORE_END, CLOCK, DELIMITER, HEAD, PACKET, SYNC, Sequence, Step, Thinner, Times, WRAP,
};
use crate::stream::{ROWS, Video};
use crate::tracker::{FRAME_BYTES, FRAME_WIDTH};

/// Blocks in a picture, and bytes in a block. Pictures that say they are above 720p have no more.
const BLOCKS: usize = 6;
const BLOCK: usize = 384;
/// The bytes of a packet after its header.
const PAYLOAD: usize = PACKET - 4;
/// The tables of a program that has one H.264 stream, on PID 0x100.
const PAT: [u8; 21] = [
    SYNC, 0x40, 0x00, 0x10, 0x00, 0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xf0,
    0x00, 0x2a, 0xb1, 0x04, 0xb2,
];
const PMT: [u8; 26] = [
    SYNC, 0x50, 0x00, 0x10, 0x00, 0x02, 0xb0, 0x12, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0,
    0x00, 0x1b, 0xe1, 0x00, 0xf0, 0x00, 0x15, 0xbd, 0x4d, 0x56,
];

#[derive(Clone, Debug)]
struct Picture {
    keyframe: bool,
    reference: bool,
    times: Times,
    data: Vec<u8>,
}

/// A keyframe and the pictures up to the next, given as the number of non-reference pictures after
/// each other reference.
#[derive(Clone, Debug, Arbitrary)]
enum Group {
    Any(#[arbitrary(with = gens::vec(gens::u8_range(0..=2), 0..=20))] Vec<u8>),
    /// About 2 s, as broadcasts have them, with the same number after every reference.
    #[arbitrary(weight = 3)]
    TwoSeconds(#[arbitrary(with = gens::u8_range(0..=1))] u8),
}

#[derive(Clone, Debug, Arbitrary)]
struct Stream {
    /// Ticks from one picture to the next, which the parameter set declares.
    #[arbitrary(with = gens::constant_from([3_000, 1_500, 3_003, 10_000, 30_000]))]
    step: i64,
    #[arbitrary(with = gens::vec(Group::arbitrary(), 1..=4))]
    groups: Vec<Group>,
    /// How much later the last group comes, as after segments that are missing.
    #[arbitrary(with = gens::one_of([gens::constant(0), gens::i64_range(0..=8 * CLOCK)]))]
    pause: i64,
    /// How many pictures are missing at the start.
    #[arbitrary(with = gens::one_of([gens::constant(0), gens::usize_range(0..=6)]))]
    cut: usize,
    /// How many bytes to add to keyframes and to other references.
    #[arbitrary(with = gens::constant_from([(0, 0), (3_000, 3_000), (70_000, 0)]))]
    filler: (usize, usize),
    /// Above 720p.
    #[arbitrary(with = gens::bool_with_prob(0.25))]
    large: bool,
    /// Whether non-reference pictures are shown before the reference they come after.
    reordered: bool,
    /// Whether the first of two pictures shown before a reference is a reference too, as in a
    /// B-pyramid.
    pyramid: bool,
    /// Whether the parameter set says how far pictures are reordered. If not, a
    /// decoder can only guess it.
    declared: bool,
    /// Whether the parameter set says that no pictures are reordered (order type 2). At most one
    /// non-reference picture comes after a reference then.
    #[arbitrary(with = gens::bool_with_prob(0.2))]
    in_order: bool,
    /// Whether recovery points take the place of the keyframes. Without keyframes the decoder showed
    /// only the pictures at the recovery points.
    #[arbitrary(with = gens::bool_with_prob(0.2))]
    recovery: bool,
}

impl Stream {
    fn pictures(&self) -> Vec<Picture> {
        let delay = i64::from(self.reordered && !self.in_order);
        let mut pictures = Vec::new();
        for (group, others) in self.groups.iter().enumerate() {
            let others = match others {
                Group::Any(others) => others.clone(),
                Group::TwoSeconds(others) => {
                    let rest = ((2 * CLOCK + self.step / 2) / self.step - 1) as usize;
                    let each = 1 + usize::from(*others);
                    [vec![*others; rest / each], vec![0; rest % each]].concat()
                }
            };
            // The place in the order of showing, and whether it is a reference.
            let mut order = vec![(0, true)];
            for others in others {
                let others = i64::from(if self.in_order { others.min(1) } else { others });
                let place = order.len() as i64;
                order.push((place + delay * others, true));
                order.extend(
                    (1..=others).map(|at| (place + at - delay, self.pyramid && at < others)),
                );
            }
            let start = pictures.len() as i64;
            let mut number = 0;
            for (place, reference) in order {
                let at = pictures.len();
                let intra = place == 0;
                let keyframe = intra && !self.recovery;
                let order = if self.in_order {
                    String::new()
                } else {
                    format!("{:05b}", 2 * place % 32)
                };
                let (header, filler, set, bits) = if intra {
                    // Grey blocks before the last.
                    let (header, number, marking) = if keyframe {
                        (0x65, golomb(group % 2), "00")
                    } else {
                        (0x41, String::new(), "0")
                    };
                    let bits = format!(
                        "0001000 1 0000 {number} {order} {marking} 1010 {}",
                        "00100111".repeat(BLOCKS - 1)
                    );
                    (header, self.filler.0, BLOCKS - 1, bits + "000011010")
                } else {
                    let (header, filler, marking) = if reference {
                        (0x41, self.filler.1, "000")
                    } else {
                        (1, 0, "00")
                    };
                    let set = at % BLOCKS;
                    let bits = format!(
                        "00110 1 {:04b} {order} {marking} 1010 {} 000011111",
                        number % 16,
                        golomb(set)
                    );
                    (header, filler, set, bits)
                };
                let mut data = [&DELIMITER[..], &[0xf0]].concat();
                if intra {
                    data.extend(self.parameter_sets(delay as usize));
                    if !keyframe {
                        data.extend(unit(6, &[6, 1, 0xc4, 0x80]));
                    }
                }
                if filler > 0 {
                    data.extend(unit(12, &[&vec![0xff; filler][..], &[0x80]].concat()));
                }
                let mut slice = pack(&format!("1 {bits}"));
                slice.extend([16 + (at >> 7) as u8, 16 + (at & 0x7f) as u8].repeat(BLOCK / 2));
                slice.extend(match BLOCKS - 1 - set {
                    0 => pack("1"),
                    rest => pack(&(golomb(rest) + "1")),
                });
                data.extend(unit(header, &slice));
                number += usize::from(reference);
                let last = group > 0 && group + 1 == self.groups.len();
                let from = 10 * CLOCK + if last { self.pause } else { 0 };
                let times = [start + place + delay, at as i64].map(|at| from + self.step * at);
                pictures.push(Picture {
                    keyframe,
                    reference,
                    times: times.into(),
                    data,
                });
            }
        }
        pictures.drain(..self.cut.min(pictures.len() - 1));
        pictures
    }

    /// A sequence and a picture parameter set.
    fn parameter_sets(&self, delay: usize) -> Vec<u8> {
        let order = if self.in_order { "011" } else { "1 010" };
        let (width, height) = if self.large { (80, 46) } else { (3, 2) };
        let reordering = if self.declared {
            format!("11 1 1 0001010 0001010 {} 010", golomb(delay))
        } else {
            "0".to_string()
        };
        let sequence = format!(
            "01001101 00000000 00101000 1 1 {order} 010 0 {} {} 110 \
            10000 1 {:032b} {:032b} 1000 {reordering} 1",
            golomb(width - 1),
            golomb(height - 1),
            self.step,
            2 * CLOCK
        );
        [
            unit(0x67, &pack(&sequence)),
            unit(0x68, &[0xce, 0x3c, 0x80]),
        ]
        .concat()
    }
}

/// The bytes of these bits. Zeros fill up the last one.
fn pack(bits: &str) -> Vec<u8> {
    let bits: Vec<u8> = bits.bytes().filter(|bit| *bit != b' ').collect();
    bits.chunks(8)
        .map(|byte| {
            (0..)
                .zip(byte)
                .fold(0, |all, (at, bit)| all | (bit - b'0') << (7 - at))
        })
        .collect()
}

/// A number in the Exp-Golomb code.
fn golomb(value: usize) -> String {
    format!("{:01$b}", value + 1, 2 * (value + 1).ilog2() as usize + 1)
}

/// Puts a start code before a unit, and a 3 where its bytes could look like one.
fn unit(header: u8, data: &[u8]) -> Vec<u8> {
    let mut unit = vec![0, 0, 1, header];
    for byte in data {
        if unit.ends_with(&[0, 0]) && *byte <= 3 {
            unit.push(3);
        }
        unit.push(*byte);
    }
    unit
}

/// Puts pictures into transport packets, the first of each with up to `first` bytes. The last
/// `tail` bytes of a picture come with the next one, and `noise` before the packets it numbers.
fn mux(pictures: &[Picture], first: usize, tail: usize, noise: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let packet = |start, data: &[u8]| {
        let mut packet = vec![SYNC, start, 0, 0x10];
        if data.len() < PAYLOAD {
            packet[3] = 0x30;
            packet.extend([(PAYLOAD - 1 - data.len()) as u8, 0]);
            packet.resize(PACKET - data.len(), 0xff);
        }
        packet.extend(data);
        packet
    };
    let ticks = |kind, ticks: i64| {
        let ticks = ticks.rem_euclid(WRAP);
        let (high, middle, low) = (ticks >> 30, ticks >> 15 & 0x7fff, ticks & 0x7fff);
        pack(&format!(
            "{kind:04b} {high:03b} 1 {middle:015b} 1 {low:015b} 1"
        ))
    };
    let mut packets = Vec::new();
    let mut carried: &[u8] = &[];
    for (at, picture) in pictures.iter().enumerate() {
        let (pts, dts) = picture.times;
        let mut pes = vec![0, 0, 1, 0xe0, 0, 0, 0x80];
        if pts == dts {
            pes.extend([&[0x80, 5], &ticks(2, pts)[..]].concat());
        } else {
            pes.extend([&[0xc0, 10], &ticks(3, pts)[..], &ticks(1, dts)].concat());
        }
        pes.extend(carried);
        let tail = if at + 1 < pictures.len() { tail } else { 0 };
        let data;
        (data, carried) = picture.data.split_at(picture.data.len() - tail);
        pes.extend(data);
        let (start, rest) = pes.split_at(first);
        packets.push(packet(0x41, start));
        packets.extend(rest.chunks(PAYLOAD).map(|data| packet(1, data)));
    }
    let mut stream = [padded(&PAT), padded(&PMT)].concat();
    for (at, packet) in packets.iter().enumerate() {
        for (_, noise) in noise.iter().filter(|noise| noise.0 % packets.len() == at) {
            stream.extend(noise);
        }
        stream.extend(packet);
    }
    stream
}

fn plain(pictures: &[Picture]) -> Vec<u8> {
    mux(pictures, PAYLOAD, 0, &[])
}

fn padded(packet: &[u8]) -> Vec<u8> {
    let mut packet = packet.to_vec();
    packet.resize(PACKET, 0xff);
    packet
}

/// Thins a stream in up to 500 pieces of these sizes, which repeat, and its rest.
fn thin(stream: &[u8], sizes: &[usize], (anchor, anchor_large): (bool, bool)) -> Vec<Step> {
    let mut thinner = Thinner {
        anchor,
        anchor_large,
        ..Thinner::default()
    };
    let mut output = Vec::new();
    let mut rest = stream;
    for size in sizes.iter().cycle().take(500).chain([&stream.len()]) {
        let (piece, later) = rest.split_at(rest.len().min(*size));
        match thinner.push(piece) {
            Ok(steps) => output.extend(steps),
            Err(_) => return output,
        }
        rest = later;
    }
    output.extend(thinner.finish());
    output
}

fn sizes() -> Gen<Vec<usize>> {
    gens::vec(
        gens::one_of([gens::usize_range(1..=400), gens::usize_range(1..=70_000)]),
        1..=3,
    )
}

fn anchors() -> Gen<(bool, bool)> {
    gens::tuple((gens::bool(), gens::bool()))
}

/// A parameter set with a scaling matrix and one for fields must still tell how long a picture lasts:
/// a break in the timestamps is closed with that.
#[test]
fn rare_parameter_sets_tell_the_rate() {
    const SCALING: [u8; 21] = [
        100, 0, 31, 0xad, 0x84, 0x40, 0x74, 0x02, 0x80, 0x2d, 0xd0, 0x80, 0, 0, 3, 0, 0x80, 0, 0,
        9, 0x40,
    ];
    const INTERLACED: [u8; 19] = [
        100, 0, 31, 0xac, 0xe8, 0x05, 0x00, 0x5a, 0x50, 0x80, 0, 0, 3, 0, 0x80, 0, 0, 9, 0x40,
    ];
    for unit in [&SCALING[..], &INTERLACED] {
        assert_eq!(Sequence::new(unit).duration, 10_000);
    }
}

/// How the pictures are packed and the bytes are split must not change the output. Nor must other
/// streams, tables, packets that are empty or flagged as damaged, and bytes between packets. Some
/// recordings start with more than 64 KB of audio.
#[tear_pbt::test]
fn only_the_pictures_change_the_output() {
    let audio = padded(&[
        SYNC, 0x41, 1, 0x10, 0, 0, 1, 0xc0, 0, 0, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1,
    ]);
    let noise = gens::constant_from([
        padded(&[SYNC, 0x1f, 0xff, 0x10]),
        audio.clone(),
        padded(&[SYNC, 0xc1, 0, 0x10]),
        padded(&[SYNC, 1, 0, 0x20, 183, 0]),
        padded(&PAT),
        padded(&PMT),
        vec![0xa5],
        vec![0xa5; 100],
    ]);
    let packing = gens::tuple((
        gens::one_of([gens::constant(PAYLOAD), gens::usize_range(1..=40)]),
        gens::constant_from([0, 1, 2, 3, 100]),
        gens::vec(gens::tuple((gens::usize_range(0..=60), noise)), 0..=5),
        gens::constant_from([0, 600]),
    ));
    property(
        (Stream::arbitrary(), packing, sizes(), anchors()),
        move |_, (stream, (first, tail, noise, lead), sizes, anchors)| {
            let pictures = stream.pictures();
            let input = [audio.repeat(lead), mux(&pictures, first, tail, &noise)].concat();
            let output = thin(&input, &sizes, anchors);
            prop_assert!(output == thin(&plain(&pictures), &[], anchors));
        },
    )
    .check();
}

/// Bytes that are missing, wrong or too many must not stop the thinner. What it does must be the
/// same however the bytes are split. A stream that is not an H.264 transport stream must be refused:
/// the thinner finds no pictures in it, so it would otherwise count as a stall only after 30 s.
#[tear_pbt::test(runs = 300)]
fn damage_does_not_stop_it() {
    assert!(Thinner::default().push(&[0; 2 * PACKET]).is_err());
    let byte = gens::one_of([
        gens::constant_from([0, 1, 3, 9, SYNC, 0x65, 0xe0, 0xff]),
        gens::u8_range(0..=255),
    ]);
    let damage = gens::tuple((
        // Every other time near the start of a packet.
        gens::one_of([
            gens::tuple((gens::usize_range(0..=300), gens::usize_range(0..=12)))
                .map(|(packet, at)| packet * PACKET + at),
            gens::usize_range(0..=HEAD / 2),
        ]),
        // Wrong bytes, or others in place of missing ones.
        gens::one_of([
            gens::vec(byte.clone(), 1..=2).map(|bytes| (bytes.len(), bytes)),
            gens::tuple((
                gens::constant_from([0, 1, PACKET, 10 * PACKET, HEAD]),
                gens::vec(byte, 0..=24),
            )),
        ]),
    ));
    property(
        (
            Stream::arbitrary(),
            gens::vec(damage, 1..=12),
            sizes(),
            anchors(),
        ),
        |_, (stream, damages, sizes, anchors)| {
            let mut input = plain(&stream.pictures());
            // A longer stream without video is refused once `HEAD` bytes are there, and how it is
            // split can decide whether video after them is seen.
            input.truncate(HEAD / 2);
            for (at, (missing, bytes)) in damages {
                let at = at % (input.len() + 1);
                input.splice(at..input.len().min(at + missing), bytes);
            }
            prop_assert!(thin(&input, &[], anchors) == thin(&input, &sizes, anchors));
        },
    )
    .check();
}

/// The output's clock has no breaks: timestamps that start elsewhere, wrap, or jump forward by 9 s
/// or more or back by a second or more, as where ads were skipped, must give the same output.
#[tear_pbt::test]
fn timestamps_that_wrap_or_jump_change_nothing() {
    // Every other time so that they wrap within the stream, which starts at 10 s.
    let wrap = WRAP - 10 * CLOCK;
    let by = gens::one_of([
        gens::i64_range(wrap - 8 * CLOCK..=wrap),
        gens::i64_range(0..=WRAP),
    ]);
    let jump = gens::tuple((
        gens::usize_range(0..=500),
        gens::i64_range(9 * CLOCK..=WRAP - CLOCK),
    ));
    property(
        (Stream::arbitrary(), by, jump, anchors()),
        |_, (stream, by, (at, jump), anchors)| {
            // A stream has to say how long a picture is before the jump.
            let pictures = Stream {
                cut: 0,
                pause: 0,
                ..stream
            }
            .pictures();
            let mut moved = pictures.clone();
            let at = at % moved.len();
            for (i, picture) in moved.iter_mut().enumerate() {
                let by = if i < at { by } else { by + jump };
                picture.times = (picture.times.0 + by, picture.times.1 + by);
            }
            prop_assert!(
                thin(&plain(&pictures), &[], anchors) == thin(&plain(&moved), &[], anchors)
            );
        },
    )
    .check();
}

/// A picture must not come more than 9 s after the one before, though in the input each comes
/// 13 hours later and the stream declares that length. A break in the timestamps is closed with the
/// declared length: with one of 272 years, 2.6 KB of stream kept the thinner busy for 7 s, since it
/// goes through every second.
#[tear_pbt::test]
fn a_break_ends_within_seconds() {
    property(Stream::arbitrary(), |_, stream| {
        let stream = Stream {
            step: WRAP / 2 - 1,
            groups: vec![Group::Any(vec![0, 0])],
            ..stream
        };
        let steps = thin(&plain(&stream.pictures()), &[], (false, false));
        let frames = steps.iter().filter(|step| **step == Step::Frame).count();
        prop_assert!(frames <= 9 * stream.pictures().len(), "{frames} frames");
    })
    .check();
}

/// Thins the pictures. Finds when they are shown, `None` for those that were dropped, and the picture
/// that each frame shows. A picture must be whole, in order, and have its references before it.
fn passed(pictures: &[Picture], anchors: (bool, bool)) -> (Vec<Option<i64>>, Vec<usize>) {
    let mut passed = vec![None; pictures.len()];
    let mut frames = Vec::new();
    let mut next = 0;
    for step in thin(&plain(pictures), &[], anchors) {
        let Step::Picture(data, shown) = step else {
            let over =
                |at: &usize| passed[*at].is_some_and(|at| second(at) <= frames.len() as i64 + 1);
            frames.push((0..next).filter(over).max_by_key(|at| passed[*at]).unwrap());
            continue;
        };
        let found = (next..pictures.len()).find(|at| pictures[*at].data == data);
        prop_assert!(
            found.is_some(),
            "{next} or a later one is not whole or not in order"
        );
        next = found.unwrap() + 1;
        passed[next - 1] = Some(shown);
        let group = pictures[..next]
            .iter()
            .rposition(|picture| picture.keyframe)
            .unwrap_or(0);
        for at in (group..next).filter(|at| pictures[*at].reference) {
            prop_assert!(
                passed[at].is_some(),
                "{} came without its reference {at}",
                next - 1
            );
        }
    }
    (passed, frames)
}

/// The second that a time is rounded to. The first frame is that of second 1.
fn second(shown: i64) -> i64 {
    (shown + CLOCK / 2) / CLOCK
}

/// A frame must show the last picture of its second, or the one before where a second has none. None
/// of the other non-reference pictures may be decoded. The first picture must be shown at one second,
/// and the others as long after it as in the input.
#[tear_pbt::test(runs = 300)]
fn every_frame_shows_the_last_picture_of_its_second() {
    property(Stream::arbitrary(), |_, stream| {
        let pictures = stream.pictures();
        let (passed, frames) = passed(&pictures, (false, false));
        let shown: Vec<_> = pictures
            .iter()
            .map(|picture| picture.times.0 + CLOCK - pictures[0].times.0)
            .collect();
        for (at, times) in passed.iter().enumerate() {
            prop_assert!(times.is_none_or(|time| time == shown[at]), "time of {at}");
        }
        for (at, pick) in frames.iter().enumerate() {
            let over = (0..pictures.len()).filter(|other| second(shown[*other]) <= at as i64 + 1);
            prop_assert_eq!(Some(*pick), over.max_by_key(|at| shown[*at]), "frame {at}");
        }
        // The last picture lasts as long as the one before.
        let length = match &pictures[..] {
            [.., before, last] => last.times.1 - before.times.1,
            _ => 0,
        };
        let end = shown.iter().max().unwrap() + length;
        prop_assert_eq!(frames.len() as i64, second(end) - 1);
        if stream.cut == 0 {
            for at in (0..pictures.len()).filter(|at| passed[*at].is_some()) {
                let group = |pick| !pictures[at + 1..=pick].iter().any(|later| later.keyframe);
                let needed = if pictures[at].reference {
                    // More than `BATCH` bytes are passed on before it is known.
                    stream.filler != (0, 0)
                        || stream.pyramid
                        || frames.iter().any(|pick| *pick >= at && group(*pick))
                } else {
                    frames.contains(&at)
                };
                prop_assert!(needed, "{at} is not needed");
            }
        }
    })
    .check();
}

/// Anchoring must move all pictures after the first keyframe by the same time, which later
/// keyframes correct by less than half a picture at 60 fps. In groups of 2 s every later keyframe
/// must then be the last picture of its second, which the frame shows: that is a third less decoding
/// than with the picture half a second later.
#[tear_pbt::test]
fn anchored_keyframes_are_picked() {
    property(Stream::arbitrary(), |_, stream| {
        let stream = Stream { pause: 0, ..stream };
        let pictures = stream.pictures();
        let (passed, _) = passed(&pictures, (!stream.large, stream.large));
        let broadcast = (stream.groups.iter()).all(|group| matches!(group, Group::TwoSeconds(_)));
        // How many keyframes there were, and how far the last picture was moved.
        let mut last = (0, 0);
        for (at, times) in passed.iter().enumerate() {
            let keyframes: Vec<_> = pictures[..at]
                .iter()
                .filter(|picture| picture.keyframe)
                .collect();
            // The last picture can be cut, so it can be dropped.
            let picked = broadcast
                && !keyframes.is_empty()
                && pictures[at].keyframe
                && at + 1 < pictures.len();
            let Some(shown) = *times else {
                prop_assert!(!picked, "keyframe {at} was dropped");
                continue;
            };
            prop_assert!(
                keyframes.is_empty() || !pictures[at].keyframe || at + 1 < pictures.len(),
                "keyframe {at} can be cut"
            );
            prop_assert!(
                !picked || second(shown) < second(shown + stream.step),
                "keyframe {at} at {shown}"
            );
            let moved = shown - CLOCK - (pictures[at].times.0 - pictures[0].times.0);
            let count = keyframes.len() as i64;
            if count == 0 || last.0 > 0 {
                prop_assert!(
                    (moved - last.1).abs() <= (count - last.0) * (BEFORE_END - 1),
                    "{at} moved by {moved} after {last:?}"
                );
            }
            last = (count, moved);
            if let Some(keyframe) = keyframes.last()
                && broadcast
            {
                // Each correction undoes the drift of groups that last 2.002 s.
                let end = shown - (pictures[at].times.0 - keyframe.times.0) + BEFORE_END;
                prop_assert_eq!((end + CLOCK / 2) % CLOCK, 0, "{at} is shown at {shown}");
            }
        }
    })
    .check();
}

/// The frames must be those of a decode of the whole stream, bit for bit, and each must come as soon
/// as the first picture of the next second has begun. Every frame, and so every score, came a second
/// late from a stream that shows its pictures in the order they come and does not say so.
#[tear_pbt::test(runs = 300)]
fn the_frames_are_those_of_the_whole_stream() {
    property(
        (Stream::arbitrary(), anchors(), gens::bool_with_prob(0.05)),
        |_, (stream, anchors, twice)| {
            let stream = Stream {
                cut: 0,
                large: false,
                ..stream
            };
            let pictures = stream.pictures();
            let mut decoder = Decoder::new().unwrap();
            // libavcodec takes a keyframe that comes twice in one unit for two pictures, as it does the
            // slices of a damaged unit. One stayed in the decoder, and every later unit returned the
            // picture before its own. It logs each such unit, so only some streams have them.
            let whole: Vec<_> = pictures
                .iter()
                .map(|picture| {
                    let copies = 1 + usize::from(twice && picture.keyframe);
                    decoder.decode(&picture.data.repeat(copies)).unwrap()
                })
                .collect();
            let (_, picks) = passed(&pictures, anchors);
            let clock = CLOCK + pictures[pictures.len() - 1].times.1 - pictures[0].times.0;
            let due = second(clock) - 1;
            let mut video = Video::new().unwrap();
            (video.thinner.anchor, video.thinner.anchor_large) = anchors;
            video.push(&plain(&pictures)).unwrap();
            let mut wanted = vec![0; FRAME_BYTES];
            let mut frames = 0;
            let mut ended = false;
            loop {
                let Some(frame) = video.frame().unwrap() else {
                    if ended {
                        break;
                    }
                    prop_assert!(
                        frames as i64 >= due,
                        "{frames} of {due} frames came in time"
                    );
                    video.finish();
                    ended = true;
                    continue;
                };
                for rows in ROWS {
                    decoder
                        .scale(&whole[picks[frames]], &mut wanted, FRAME_WIDTH, rows)
                        .unwrap();
                }
                prop_assert!(frame.pix == wanted, "frame {frames} differs");
                frames += 1;
            }
            prop_assert_eq!(frames, picks.len());
        },
    )
    // A reference that came after its second was over was shown in the next frame that had no
    // picture, so that frame went back in time.
    .example((
        Stream {
            step: 30_000,
            groups: vec![Group::Any(vec![0, 2]), Group::Any(vec![])],
            pause: 87_000,
            cut: 0,
            filler: (0, 0),
            large: false,
            reordered: true,
            pyramid: true,
            declared: false,
            in_order: false,
            recovery: true,
        },
        (false, false),
        false,
    ))
    .check();
}
