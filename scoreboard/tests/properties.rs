//! What the table reader must hold to on a real table changed in known ways.
//! What a model reads is measured and not proven, so the seed is fixed: a failure comes from a
//! change to the code. `PBT_SEED` and `PBT_MAX_RUNS` try other cases. The model takes seconds
//! per case on a busy machine, so tear's time check is off.

use tear_pbt::prelude::*;
use vbt_scoreboard::schema::Context;
use vbt_scoreboard::{geometry, reader};
use vbt_vision::frame::{Frame, Rect};

include!("../../testdata/fixture.rs");

/// The table is read row by row and cell by cell: after up to 3 exchanges of two rows within a
/// side and up to 4 exchanges of two numbers anywhere, each comes back in its new place. The order
/// of the teams and rosters in the context, and a substitute who is not on the table, change
/// nothing.
#[tear_pbt::test(runs = 10, seed = 1)]
fn an_exchanged_table_reads_back_exchanged() {
    fn exchange(f: &mut Frame, a: Rect, b: Rect) {
        for (to, crop) in [(a, f.crop_raw(b)), (b, f.crop_raw(a))] {
            for (y, row) in crop.pix.chunks_exact(crop.w * 3).enumerate() {
                let at = ((to.top as usize + y) * f.w + to.left as usize) * 3;
                f.pix[at..at + row.len()].copy_from_slice(row);
            }
        }
    }
    let table = Frame::from_rgb_image_owned(
        image::open(fixture("scoreboard/testdata/tl-g2-r6.png"))
            .unwrap()
            .to_rgb8(),
    );
    let context: Context =
        serde_json::from_str(include_str!("../testdata/tl-g2-context.json")).unwrap();
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("../testdata/tl-g2-r6.expected.json")).unwrap();
    let mut reader = reader::Reader::new(2).unwrap();
    let row = || gens::usize_range(0..=4);
    let cell = || gens::usize_range(0..=29);
    property(
        (
            gens::vec(gens::tuple((gens::bool(), row(), row())), 0..=3),
            gens::vec(gens::tuple((cell(), cell())), 0..=4),
            gens::tuple((row(), gens::bool(), gens::bool())),
        ),
        |_cx, (rows, cells, (turn, swap, substitute))| {
            let (mut frame, mut want) = (table.clone(), expected.clone());
            let players = want["players"].as_array_mut().unwrap();
            for (right, i, j) in rows {
                let [a, b] = [i, j].map(|row| {
                    let (left, y) = (if right { 980 } else { 640 }, geometry::row_centre(row));
                    Rect::new(left, y - 28, left + 300, y + 28)
                });
                exchange(&mut frame, a, b);
                let side = usize::from(right) * 5;
                players.swap(side + i, side + j);
            }
            for (a, b) in cells {
                let [from, to] = [a, b].map(|n| geometry::cell_box(n >= 15, n / 3 % 5, n % 3));
                exchange(&mut frame, from, to);
                let [x, y] = [a, b].map(|n| players[n / 3]["kda"][n % 3].clone());
                for (n, number) in [(a, y), (b, x)] {
                    players[n / 3]["kda"][n % 3] = number;
                }
            }
            let mut context = context.clone();
            for team in &mut context.teams {
                team.players.rotate_left(turn);
                if substitute {
                    team.players.insert(turn, "aspas".into());
                }
            }
            if swap {
                context.teams.reverse();
            }
            let got = reader.analyze(&frame, &context).unwrap();
            prop_assert_eq!(serde_json::to_value(got).unwrap(), want);
        },
    )
    .suppress_health_check(HealthCheck::TooSlow)
    .check();
}
