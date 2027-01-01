//! The template search against the correlation it stands for, computed from its definition.

use tear_pbt::prelude::*;

use super::*;

/// The correlation of `template` with the window of `image` at `(x, y)`, where it fits: the
/// product of the two with their means taken off, over their lengths.
fn correlation(image: &[Vec<f64>], template: &[Vec<f64>], x: i64, y: i64) -> Option<f64> {
    let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
    let rows = image.get(y..y + template.len())?.iter();
    let window: Option<Vec<_>> = rows.map(|row| row.get(x..x + template[0].len())).collect();
    let [window, template] = [window?.concat(), template.concat()].map(|pixels| {
        let mean = pixels.iter().sum::<f64>() / pixels.len() as f64;
        pixels.iter().map(|v| v - mean).collect::<Vec<_>>()
    });
    let length = |pixels: &[f64]| pixels.iter().map(|v| v * v).sum::<f64>().sqrt();
    let product: f64 = window.iter().zip(&template).map(|(a, b)| a * b).sum();
    // A flat window has no length. The small terms make its score 0.
    Some(product / ((length(&window) + 255e-6) * (length(&template) + 1e-6)))
}

/// [`best_shift`] reports the best correlation over every position in its ranges where the
/// template fits, and a position that has it, or -2 when there is none. The images are gray
/// levels and the 0/1 masks of the pause reader, up to 9 by 6 pixels.
#[tear_pbt::test(runs = 3000)]
fn best_shift_finds_the_best_correlation() {
    /// Rows of levels: `unit` times 0 to `most`, both ends more often than by chance.
    fn grid(w: usize, h: usize, most: u32, unit: f64) -> Gen<Vec<Vec<f64>>> {
        let level = gens::one_of([gens::constant_from([0, most]), gens::u32_range(0..=most)]);
        gens::vec(gens::vec(level.map(move |v| f64::from(v) * unit), w), h)
    }
    property(
        gens::tuple((
            gens::tuple((gens::usize_range(3..=9), gens::usize_range(2..=6))),
            gens::tuple((gens::usize_range(1..=4), gens::usize_range(1..=3))),
            gens::constant_from([(255, 1.0), (1, 255.0)]),
        ))
        .flat_map(|((w, h), (tw, th), (most, unit))| {
            gens::tuple((
                grid(w, h, most, unit),
                grid(tw, th, 510, 0.5),
                gens::constant(unit),
                gens::tuple((gens::i64_range(-3..=3), gens::i64_range(0..=9))),
                gens::tuple((gens::i64_range(-3..=2), gens::i64_range(0..=6))),
            ))
        }),
        |_cx, (image, template, unit, (x0, x1), (y0, y1))| {
            let search = if unit == 1.0 {
                best_shift::<u32>
            } else {
                best_shift::<u16>
            };
            let pixels = image.concat().iter().map(|v| (v / unit) as u8).collect();
            let (score, x, y) = search(
                &Image::new(pixels, image[0].len(), unit as i64),
                x0..=x1,
                y0..=y1,
                &Template::new(&template, u16::MAX.into()).unwrap(),
            );
            let scores: BTreeMap<_, _> = (y0..=y1)
                .flat_map(|y| (x0..=x1).map(move |x| (x, y)))
                .filter_map(|(x, y)| Some(((x, y), correlation(&image, &template, x, y)?)))
                .collect();
            let Some(best) = scores.values().copied().reduce(f64::max) else {
                return prop_assert_eq!((score, x, y), (-2.0, -1, -1));
            };
            prop_assert!(
                (score - best).abs() < 1e-6,
                "{score}, but the best is {best}"
            );
            let there = scores.get(&(x, y));
            prop_assert!(
                there.is_some_and(|there| (score - there).abs() < 1e-6),
                "{score}, but ({x}, {y}) has {there:?}"
            );
        },
    )
    .check();
}
