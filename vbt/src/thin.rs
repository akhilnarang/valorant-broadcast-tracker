//! Thins an H.264 transport stream to the pictures a 1 fps decode needs, without changing a
//! bit of its frames, and tells which one each frame shows.
//!
//! No picture refers to a non-reference picture, and none refers back past a keyframe. So
//! three things can go: the non-reference pictures that no frame shows, the pictures
//! between the last one shown before a keyframe and that keyframe, and every other stream. That
//! leaves 12 of 30 pictures a second to decode on the VCT channel, and at least three quarters of
//! them on channels without non-reference pictures. With low latency these are 9 of 30 and
//! about half ([`Thinner::anchor`]), and streams larger than 720p can be anchored on their own
//! ([`Thinner::anchor_large`]).
//!
//! Frames can still differ after a break in a stream that declares no frame rate, and from
//! missing bytes to the next keyframe.

use std::{io, mem};

use memchr::{memchr_iter, memmem};

const PACKET: usize = 188;
const HEADER: usize = 4;
const SYNC: u8 = 0x47;
/// How far to look for the first video packet.
const HEAD: usize = 1 << 19;
/// Cap on bytes held for one picture when access unit delimiters stop arriving.
const MAX_PICTURE: usize = 4 << 20;
/// Timestamp ticks per second.
pub const CLOCK: i64 = 90_000;
/// Timestamps are 33 bits wide and wrap.
const WRAP: i64 = 1 << 33;
/// A longer step between pictures is a break in the timestamps (skipped ads).
const MAX_STEP: i64 = 9 * CLOCK;
/// So is a longer step back.
const MIN_STEP: i64 = -CLOCK / 10;
/// A picture further than this from its decoding has a wrong PTS. It would be shown for longer than
/// a stream may stall.
const MAX_DELAY: i64 = 30 * CLOCK;
/// How long before the end of a frame's second an anchored keyframe is shown: half a picture at
/// 60 fps, so that the picture after it comes too late for the frame. A keyframe after the end
/// would leave the frame to the picture before it, for which the whole group is decoded.
const BEFORE_END: i64 = CLOCK / 120;
/// How many bytes of references to hold back: if a keyframe comes first, they are not needed. More are
/// decoded as they come: holding all of them back takes about 2 MB more at 720p, and the next frame
/// would wait for them.
const BATCH: usize = 1 << 16;
/// More than the bytes of a sequence parameter set, including custom scaling matrices.
const SET: usize = 512;
/// The blocks of a 720p picture.
const MOST_BLOCKS: u64 = 80 * 45;
/// The access unit delimiter that starts every H.264 picture in a transport stream.
const DELIMITER: [u8; 4] = [0, 0, 1, 9];

/// The PTS and DTS of a picture.
type Times = (i64, i64);

/// What a stream is.
#[derive(Default)]
enum Kind {
    #[default]
    Unknown,
    /// H.264 in a transport stream, in the packets with this PID.
    Video(u16),
    /// Anything else, which cannot be read.
    Other,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    /// Decode this picture. It is shown at this time, by a clock that shows the first picture at
    /// `CLOCK`.
    Picture(Vec<u8>, i64),
    /// Show the last picture of the next second, all of which was decoded. The first second goes up to
    /// `CLOCK + CLOCK / 2`.
    Frame,
}

/// A picture of the stream.
struct Picture {
    /// Its bytes until they are passed on.
    data: Option<Vec<u8>>,
    shown: i64,
    reference: bool,
}

/// Thins one stream, however its bytes are split.
#[derive(Default)]
pub struct Thinner {
    kind: Kind,
    /// Whether to move the pictures in time so that frames show the keyframes.
    ///
    /// A group is decoded from its keyframe up to the last picture that a frame shows. The time
    /// counts from the first picture and is rounded to the nearest second, so in groups of 2 s
    /// frames show the pictures at 0.5 and 1.5 s. Of an anchored stream they show those at 0 and
    /// 1 s, which takes a third less decoding. For that, all pictures after the first keyframe are
    /// moved by the same time. Later keyframes correct it by up to half a picture at 60 fps,
    /// which repeats and drops no frame: the groups of a 29.97 fps stream last 2.002 s and would
    /// otherwise move away from the picks. A keyframe further off changes nothing.
    ///
    /// This is for low-latency streams. In others a segment comes as a whole, and a score that
    /// changes in its last second would wait for the next one.
    pub anchor: bool,
    /// Whether to anchor streams whose pictures are larger than `MOST_BLOCKS` (above 720p). Live
    /// without low latency, a change is then seen 0.5 s later on average.
    pub anchor_large: bool,
    /// Bytes not read yet: the start of a packet, or all of them while the kind is unknown.
    input: Vec<u8>,
    /// Bytes of a video PES header that started in an earlier transport packet.
    pes_head: Vec<u8>,
    /// The times in the last PES packet that has any.
    latest: Times,
    /// The picture being read, and when it is shown by the frames' clock once a delimiter has
    /// started one.
    picture: Vec<u8>,
    shown: Option<i64>,
    /// When the previous picture was to be decoded: by the input's clock, and by the
    /// frames', which has no breaks and shows the first picture at one second.
    decoded: Option<(i64, i64)>,
    /// How much later that was than for the one before.
    step: i64,
    /// What the last sequence parameter set says.
    sequence: Sequence,
    /// Where the second of the next frame ends.
    end: i64,
    /// The pictures shown after that, and those not passed on: the next frame needs them,
    /// unless a keyframe comes first.
    pictures: Vec<Picture>,
    /// When the last keyframe is shown, and how long after the one before.
    keyframe: i64,
    interval: i64,
    steps: Vec<Step>,
}

impl Thinner {
    /// Reads the next bytes of the stream and returns what to do. It fails for anything but an H.264
    /// transport stream.
    pub fn push(&mut self, bytes: &[u8]) -> io::Result<Vec<Step>> {
        self.input.extend_from_slice(bytes);
        let mut input = mem::take(&mut self.input);
        if matches!(self.kind, Kind::Unknown) {
            self.kind = kind(&input);
        }
        let video = match self.kind {
            Kind::Unknown => {
                self.input = input;
                return Ok(Vec::new());
            }
            Kind::Video(pid) => pid,
            Kind::Other => return Err(io::Error::other("not an H.264 transport stream")),
        };
        let mut at = 0;
        while let Some(packet) = input.get(at..at + PACKET) {
            if packet[0] != SYNC {
                // Bytes are missing. Go on at the next one that could start a packet.
                at += 1;
                continue;
            }
            at += PACKET;
            if pid(packet) != video {
                continue;
            }
            let head;
            let mut data = payload(packet);
            if data.is_empty() {
                continue;
            }
            if packet[1] & 0x40 != 0 {
                self.pes_head.clear();
                if let Some((times, rest)) = pes(data) {
                    // Twitch gives every picture a PTS, so a missing one is not worked out.
                    self.latest = times.unwrap_or(self.latest);
                    data = rest;
                } else if pes_incomplete(data) {
                    self.pes_head.extend_from_slice(data);
                    continue;
                }
            } else if !self.pes_head.is_empty() {
                self.pes_head.extend_from_slice(data);
                if pes_incomplete(&self.pes_head) {
                    continue;
                }
                head = mem::take(&mut self.pes_head);
                if let Some((times, rest)) = pes(&head) {
                    self.latest = times.unwrap_or(self.latest);
                    data = rest;
                } else {
                    data = &head;
                }
            }
            // A PES packet can start with the end of the previous picture, so pictures are
            // split at their delimiters.
            let mut from = self.picture.len().saturating_sub(DELIMITER.len() - 1);
            self.picture.extend_from_slice(data);
            while let Some(start) = delimiter(&self.picture[from..]) {
                let next = self.picture.split_off(from + start);
                self.end_picture(false);
                self.picture = next;
                self.start_picture();
                from = 1;
            }
            if self.picture.len() > MAX_PICTURE {
                self.picture = self.picture[self.picture.len() - (DELIMITER.len() - 1)..].to_vec();
                self.shown = None;
            }
        }
        input.drain(..at);
        self.input = input;
        Ok(mem::take(&mut self.steps))
    }

    /// Returns what is left to do at the end of the stream. A second that is not over has no frame.
    pub fn finish(mut self) -> Vec<Step> {
        self.end_picture(true);
        if let Some(last) = self.pictures.iter().map(|picture| picture.shown).max() {
            self.pick(last + self.step);
        }
        self.steps
    }

    fn anchored(&self) -> bool {
        self.anchor || self.anchor_large && self.sequence.large
    }

    /// Times the next picture, and passes on the frames that it comes too late for.
    fn start_picture(&mut self) {
        let (pts, dts) = self.latest;
        // A wrong PTS can also be before the DTS.
        let delay = match step(dts, pts) {
            delay if delay.abs() <= MAX_DELAY => delay,
            _ => 0,
        };
        let clock = match self.decoded {
            None => {
                self.end = CLOCK + CLOCK / 2;
                CLOCK - delay.max(0)
            }
            Some((last, clock)) => match step(last, dts) {
                step @ MIN_STEP..=MAX_STEP => clock + step,
                // A break is closed with the length of one picture.
                _ => clock + self.sequence.duration.min(MAX_STEP),
            },
        };
        self.step = clock - self.decoded.map_or(clock, |(_, last)| last);
        self.decoded = Some((dts, clock));
        self.shown = Some(clock + delay);
        // No picture is shown before it is decoded.
        self.pick(clock);
    }

    /// Holds or drops the picture that was read.
    fn end_picture(&mut self, eof: bool) {
        let data = mem::take(&mut self.picture);
        let Some(shown) = self.shown else {
            return;
        };
        let mut keyframe = false;
        // Parameter sets are marked as references too, so a picture that carries them stays.
        let mut reference = false;
        let mut slice = false;
        let mut sequence = None;
        for start in memmem::find_iter(&data, &[0, 0, 1]) {
            let [header, unit @ ..] = &data[start + 3..] else {
                break;
            };
            reference |= header & 0x60 != 0;
            match header & 0x1f {
                kind @ (1 | 5) if !slice => {
                    keyframe = kind == 5;
                    slice = true;
                }
                7 => sequence = Some(Sequence::new(unit)),
                _ => {}
            }
        }

        if keyframe {
            // Every picture before it is shown before it.
            self.pick(shown);
            self.pictures.clear();
        }
        let was_anchored = self.anchored();
        if let Some(sequence) = sequence {
            self.sequence = sequence;
        }
        if keyframe {
            // An anchored keyframe at EOF has no later delimiter and may be cut mid-slice.
            if eof && was_anchored {
                return;
            }
            let first = self.keyframe == 0;
            self.interval = shown - self.keyframe;
            self.keyframe = shown;
            // This one stays, since the time counts from it when it is the first picture.
            let shift = self.end - BEFORE_END - shown;
            // The first keyframe brings the parameter set, which tells how large the pictures are.
            if self.anchored() && (first || shift.abs() < BEFORE_END) {
                self.keyframe += shift;
                self.decoded = self.decoded.map(|(last, clock)| (last, clock + shift));
            }
        }
        // The next frame needs the pictures before one that comes too late for it.
        if shown >= self.end {
            self.pass(self.pictures.len());
        }
        self.pictures.push(Picture {
            data: Some(data),
            shown,
            reference,
        });
        if let Some(last) = self.last() {
            let last = self.pictures[last].shown;
            self.pictures
                .retain(|picture| picture.reference || picture.shown >= last);
        }
        let mut held = 0;
        let mut references = true;
        for picture in &self.pictures {
            if let Some(data) = &picture.data {
                held += data.len();
                references &= picture.reference;
            }
        }
        let keyframe_first = self.keyframe + self.interval < self.end;
        if held >= BATCH && references && !keyframe_first {
            self.pass(self.pictures.len());
        }
    }

    /// The last picture shown in the next frame's second, which the frame shows.
    fn last(&self) -> Option<usize> {
        let shown = |at: &usize| self.pictures[*at].shown;
        (0..self.pictures.len())
            .filter(|at| (self.end - CLOCK..self.end).contains(&shown(at)))
            .max_by_key(shown)
    }

    /// Passes on what the frames up to a time need, once no more pictures are shown before it.
    fn pick(&mut self, time: i64) {
        while time >= self.end {
            if let Some(last) = self.last() {
                self.pass(last + 1);
            }
            self.steps.push(Step::Frame);
            self.pictures
                .retain(|picture| picture.shown >= self.end || picture.data.is_some());
            self.end += CLOCK;
        }
    }

    /// Passes on the first pictures.
    fn pass(&mut self, count: usize) {
        for picture in &mut self.pictures[..count] {
            if let Some(data) = picture.data.take() {
                self.steps.push(Step::Picture(data, picture.shown));
            }
        }
    }
}

/// Looks for the first H.264 video packet, which tells the codec. Of several video streams this
/// takes the first.
fn kind(input: &[u8]) -> Kind {
    let sync = if input.len() < PACKET {
        return Kind::Unknown;
    } else if input.len() < 2 * PACKET {
        if input[0] == SYNC {
            0
        } else {
            return Kind::Unknown;
        }
    } else if let Some(at) = (0..PACKET).find(|&at| input[at] == SYNC && input[at + PACKET] == SYNC)
    {
        at
    } else {
        return Kind::Other;
    };
    let mut probe: Option<(u16, Vec<u8>)> = None;
    let mut at = sync;
    while let Some(packet) = input.get(at..at + PACKET) {
        if packet[0] != SYNC {
            at += 1;
            continue;
        }
        at += PACKET;
        let data = payload(packet);
        if data.is_empty() {
            continue;
        }
        let p = pid(packet);
        if packet[1] & 0x40 != 0 {
            if let Some((times, es)) = pes(data) {
                if times.is_some() && delimiter(es).is_some() {
                    return Kind::Video(p);
                }
                if times.is_some() {
                    probe = Some((p, data.to_vec()));
                }
            } else if pes_incomplete(data) {
                probe = Some((p, data.to_vec()));
            }
        } else if let Some((video, buf)) = &mut probe
            && *video == p
            && buf.len() < 2 * PACKET
        {
            buf.extend_from_slice(data);
            if let Some((times, es)) = pes(buf)
                && times.is_some()
                && delimiter(es).is_some()
            {
                return Kind::Video(*video);
            }
        }
    }
    if input.len() < HEAD {
        Kind::Unknown
    } else {
        Kind::Other
    }
}

fn pid(packet: &[u8]) -> u16 {
    u16::from_be_bytes([packet[1] & 0x1f, packet[2]])
}

/// The bytes after a packet's header and adaptation field.
fn payload(packet: &[u8]) -> &[u8] {
    if packet[1] & 0x80 != 0 || packet[3] & 0x10 == 0 {
        return &[];
    }
    let adaptation = if packet[3] & 0x20 != 0 {
        1 + usize::from(packet[HEADER])
    } else {
        0
    };
    packet.get(HEADER + adaptation..).unwrap_or_default()
}

/// Whether `data` is the start of a video PES header that continues in a later packet.
fn pes_incomplete(data: &[u8]) -> bool {
    if data.len() < 4 {
        return [0, 0, 1].starts_with(data);
    }
    matches!(data[..4], [0, 0, 1, 0xe0..=0xef])
        && (data.len() < 9 || data.len() < 9 + usize::from(data[8]))
}

/// The times, if there are any, and the data of a payload that starts a video PES packet.
fn pes(payload: &[u8]) -> Option<(Option<Times>, &[u8])> {
    let [0, 0, 1, 0xe0..=0xef, _, _, _, flags, length, rest @ ..] = payload else {
        return None;
    };
    let ticks = |at: usize| {
        let bytes = rest.get(at..at + 5)?;
        let [a, b, c, d, e] = [0, 1, 2, 3, 4].map(|i| i64::from(bytes[i]));
        Some((a >> 1 & 7) << 30 | b << 22 | (c >> 1) << 15 | d << 7 | e >> 1)
    };
    let times = match flags >> 6 {
        3 => Some((ticks(0)?, ticks(5)?)),
        2 => Some((ticks(0)?, ticks(0)?)),
        _ => None,
    };
    Some((times, rest.get(usize::from(*length)..)?))
}

/// The time from one timestamp to another, across a wrap.
fn step(from: i64, to: i64) -> i64 {
    (to - from + WRAP / 2).rem_euclid(WRAP) - WRAP / 2
}

/// Where the next access unit delimiter starts.
fn delimiter(data: &[u8]) -> Option<usize> {
    memchr_iter(DELIMITER[3], data)
        .find(|end| data[..=*end].ends_with(&DELIMITER))
        .map(|end| end - 3)
}

/// What a sequence parameter set says.
#[derive(Default)]
struct Sequence {
    /// How long a picture lasts, or zero. It is used even when wrong: the VCT channel's 720p
    /// recordings declare 1000 pictures a second.
    duration: i64,
    /// Whether the pictures are larger than `MOST_BLOCKS`.
    large: bool,
}

impl Sequence {
    fn new(unit: &[u8]) -> Sequence {
        let mut sequence = Sequence::default();
        // What follows a part that is not read stays zero.
        let _ = sequence.read(&mut Bits::new(unit));
        sequence
    }

    fn read(&mut self, set: &mut Bits) -> Option<()> {
        let profile = set.read(8)?;
        set.read(16)?;
        set.golomb()?;
        // The high profiles describe their samples.
        if ![66, 77, 88].contains(&profile) {
            let chroma = set.golomb()?;
            if chroma == 3 {
                set.read(1)?;
            }
            set.skip(2)?;
            set.read(1)?;
            if set.flag()? {
                for i in 0..if chroma == 3 { 12 } else { 8 } {
                    if set.flag()? {
                        let (mut last, mut next) = (8i64, 8i64);
                        for _ in 0..if i < 6 { 16 } else { 64 } {
                            if next != 0 {
                                next = last.checked_add(set.signed()?)?.rem_euclid(256);
                            }
                            if next != 0 {
                                last = next;
                            }
                        }
                    }
                }
            }
        }
        // How pictures are numbered and refer to each other.
        set.golomb()?;
        match set.golomb()? {
            0 => set.skip(1)?,
            1 => {
                set.read(1)?;
                set.skip(2)?;
                let cycle = set.golomb()?;
                set.skip(cycle)?;
            }
            _ => {}
        }
        set.skip(1)?;
        set.read(1)?;
        // The size, fields and cropping.
        self.large = (set.up_to(1023)? + 1) * (set.up_to(1023)? + 1) > MOST_BLOCKS;
        if !set.flag()? {
            set.read(1)?;
        }
        set.read(1)?;
        if set.flag()? {
            set.skip(4)?;
        }
        // The usability information: aspect ratio, overscan, colours, chroma position, timing.
        if !set.flag()? {
            return None;
        }
        if set.flag()? && set.read(8)? == 255 {
            set.read(32)?;
        }
        if set.flag()? {
            set.read(1)?;
        }
        if set.flag()? {
            set.read(4)?;
            if set.flag()? {
                set.read(24)?;
            }
        }
        if set.flag()? {
            set.skip(2)?;
        }
        if !set.flag()? {
            return None;
        }
        // A picture is two fields of one tick each.
        let ticks = 2 * CLOCK as u64 * set.read(32)?;
        self.duration = ticks.checked_div(set.read(32)?)?.try_into().ok()?;
        Some(())
    }
}

/// Reads a parameter set bit by bit.
struct Bits {
    bytes: Vec<u8>,
    at: usize,
}

impl Bits {
    /// The encoder puts a 3 after every two zero bytes where they could look like a start
    /// code. It is not part of the data.
    fn new(unit: &[u8]) -> Bits {
        let mut bytes = Vec::new();
        let mut zeros = 0;
        for byte in unit.iter().take(SET) {
            if zeros == 2 && *byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if *byte == 0 { zeros + 1 } else { 0 };
            bytes.push(*byte);
        }
        Bits { bytes, at: 0 }
    }

    fn read(&mut self, count: u32) -> Option<u64> {
        (0..count).try_fold(0, |value, _| {
            let bit = self.bytes.get(self.at / 8)? >> (7 - self.at % 8) & 1;
            self.at += 1;
            Some(value << 1 | u64::from(bit))
        })
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.read(1)? == 1)
    }

    /// Reads a number in the Exp-Golomb code: as many zeros as bits follow its leading one.
    fn golomb(&mut self) -> Option<u64> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
        }
        Some((1u64.checked_shl(zeros)? | self.read(zeros)?) - 1)
    }

    /// Reads a signed Exp-Golomb number.
    fn signed(&mut self) -> Option<i64> {
        let code = self.golomb()?;
        let value = i64::try_from(code.div_ceil(2)).ok()?;
        Some(if code % 2 == 1 { value } else { -value })
    }

    /// Reads a number that can only be so large in a valid stream.
    fn up_to(&mut self, most: u64) -> Option<u64> {
        self.golomb().filter(|number| *number <= most)
    }

    fn skip(&mut self, numbers: u64) -> Option<()> {
        for _ in 0..numbers {
            self.golomb()?;
        }
        Some(())
    }
}

#[cfg(test)]
mod props;
