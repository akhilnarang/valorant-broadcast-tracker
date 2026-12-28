//! Digit templates: the class-list glyphs with their one-pixel wraps and 8% scalings,
//! and the template score reader.

use std::collections::BTreeMap;
use std::path::Path;

use crate::Error;
use crate::frame::{Frame, rgba_luma};
use crate::plates::{canvas, segment};
use crate::regions::{GLYPH_HEIGHT, GLYPH_WIDTH};

/// A score read by template matching.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Read {
    /// `-1` when no score was read.
    pub value: i32,
    pub confidence: f64,
}

impl Default for Read {
    fn default() -> Self {
        Read {
            value: -1,
            confidence: 0.0,
        }
    }
}

/// How far to shift a canvas down and right, wrapped around: not at all, then by one pixel.
/// Each shift has its reverse here too.
const SHIFTS: [(i64, i64); 7] = [(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, 1)];

/// Holds every digit template with the digit it shows.
#[derive(Debug, Clone, Default)]
pub struct Templates {
    templates: Vec<Template>,
}

#[derive(Debug, Clone)]
struct Template {
    digit: u8,
    base: Canvas,
    scaled: [Canvas; 2],
}

/// A template or glyph canvas, with the parts of a correlation that depend on it alone.
#[derive(Debug, Clone)]
struct Canvas {
    pixels: Vec<u8>,
    sum: i64,
    /// The length of the 0-1 pixel vector after subtracting its mean.
    norm: f64,
}

impl Canvas {
    fn new(pixels: Vec<u8>) -> Canvas {
        let sum = pixels.iter().map(|v| *v as i64).sum();
        Canvas {
            sum,
            norm: deviation(sum, dot(&pixels, &pixels), pixels.len() as i64) / 255.0 + 1e-6,
            pixels,
        }
    }

    /// The correlation of two canvases, from the exact sum of their pixel products.
    fn correlate(&self, other: &Canvas) -> f64 {
        let n = self.pixels.len() as i64;
        (n * dot(&self.pixels, &other.pixels) - self.sum * other.sum) as f64
            / (n * 255 * 255) as f64
            / (self.norm * other.norm)
    }
}

struct GlyphEntry {
    name: String,
    digit: u8,
    data: Vec<u8>,
}

impl Templates {
    /// Loads the glyphs compiled into the binary, so nothing depends on the working directory.
    pub fn load_embedded() -> Result<Templates, Error> {
        let mut entries = Vec::with_capacity(crate::GLYPHS.len());
        for (name, digit, data) in crate::GLYPHS {
            entries.push(GlyphEntry {
                name: (*name).to_string(),
                digit: *digit,
                data: data.to_vec(),
            });
        }
        build_templates(entries)
    }

    /// Loads `glyphs/<digit>/*.png` from a directory, with one-pixel shifts and 8% scalings.
    pub fn load_dir(dir: &Path) -> Result<Templates, Error> {
        let mut found: Vec<GlyphEntry> = Vec::new();
        let entries =
            std::fs::read_dir(dir).map_err(|e| Error::Assets(format!("{}: {e}", dir.display())))?;
        let mut digit_dirs: Vec<(String, u8)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len() != 1 || !name.as_bytes()[0].is_ascii_digit() || !entry.path().is_dir() {
                continue;
            }
            digit_dirs.push((name.clone(), name.as_bytes()[0] - b'0'));
        }
        digit_dirs.sort();
        for (name, digit) in digit_dirs {
            let sub = dir.join(&name);
            let files = std::fs::read_dir(&sub)
                .map_err(|e| Error::Assets(format!("{}: {e}", sub.display())))?;
            let mut paths: Vec<std::path::PathBuf> = files
                .flatten()
                .map(|f| f.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("png"))
                .collect();
            paths.sort();
            for path in paths {
                let data = std::fs::read(&path)
                    .map_err(|e| Error::Assets(format!("{}: {e}", path.display())))?;
                found.push(GlyphEntry {
                    name: path.to_string_lossy().into_owned(),
                    digit,
                    data,
                });
            }
        }
        build_templates(found)
    }

    /// Reads a one- or two-digit score by template matching.
    pub fn read_score(&self, f: &Frame) -> Read {
        let (gray, kept) = segment(f);
        if kept.is_empty() {
            return Read::default();
        }
        let mut digits = Vec::with_capacity(kept.len());
        let mut matches = Vec::with_capacity(kept.len());
        let mut leads = Vec::with_capacity(kept.len());
        for &b in &kept {
            let Some(pixels) = canvas(&gray, f.w, b) else {
                return Read::default();
            };
            // A shifted glyph scores as the template shifted the other way would, and holding
            // those templates would take 1 MB.
            let glyphs = SHIFTS.map(|by| Canvas::new(shift(&pixels, by)));
            let mut best: BTreeMap<u8, f64> = BTreeMap::new();
            for template in &self.templates {
                let entry = best.entry(template.digit).or_insert(f64::NEG_INFINITY);
                let shifts = glyphs.iter().map(|glyph| template.base.correlate(glyph));
                let scales = template
                    .scaled
                    .iter()
                    .map(|scaled| scaled.correlate(&glyphs[0]));
                *entry = shifts.chain(scales).fold(*entry, f64::max);
            }
            let mut ranked: Vec<(f64, u8)> = best.into_iter().map(|(d, s)| (s, d)).collect();
            ranked.sort_by(|a, b| {
                if a.0 == b.0 {
                    b.1.cmp(&a.1)
                } else {
                    b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
                }
            });
            if ranked.len() < 2 {
                return Read::default();
            }
            digits.push(ranked[0].1);
            matches.push(ranked[0].0);
            leads.push(ranked[0].0 - ranked[1].0);
        }
        let mut value = 0i32;
        for d in digits {
            value = value * 10 + d as i32;
        }
        let confidence = min_slice(&matches) * 0.6 + min_slice(&leads) * 2.0;
        Read {
            value,
            confidence: confidence.clamp(0.0, 1.0),
        }
    }
}

fn build_templates(mut entries: Vec<GlyphEntry>) -> Result<Templates, Error> {
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut templates = Templates::default();
    for entry in entries {
        let base =
            decode_glyph(&entry.data).map_err(|e| Error::Assets(format!("{}: {e}", entry.name)))?;
        templates.templates.push(Template {
            digit: entry.digit,
            scaled: [0.92, 1.08].map(|by| Canvas::new(scale(&base, by))),
            base: Canvas::new(base),
        });
    }
    Ok(templates)
}

/// Reads a glyph PNG as row-major luma through [`rgba_luma`]. A glyph must have the
/// canvas size, since every read is scored against a canvas of that size.
fn decode_glyph(data: &[u8]) -> Result<Vec<u8>, Error> {
    let img = image::load_from_memory_with_format(data, image::ImageFormat::Png)?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    if (w, h) != (GLYPH_WIDTH, GLYPH_HEIGHT) {
        return Err(Error::Assets(format!(
            "glyph is {w}x{h}, need {GLYPH_WIDTH}x{GLYPH_HEIGHT}"
        )));
    }
    Ok(rgba
        .pixels()
        .map(|p| rgba_luma(p[0], p[1], p[2], p[3]))
        .collect())
}

fn shift(canvas: &[u8], (dy, dx): (i64, i64)) -> Vec<u8> {
    pick(
        canvas,
        |y, h| (y + dy).rem_euclid(h),
        |x, w| (x + dx).rem_euclid(w),
    )
}

fn scale(canvas: &[u8], by: f64) -> Vec<u8> {
    let scaled = |i: i64, size: i64| {
        let half = size as f64 / 2.0;
        (((i as f64 - half) / by + half) as i64).clamp(0, size - 1)
    };
    pick(canvas, scaled, scaled)
}

/// The canvas with each output pixel taken from the row and column given for its own and the
/// canvas's size.
fn pick(canvas: &[u8], row: impl Fn(i64, i64) -> i64, col: impl Fn(i64, i64) -> i64) -> Vec<u8> {
    let (w, h) = (GLYPH_WIDTH as i64, GLYPH_HEIGHT as i64);
    let cols: Vec<i64> = (0..w).map(|x| col(x, w)).collect();
    (0..h)
        .map(|y| row(y, h) * w)
        .flat_map(|start| cols.iter().map(move |x| canvas[(start + x) as usize]))
        .collect()
}

/// The length of a vector of `n` integers after subtracting their mean, from their sum
/// and the sum of their squares.
pub(crate) fn deviation(sum: i64, squares: i64, n: i64) -> f64 {
    ((n * squares - sum * sum) as f64 / n as f64).sqrt()
}

fn min_slice(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().copied().fold(f64::INFINITY, f64::min)
}

fn dot(a: &[u8], b: &[u8]) -> i64 {
    a.iter()
        .zip(b)
        .map(|(a, b)| *a as i32 * *b as i32)
        .sum::<i32>() as i64
}
