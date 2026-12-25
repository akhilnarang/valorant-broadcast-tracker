//! Thins an H.264 transport stream to the pictures a 1 fps decode needs, without changing a
//! bit of its frames.
//!
//! No picture refers to a non-reference picture, and none refers back past a keyframe. So
//! three things can go: the non-reference pictures `fps=1` does not pick, the pictures
//! between the last pick before a keyframe and that keyframe, and every other stream. ffmpeg
//! then decodes 12 of 30 pictures a second on the VCT channel, and at least three quarters of
//! them on channels without non-reference pictures. With low latency these are 9 of 30 and
//! about half ([`Thinner::anchor`]), and streams larger than 720p can be anchored on their own
//! ([`Thinner::anchor_large`]).
//!
//! ffmpeg lets go of a pick only when it has later pictures. It gets small ones made here, so
//! that it need not decode real ones for that or wait for them.
//!
//! Frames can still differ after a break in a stream that declares no frame rate, and from
//! missing bytes to the next keyframe. A stream cut inside a picture can give one more.

use std::mem;

use memchr::{memchr_iter, memmem};

const PACKET: usize = 188;
const HEADER: usize = 4;
const SYNC: u8 = 0x47;
/// How far to look for the first video packet.
const HEAD: usize = 1 << 19;
/// Cap on bytes held for one picture when access unit delimiters stop arriving.
const MAX_PICTURE: usize = 4 << 20;
/// Timestamp ticks per second.
const CLOCK: i64 = 90_000;
/// Timestamps are 33 bits wide and wrap.
const WRAP: i64 = 1 << 33;
/// A longer step between pictures is a break in the timestamps (skipped ads). ffmpeg would
/// close one of over 10 s by itself, which moves its picks, and the pictures dropped before a
/// step add up to 1 s to it.
const MAX_STEP: i64 = 9 * CLOCK;
/// So is a longer step back.
const MIN_STEP: i64 = -CLOCK / 10;
/// A picture further than this from its decoding has a wrong PTS. ffmpeg would repeat a frame
/// for longer than a stream may stall.
const MAX_DELAY: i64 = 30 * CLOCK;
/// How many stills to add after a pick. ffmpeg lets go of a picture when it has four more;
/// without them it would wait for the next ones it is given, up to a second.
const AFTER: i64 = 4;
/// The same for a stream that shows its pictures in the order they come.
const AFTER_IN_ORDER: i64 = 2;
/// How long before the end of a frame's second an anchored keyframe is shown: half a picture at
/// 60 fps, so that the picture after it comes too late for the frame. A keyframe after the end
/// would leave the frame to the picture before it, for which ffmpeg decodes the whole group.
const BEFORE_END: i64 = CLOCK / 120;
/// How much to hold back for one write to ffmpeg, which it would otherwise wake up for with
/// every picture of a low-latency stream.
const BATCH: usize = 1 << 16;
/// More than the bytes of a sequence parameter set, including custom scaling matrices.
const SET: usize = 512;
/// Stills are made for pictures of up to this many blocks, the size of 720p. ffmpeg keeps each
/// as a whole picture, and at 1080p they save it next to nothing.
const MOST_BLOCKS: u64 = 80 * 45;
/// The picture parameter set of the stills. Encoders count theirs from 0.
const STILL: u64 = 255;
/// The access unit delimiter that starts every H.264 picture in a transport stream.
const DELIMITER: [u8; 4] = [0, 0, 1, 9];
/// The tables of a program that has one H.264 stream, on PID 0x100.
const PAT: [u8; 21] = [
    SYNC, 0x40, 0x00, 0x10, 0x00, 0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xf0,
    0x00, 0x2a, 0xb1, 0x04, 0xb2,
];
const PMT: [u8; 26] = [
    SYNC, 0x50, 0x00, 0x10, 0x00, 0x02, 0xb0, 0x12, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0,
    0x00, 0x1b, 0xe1, 0x00, 0xf0, 0x00, 0x15, 0xbd, 0x4d, 0x56,
];

/// The PTS and DTS of a picture.
type Times = (i64, i64);

/// What a stream is.
#[derive(Default)]
enum Kind {
    #[default]
    Unknown,
    /// H.264 in a transport stream, in the packets with this PID.
    Video(u16),
    /// Anything else, which passes unchanged.
    Other,
}

/// A picture of the stream.
struct Picture {
    /// Its bytes until they are passed on.
    data: Option<Vec<u8>>,
    shown: i64,
    decoded: i64,
    reference: bool,
    /// The number that the picture after it has, and its place in the order of showing.
    number: u64,
    order: u64,
}

/// Thins one stream, however its bytes are split.
#[derive(Default)]
pub struct Thinner {
    kind: Kind,
    /// Whether to move the pictures in time so that ffmpeg picks the keyframes.
    ///
    /// ffmpeg decodes from a keyframe up to the last pick before the next one. It counts the
    /// time from the first picture and rounds it to the nearest second, so in groups of 2 s it
    /// picks the pictures at 0.5 and 1.5 s. An anchored stream has it pick those at 0 and 1 s,
    /// which takes a third less decoding. For that, all pictures after the first keyframe are
    /// moved by the same time. Later keyframes correct it by up to half a picture at 60 fps,
    /// which repeats and drops no frame: the groups of a 29.97 fps stream last 2.002 s and would
    /// otherwise move away from the picks. A keyframe further off changes nothing.
    ///
    /// This is for low-latency streams. In others a segment comes as a whole, and a score that
    /// changes in its last second would wait for the next one.
    pub anchor: bool,
    /// Whether to anchor streams whose pictures are larger than `MOST_BLOCKS` (above 720p, where
    /// no stills are made). Live without low latency, a change is then seen 0.5 s later on
    /// average.
    pub anchor_large: bool,
    /// Bytes not read yet: the start of a packet, or all of them while the kind is unknown.
    input: Vec<u8>,
    /// Bytes of a video PES header that started in an earlier transport packet.
    pes_head: Vec<u8>,
    /// The times in the last PES packet that has any.
    latest: Times,
    /// The picture being read, and its times by the output's clock once a delimiter has
    /// started one.
    picture: Vec<u8>,
    times: Option<Times>,
    /// When the previous picture was to be decoded: by the input's clock, and by the
    /// output's, which has no breaks and shows the first picture at one second.
    decoded: Option<(i64, i64)>,
    /// Whether pictures are shown in another order than they are decoded in.
    reordered: bool,
    /// What the last sequence parameter set says.
    sequence: Sequence,
    /// Where the pictures end that the next frame can be picked from.
    end: i64,
    /// The pictures shown after that, and those not passed on: the next pick needs them,
    /// unless a keyframe comes first.
    pictures: Vec<Picture>,
    /// When the last keyframe is shown, and how long after the one before.
    keyframe: i64,
    interval: i64,
    /// How many pictures still to pass on at once, to push out a pick without stills.
    after: i64,
    /// When the last picture passed on is decoded, and the number of the one after it.
    passed: (i64, u64),
    /// Whether the last picture written is too long for its PES packet to tell its length.
    long: bool,
    output: Vec<u8>,
    /// Packets passed on, which their continuity counters go by.
    packets: usize,
}

impl Thinner {
    /// Reads the next bytes of the stream and returns the ones to decode.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.input.extend_from_slice(bytes);
        let mut input = mem::take(&mut self.input);
        if matches!(self.kind, Kind::Unknown) {
            self.kind = kind(&input);
            if matches!(self.kind, Kind::Video(_)) {
                for table in [&PAT[..], &PMT] {
                    self.output.extend_from_slice(table);
                    self.output
                        .resize(self.output.len().next_multiple_of(PACKET), 0xff);
                }
            }
        }
        let video = match self.kind {
            Kind::Unknown => {
                self.input = input;
                return Vec::new();
            }
            Kind::Video(pid) => pid,
            Kind::Other => return input,
        };
        let mut at = 0;
        while let Some(packet) = input.get(at..at + PACKET) {
            if packet[0] != SYNC {
                // Bytes are missing. ffmpeg, too, goes on at the next one that could start a
                // packet.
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
                    // Twitch gives every picture a PTS, so a missing one is not worked out as
                    // ffmpeg would.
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
                self.times = None;
            }
        }
        input.drain(..at);
        self.input = input;
        mem::take(&mut self.output)
    }

    /// How many frames ffmpeg can make of what was returned so far, or 0 unless the stream's
    /// parameter set says pictures are larger than `MOST_BLOCKS`.
    pub fn frames(&self) -> i64 {
        if !self.sequence.large {
            return 0;
        }
        (self.end / CLOCK - 1 - i64::from(self.after > 0 || self.long)).max(0)
    }

    /// Returns what is left to decode at the end of the stream.
    pub fn finish(mut self) -> Vec<u8> {
        if matches!(self.kind, Kind::Unknown) {
            return self.input;
        }
        self.end_picture(true);
        self.pass(self.pictures.len());
        self.output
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
        self.reordered |= delay > 0;
        let clock = match self.decoded {
            None => {
                self.end = CLOCK + CLOCK / 2;
                (CLOCK - delay.max(0)).max(0)
            }
            Some((last, clock)) => match step(last, dts) {
                step @ MIN_STEP..=MAX_STEP => (clock + step).max(0),
                // ffmpeg, too, closes a break with the length of one picture.
                _ => clock + self.sequence.duration,
            },
        };
        let shown = (clock + delay).max(0);
        self.decoded = Some((dts, clock));
        self.times = Some((shown, clock));
        // No picture is shown before it is decoded.
        self.pick(clock);
    }

    /// Holds or drops the picture that was read.
    fn end_picture(&mut self, eof: bool) {
        let data = mem::take(&mut self.picture);
        let Some((shown, decoded)) = self.times else {
            return;
        };
        let mut keyframe = false;
        // Parameter sets are marked as references too, so a picture that carries them stays.
        let mut reference = false;
        let mut slice = None;
        let mut sequence = None;
        for start in memmem::find_iter(&data, &[0, 0, 1]) {
            let [header, unit @ ..] = &data[start + 3..] else {
                break;
            };
            reference |= header & 0x60 != 0;
            match header & 0x1f {
                1 | 5 if slice.is_none() => {
                    keyframe = header & 0x1f == 5;
                    slice = sequence
                        .as_ref()
                        .unwrap_or(&self.sequence)
                        .slice(*header, unit);
                }
                7 => sequence = Some(Sequence::new(unit)),
                _ => {}
            }
        }
        let (number, order) = slice.unwrap_or_default();

        if keyframe {
            // Every picture before it is shown before it.
            self.pick(shown);
            self.pictures.clear();
        }
        let was_anchored = self.anchored();
        // The stills for that pick are made with the parameter set before.
        if let Some(sequence) = sequence {
            self.sequence = sequence;
        }
        if keyframe {
            // An anchored keyframe at EOF has no later delimiter and may be cut mid-slice.
            if eof && self.packets > 0 && was_anchored {
                return;
            }
            let first = self.keyframe == 0;
            self.interval = shown - self.keyframe;
            self.keyframe = shown;
            // This one stays, since ffmpeg counts from it when it is the first picture.
            let shift = self.end - BEFORE_END - shown;
            // The first keyframe brings the parameter set, which tells whether there are stills.
            if self.anchored() && (first || shift.abs() < BEFORE_END) {
                self.keyframe += shift;
                self.decoded = self
                    .decoded
                    .map(|(last, clock)| (last, (clock + shift).max(0)));
            }
        }
        // The next frame needs the pictures before one that comes too late for it.
        if shown >= self.end {
            self.pass(self.pictures.len());
        }
        self.pictures.push(Picture {
            data: Some(data),
            shown,
            decoded,
            reference,
            number,
            order,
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
        // ffmpeg counts the time from the first picture.
        if self.packets == 0 || self.after > 0 || held >= BATCH && references && !keyframe_first {
            self.pass(self.pictures.len());
        }
    }

    /// The last picture shown in the next frame's second. `fps=1` rounds to the nearest second,
    /// so that is the one it picks.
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
                self.push_out(self.pictures[last].order);
            }
            self.pictures
                .retain(|picture| picture.shown >= self.end || picture.data.is_some());
            self.end += CLOCK;
        }
    }

    /// Passes on the first pictures.
    fn pass(&mut self, count: usize) {
        for at in 0..count {
            let picture = &mut self.pictures[at];
            if let Some(data) = picture.data.take() {
                let (shown, decoded) = (picture.shown, picture.decoded);
                self.passed = (decoded, picture.number);
                self.after -= 1;
                self.write(&data, shown, decoded);
            }
        }
    }

    /// Makes ffmpeg let go of a pick at once with stills: small pictures that repeat the one
    /// before, are shown right after the pick and are not referred to. The next real picture
    /// takes their place before a frame could show them. A stream without stills has its next
    /// pictures passed on for that.
    fn push_out(&mut self, order: u64) {
        let next = self.end..self.end + CLOCK;
        let mut after = if self.reordered {
            AFTER
        } else {
            AFTER_IN_ORDER
        };
        let mut replaced = self.times.is_some_and(|(shown, _)| next.contains(&shown));
        for picture in &self.pictures {
            replaced |= next.contains(&picture.shown);
            if picture.shown >= self.end && picture.data.is_none() {
                after -= 1;
            }
        }
        if self.sequence.blocks == 0 {
            self.after = after;
            return;
        }
        if !replaced {
            return;
        }
        // ffmpeg ends a picture of unknown length at the next one, which it then holds back.
        if self.anchor && self.long {
            after += 1;
        }
        let (decoded, number) = self.passed;
        for shown in self.end..self.end + after {
            let still = self.sequence.still(number, order + 1);
            // ffmpeg goes over to decoding times when more of the others fail to rise.
            self.write(&still, shown, decoded);
        }
    }

    /// Writes a picture as one PES packet.
    fn write(&mut self, picture: &[u8], pts: i64, dts: i64) {
        // With its length known, ffmpeg does not wait for the next picture to end this one.
        let length = u16::try_from(picture.len() + 13).unwrap_or(0).to_be_bytes();
        self.long = length == [0, 0];
        let mut pes = vec![0, 0, 1, 0xe0, length[0], length[1], 0x84, 0xc0, 10];
        pes.extend(ticks(3, pts));
        pes.extend(ticks(1, dts));
        pes.extend_from_slice(picture);
        for (i, chunk) in pes.chunks(PACKET - HEADER).enumerate() {
            let stuffing = PACKET - HEADER - chunk.len();
            self.output.extend([
                SYNC,
                if i == 0 { 0x41 } else { 0x01 },
                0,
                if stuffing > 0 { 0x30 } else { 0x10 } | self.packets as u8 & 0x0f,
            ]);
            self.packets += 1;
            if stuffing > 0 {
                self.output.push(stuffing as u8 - 1);
            }
            if stuffing > 1 {
                self.output.push(0);
                self.output.resize(self.output.len() + stuffing - 2, 0xff);
            }
            self.output.extend_from_slice(chunk);
        }
    }
}

/// Looks for the first H.264 video packet, which tells the codec. Of several video streams this
/// takes the first, and ffmpeg would take the largest.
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

/// A timestamp as a PES header holds it: 3, 15 and 15 bits with a marker bit after each.
fn ticks(kind: u8, ticks: i64) -> [u8; 5] {
    let ticks = ticks.max(0);
    [
        kind << 4 | (ticks >> 29) as u8 & 0x0e | 1,
        (ticks >> 22) as u8,
        (ticks >> 14) as u8 | 1,
        (ticks >> 7) as u8,
        (ticks << 1) as u8 | 1,
    ]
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
    /// How long a picture lasts, or zero. It is used even when wrong, as ffmpeg does: the VCT
    /// channel's 720p recordings declare 1000 pictures a second.
    duration: i64,
    id: u64,
    /// How many bits a picture's number and its place in the order of showing have.
    number: u32,
    order: u32,
    /// How many blocks a still repeats, or zero where stills are not made: the pictures can
    /// be fields, their order is told in a rare way, or they are too large.
    blocks: u64,
    /// Whether the pictures are larger than `MOST_BLOCKS`.
    large: bool,
    /// Whether ffmpeg has the parameter set of the stills.
    told: bool,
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
        self.id = set.up_to(31)?;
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
        self.number = set.up_to(12)? as u32 + 4;
        let order = set.golomb()?;
        match order {
            0 => self.order = set.up_to(12)? as u32 + 4,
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
        let blocks = (set.up_to(1023)? + 1) * (set.up_to(1023)? + 1);
        self.large = blocks > MOST_BLOCKS;
        if !set.flag()? {
            set.read(1)?;
        } else if order != 1 && !self.large {
            self.blocks = blocks;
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

    /// Reads a slice's header: the number of the picture after it, and its place in the order.
    /// An encoder can also restart the numbers without a keyframe (memory management control
    /// operation 5), which this does not look for. A still right after that has a wrong
    /// number, and frames can differ until the next keyframe.
    fn slice(&self, header: u8, unit: &[u8]) -> Option<(u64, u64)> {
        let mut slice = Bits::new(unit);
        slice.skip(3)?;
        let number = slice.read(self.number)? + u64::from(header & 0x60 != 0);
        if header & 0x1f == 5 {
            slice.skip(1)?;
        }
        Some((number, slice.read(self.order)?))
    }

    /// Makes a picture that skips all its blocks, so it repeats the last reference picture.
    fn still(&mut self, number: u64, order: u64) -> Vec<u8> {
        let golomb = |value: u64| (value + 1, 2 * (value + 1).ilog2() + 1);
        let mut still = [&DELIMITER[..], &[0xf0]].concat();
        if !mem::replace(&mut self.told, true) {
            let set = [
                golomb(STILL),
                golomb(self.id),
                // No arithmetic coding, but the switch of the loop filter.
                (0b00_1110_0011_1100, 14),
            ];
            unit(&mut still, 0x68, &set);
        }
        let slice = [
            // The first block, and a slice of blocks predicted from one picture.
            (0b11, 2),
            golomb(STILL),
            (number % (1 << self.number), self.number),
            (order % (1 << self.order), self.order),
            // No changes to the references or the quantizer, and no loop filter.
            (0b00_1010, 6),
            golomb(self.blocks),
        ];
        unit(&mut still, 0x01, &slice);
        still
    }
}

/// Writes a parameter set or slice from its fields, given as numbers and their bits.
fn unit(picture: &mut Vec<u8>, header: u8, fields: &[(u64, u32)]) {
    let (mut bits, mut length) = (0u128, 0);
    for (value, count) in fields.iter().chain(&[(1, 1)]) {
        bits = bits << count | u128::from(*value);
        length += count;
    }
    picture.extend([0, 0, 1, header]);
    let start = picture.len();
    for byte in &(bits << (128 - length)).to_be_bytes()[..length.div_ceil(8) as usize] {
        if picture[start..].ends_with(&[0, 0]) && *byte <= 3 {
            picture.push(3);
        }
        picture.push(*byte);
    }
}

/// Reads a parameter set or a slice header bit by bit.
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
