//! The score-plate classifier plus the `CURRENT:` map-strip and pause phrase readers.

use std::collections::BTreeMap;
use std::ops::{AddAssign, Mul, RangeInclusive};

use serde::Deserialize;

use crate::Error;
use crate::frame::Frame;
use crate::plates::{PlateReader, autocontrast};
use crate::templates::deviation;

/// The minimum correlation for finding the word CURRENT: on the strip.
pub const ANCHOR_THRESHOLD: f64 = 0.75;
/// The gap between the `CURRENT:` template and the map name that follows it.
pub const NAME_GAP: i64 = 2;
/// The minimum correlation for accepting a map-name match.
///
/// Raising it does not stop a misread: a Haven strip scored 0.58 to 0.72 on Abyss, as true
/// Abyss strips did. Every new map needs its own template.
pub const MAP_THRESHOLD: f64 = 0.55;
/// How far the best map name must beat the runner-up. It is what separates Summit from
/// Sunset, whose worst true gap is 0.09.
pub const MAP_MARGIN: f64 = 0.05;
/// The minimum correlation for reading a pause overlay's header phrase.
///
/// 79 pause frames scored 0.726 or more, and 2,973 other frames 0.583 at most. Another
/// production's header scores about 0.75.
pub const PAUSE_THRESHOLD: f64 = 0.60;
/// How far the best phrase must beat the runner-up.
pub const PAUSE_MARGIN: f64 = 0.05;
/// The luma above which a pause header's pixels are taken to be text. Fixed, not Otsu, so
/// that the phrase keeps its shape under another production's gamma.
pub const PAUSE_MASK_LEVEL: i64 = 150;

#[derive(Deserialize)]
struct StripAsset {
    current: Vec<Vec<f64>>,
    maps: BTreeMap<String, Vec<Vec<f64>>>,
}

#[derive(Deserialize)]
struct PauseAsset {
    #[serde(default)]
    phrases: Vec<PausePhrase>,
}

/// One pause overlay phrase. `text` is the whole phrase the template draws; a template
/// for "TECH PAUSE - GEAR" carries its reason, so a bare "TECH PAUSE" leaves `reason`
/// empty. `region` is `""` for the lower-third header or `"card"` for the full-screen
/// break card's title line.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PausePhrase {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub rows: Vec<Vec<f64>>,
    #[serde(skip)]
    template: Template,
}

/// One frame's read of a pause overlay phrase.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PauseRead {
    pub kind: String,
    pub reason: String,
    pub score: f64,
}

/// Where `CURRENT:` was found on a strip, and how well it correlated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Anchor {
    pub score: f64,
    pub x: i64,
    pub y: i64,
}

struct MapTemplate {
    name: String,
    rows: Vec<Vec<f64>>,
    template: Template,
}

/// Holds the plate classifier and the strip templates.
pub struct Recognizer {
    plate: PlateReader,
    current: Vec<Vec<f64>>,
    current_template: Template,
    maps: Vec<MapTemplate>,
    pauses: Vec<PausePhrase>,
}

impl Recognizer {
    /// Loads the embedded model, strip templates and pause phrases.
    pub fn new() -> Result<Recognizer, Error> {
        let plate = PlateReader::new()?;
        let strip: StripAsset = serde_json::from_slice(crate::STRIP_TEMPLATES_BYTES)?;
        let mut maps: Vec<MapTemplate> = strip
            .maps
            .into_iter()
            .map(|(name, tmpl)| {
                let rows = trim_separator(tmpl);
                Ok(MapTemplate {
                    name,
                    template: Template::new(&rows, u32::MAX / 255)?,
                    rows,
                })
            })
            .collect::<Result<_, Error>>()?;
        maps.sort_by(|a, b| a.name.cmp(&b.name));
        let pause_asset: PauseAsset = serde_json::from_slice(crate::PAUSE_TEMPLATES_BYTES)?;
        let pauses = pause_asset
            .phrases
            .into_iter()
            .map(|mut phrase| {
                phrase.template = Template::new(&phrase.rows, u16::MAX.into())?;
                Ok(phrase)
            })
            .collect::<Result<_, Error>>()?;
        Ok(Recognizer {
            plate,
            current_template: Template::new(&strip.current, u32::MAX / 255)?,
            current: strip.current,
            maps,
            pauses,
        })
    }

    /// Reads a plate crop: one or two digits at softmax >= 0.90, or `None`.
    pub fn score(&self, crop: &Frame) -> Option<i32> {
        self.plate.score(crop).value.map(|v| v as i32)
    }

    /// The `CURRENT:` template rows, for tests that build synthetic strips.
    #[doc(hidden)]
    pub fn current_rows(&self) -> &[Vec<f64>] {
        &self.current
    }

    /// One map template's rows, for tests that build synthetic strips.
    #[doc(hidden)]
    pub fn map_rows(&self, name: &str) -> Option<&[Vec<f64>]> {
        self.maps
            .iter()
            .find(|m| m.name == name)
            .map(|m| m.rows.as_slice())
    }

    /// Reads the map name following `CURRENT:` on the strip, or `""` when it finds none.
    pub fn map(&self, strip: &Frame) -> String {
        let Some((gray, x, y)) = self.gray_anchor(strip) else {
            return String::new();
        };
        let x0 = self.name_x(x);
        let mut best_name = String::new();
        let mut best_score = -2.0f64;
        let mut second_score = -2.0f64;
        for t in &self.maps {
            let (s, _, _) = best_shift::<u32>(&gray, x0 - 3..=x0 + 6, y..=y, &t.template);
            if s > best_score {
                second_score = best_score;
                best_score = s;
                best_name = t.name.clone();
            } else if s > second_score {
                second_score = s;
            }
        }
        if best_score < MAP_THRESHOLD || best_score - second_score < MAP_MARGIN {
            return String::new();
        }
        best_name
    }

    /// Reads a pause overlay's phrase: the best match above the threshold and past the
    /// runner-up margin, as the map reader requires. `score` is the best correlation
    /// seen even when nothing matched.
    pub fn pause(&self, header: &Frame, card: &Frame) -> (PauseRead, bool) {
        let mut best = -2.0f64;
        let mut second = -2.0f64;
        let mut best_phrase = None;
        let mut scored = false;
        let masks =
            [header, card].map(|crop| Image::new(crop.bright_mask(PAUSE_MASK_LEVEL), crop.w, 255));
        for phrase in &self.pauses {
            if phrase.rows.is_empty() || phrase.rows[0].is_empty() {
                continue;
            }
            let mask = &masks[usize::from(phrase.region == "card")];
            if mask.w == 0 || mask.h == 0 {
                continue;
            }
            let (score, _, _) = best_shift::<u16>(mask, 0..=mask.w, 0..=mask.h, &phrase.template);
            scored = true;
            if score > best {
                second = best;
                best = score;
                best_phrase = Some(phrase);
            } else if score > second {
                second = score;
            }
        }
        if !scored {
            return (PauseRead::default(), false);
        }
        let Some(phrase) =
            best_phrase.filter(|_| best >= PAUSE_THRESHOLD && best - second >= PAUSE_MARGIN)
        else {
            return (
                PauseRead {
                    kind: String::new(),
                    reason: String::new(),
                    score: best,
                },
                false,
            );
        };
        (
            PauseRead {
                kind: phrase.kind.clone(),
                reason: phrase.reason.clone(),
                score: best,
            },
            true,
        )
    }

    /// The strip's best `CURRENT:` correlation and where it was found, whether or not it
    /// clears [`ANCHOR_THRESHOLD`]. The plate and template readers only run past the
    /// threshold; the model-backed strip name reader uses a lower-confidence anchor when
    /// the name itself still separates decisively.
    pub fn anchor(&self, strip: &Frame) -> Anchor {
        self.locate(strip).1
    }

    /// The x where the map name starts: [`NAME_GAP`] px after the `CURRENT:` anchor.
    pub fn name_x(&self, anchor_x: i64) -> i64 {
        anchor_x + self.current_template.w + NAME_GAP
    }

    /// The strip's autocontrasted luma and the best `CURRENT:` shift, without a threshold.
    fn locate(&self, strip: &Frame) -> (Image, Anchor) {
        let gray = Image::new(autocontrast(&strip.gray()), strip.w, 1);
        if self.current_template.w == 0 {
            return (
                gray,
                Anchor {
                    score: -2.0,
                    x: -1,
                    y: -1,
                },
            );
        }
        let (score, x, y) = best_shift::<u32>(&gray, 0..=gray.w, 0..=3, &self.current_template);
        (gray, Anchor { score, x, y })
    }

    /// The strip's autocontrasted luma and the anchor position of `CURRENT:`.
    fn gray_anchor(&self, strip: &Frame) -> Option<(Image, i64, i64)> {
        let (gray, anchor) = self.locate(strip);
        if anchor.score >= ANCHOR_THRESHOLD {
            Some((gray, anchor.x, anchor.y))
        } else {
            None
        }
    }
}

/// A template as [`best_shift`] slides it. Its values are doubled: a median over an even
/// number of frames can end in .5, and doubling keeps every value an exact integer.
#[derive(Debug, Clone, Default)]
struct Template {
    w: i64,
    h: i64,
    /// Per row, the column and doubled value of each non-zero pixel.
    rows: Vec<Vec<(usize, u16)>>,
    /// The sum of the doubled values.
    sum: i64,
    /// The doubled values' distance from their mean.
    norm: f64,
}

impl Template {
    /// Refuses a template [`best_shift`] cannot score exactly: a value that is not a whole
    /// or half gray level, or a sum of the doubled values over `most`.
    fn new(rows: &[Vec<f64>], most: u32) -> Result<Template, Error> {
        let w = rows.first().map_or(0, Vec::len);
        if rows.is_empty() || w == 0 || rows.iter().any(|row| row.len() != w) {
            return Err(Error::Model(
                "a template must be non-empty and rectangular".into(),
            ));
        }
        let sum = (rows.iter().flatten().sum::<f64>() * 2.0) as i64;
        if rows
            .iter()
            .flatten()
            .any(|v| !(0.0..=255.0).contains(v) || (v * 2.0).fract() != 0.0)
            || sum > i64::from(most)
        {
            return Err(Error::Model(
                "a template's values are not multiples of 0.5, or are too large to score".into(),
            ));
        }
        let rows: Vec<Vec<(usize, u16)>> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| (v * 2.0) as u16)
                    .enumerate()
                    .filter(|(_, v)| *v != 0)
                    .collect()
            })
            .collect();
        Ok(Template {
            w: w as i64,
            h: rows.len() as i64,
            sum,
            norm: deviation(
                sum,
                rows.iter().flatten().map(|(_, v)| (*v as i64).pow(2)).sum(),
                (w * rows.len()) as i64,
            ) + 2e-6,
            rows,
        })
    }
}

/// Cuts a map template at the separator its fixed-width capture picked up after the
/// name, and at the low-contrast background beyond it. With the separator left in, no name
/// on a plain ticker clears the margin.
pub(crate) fn trim_separator(tmpl: Vec<Vec<f64>>) -> Vec<Vec<f64>> {
    if tmpl.is_empty() || tmpl[0].is_empty() {
        return tmpl;
    }
    let width = tmpl[0].len();
    let mean = tmpl.iter().flat_map(|row| row.iter()).sum::<f64>() / (tmpl.len() * width) as f64;
    let mut contrast = vec![0f64; width];
    for row in &tmpl {
        for (x, v) in row.iter().enumerate() {
            let c = (v - mean).abs();
            if c > contrast[x] {
                contrast[x] = c;
            }
        }
    }
    let peak = contrast.iter().copied().fold(0f64, f64::max);
    const LOW_CUT: f64 = 0.55;
    const MIN_RUN: usize = 3;
    let mut cut = width;
    let mut x = width / 2;
    while x < width {
        if contrast[x] >= LOW_CUT * peak {
            x += 1;
            continue;
        }
        let start = x;
        while x < width && contrast[x] < LOW_CUT * peak {
            x += 1;
        }
        if x - start >= MIN_RUN {
            cut = start;
        }
    }
    // A map name is dozens of pixels wide; anything shorter means the rule caught a gap
    // inside a name, and the template is better left whole.
    if cut == width || cut < 20 {
        return tmpl;
    }
    tmpl.into_iter().map(|row| row[..cut].to_vec()).collect()
}

/// A gray image as [`best_shift`] searches it.
struct Image {
    w: i64,
    h: i64,
    /// The gray levels in multiples of `unit`: 255 for a mask of zeros and ones, so that
    /// sums over it fit 16 bits.
    pixels: Vec<u8>,
    unit: i64,
    /// The [`integral`] images of the gray levels and, for non-binary images, of their squares.
    sums: Vec<i64>,
    squares: Vec<i64>,
}

impl Image {
    fn new(pixels: Vec<u8>, w: usize, unit: i64) -> Image {
        // For a 0/1 mask, every pixel's squared value is `value * unit`, so `sums` suffices.
        let squares = if pixels.iter().all(|&v| v <= 1) {
            Vec::new()
        } else {
            integral(&pixels, w, |v| (v * unit).pow(2))
        };
        Image {
            w: w as i64,
            h: pixels.len().checked_div(w).unwrap_or(0) as i64,
            sums: integral(&pixels, w, |v| v * unit),
            squares,
            pixels,
            unit,
        }
    }
}

/// Slides a template over the positions `xs` and `ys` of the image and returns the best
/// correlation and where it was found. Positions where the template does not fit are
/// skipped.
///
/// The sums a correlation needs are exact integers, so the window's own sums come from
/// [`integral`] images, and each template pixel is added to a whole row of positions at
/// once. `S` has to hold the template's sum times the largest pixel.
fn best_shift<S>(
    image: &Image,
    xs: RangeInclusive<i64>,
    ys: RangeInclusive<i64>,
    template: &Template,
) -> (f64, i64, i64)
where
    S: Copy + Default + AddAssign + Mul<Output = S> + From<u8> + From<u16> + Into<i64>,
{
    let (tw, th) = (template.w, template.h);
    let (x0, y0) = (*xs.start().max(&0), *ys.start().max(&0));
    let x1 = *xs.end().min(&(image.w - tw));
    let y1 = *ys.end().min(&(image.h - th));
    let mut best = (-2.0f64, -1i64, -1i64);
    if tw == 0 || x1 < x0 || y1 < y0 {
        return best;
    }
    let rect = |table: &[i64], rx0: i64, ry0: i64, rx1: i64, ry1: i64| {
        let at = |x: i64, y: i64| table[(y * (image.w + 1) + x) as usize];
        at(rx1, ry1) - at(rx0, ry1) - at(rx1, ry0) + at(rx0, ry0)
    };
    if rect(&image.sums, x0, y0, x1 + tw, y1 + th) == 0 {
        return (0.0, x0, y0);
    }
    let n = tw * th;
    let mut products = vec![S::default(); (x1 - x0 + 1) as usize];
    for y in y0..=y1 {
        if rect(&image.sums, x0, y, x1 + tw, y + th) == 0 {
            if 0.0 > best.0 {
                best = (0.0, x0, y);
            }
            continue;
        }
        products.fill(S::default());
        for (dy, (row, pixels)) in image
            .pixels
            .chunks_exact(image.w as usize)
            .skip(y as usize)
            .zip(&template.rows)
            .enumerate()
        {
            if pixels.is_empty()
                || rect(&image.sums, x0, y + dy as i64, x1 + tw, y + dy as i64 + 1) == 0
            {
                continue;
            }
            for &(dx, t) in pixels {
                let t = S::from(t);
                for (product, &v) in products.iter_mut().zip(&row[x0 as usize + dx..]) {
                    *product += t * S::from(v);
                }
            }
        }
        for (x, &product) in (x0..).zip(&products) {
            let sum = rect(&image.sums, x, y, x + tw, y + th);
            if sum == 0 {
                if 0.0 > best.0 {
                    best = (0.0, x, y);
                }
                continue;
            }
            let product: i64 = product.into() * image.unit;
            let score = (n * product - sum * template.sum) as f64
                / n as f64
                / ((deviation(
                    sum,
                    if image.squares.is_empty() {
                        sum * image.unit
                    } else {
                        rect(&image.squares, x, y, x + tw, y + th)
                    },
                    n,
                ) + 255e-6)
                    * template.norm);
            if score > best.0 {
                best = (score, x, y);
            }
        }
    }
    best
}

/// The integral image of `value` over the gray image: entry `(x, y)` of its rows of
/// `w + 1` is the sum over the pixels above and left of `(x, y)`.
fn integral(gray: &[u8], w: usize, value: impl Fn(i64) -> i64) -> Vec<i64> {
    let mut out = Vec::with_capacity((gray.len() / w.max(1) + 1) * (w + 1));
    out.resize(w + 1, 0);
    for row in gray.chunks_exact(w.max(1)) {
        let above = out.len() - w;
        let mut sum = 0;
        out.push(0);
        for (x, &v) in row.iter().enumerate() {
            sum += value(v as i64);
            out.push(out[above + x] + sum);
        }
    }
    out
}

#[cfg(test)]
mod tests;
