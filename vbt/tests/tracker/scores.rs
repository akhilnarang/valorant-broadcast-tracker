//! Properties of the score within one map, over generated broadcasts. A list of `Op`s is played
//! one frame per second into the real `Tracker::step`. The frames are drawn plates, and a
//! scripted recognizer says what they read. The assertions are on the bodies handed to the
//! publisher and on the ledger's events. The numbers come from the README and `docs/ledger.md`.

use std::fmt::Debug;
use std::sync::{Arc, LazyLock, Mutex};

use tear_pbt::prelude::*;
use vbt::tracker::{Event, MIN_ROUND_SECONDS, MapRun, Published, Score, ScoreMap, Sides, Status};
use vbt::tracker::{Tracker, game_state, kind, valid_map_score};
use vbt_vision::frame::Frame;
use vbt_vision::{regions, scene};

use crate::common::*;

pub const LEFT: &str = "LOUD";
pub const RIGHT: &str = "EDG";
const TECH_PAUSE: &str = "tech_pause";
const TIMEOUT: &str = "timeout";
const PAUSES: [&str; 3] = [TECH_PAUSE, TIMEOUT, "halftime"];

/// What one frame shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Hud,
    /// The HUD under a replay banner.
    Replay,
    /// A bright timer box without plates, as crowd shots have: the scene check says gameplay.
    Timer,
    Hidden,
}

pub static FRAMES: LazyLock<[Frame; 4]> = LazyLock::new(|| {
    let paint = |mut frame: Frame, b: regions::Rect| {
        for y in b.top * 2 / 3..b.bottom * 2 / 3 {
            let row = y as usize * 1280;
            frame.pix[(row + b.left as usize * 2 / 3) * 3..(row + b.right as usize * 2 / 3) * 3]
                .fill(255);
        }
        frame
    };
    let hidden = Frame::from_rgb(1280, 720, vec![0; 1280 * 720 * 3]).unwrap();
    let hud = occluded_plate_frame();
    let frames = [
        hud.clone(),
        paint(hud, regions::REPLAY_BANNER),
        paint(hidden.clone(), regions::TIMER),
        hidden,
    ];
    let seen = frames
        .each_ref()
        .map(|f| (scene::scene_of(f).as_str(), scene::score_visible(f)));
    let want = [
        ("gameplay", true),
        ("replay", true),
        ("gameplay", false),
        ("no_hud", false),
    ];
    assert_eq!(seen, want);
    frames
});

#[derive(Clone, Copy, Debug)]
struct Look {
    view: View,
    /// What the plates read, `None` when they cannot be read.
    pair: Option<Score>,
    /// The kind of the pause overlay, `""` without one.
    pause: &'static str,
}

impl Look {
    fn paused(self) -> bool {
        !self.pause.is_empty()
    }
}

#[derive(Clone, Debug)]
enum Op {
    /// The HUD shows the true score for this many seconds, as in most of the others.
    Show(i64),
    /// The left or the right team wins a round.
    Round(bool),
    /// The true score plus this.
    Misread(i32, i32, i64),
    Other(Score, i64),
    Unreadable(i64),
    Timer(i64),
    Hidden(i64),
    Replay(i64),
    /// A pause overlay over a hidden HUD.
    Pause(&'static str, i64),
    /// The stream gives no frames.
    Stall(i64),
}

pub fn s(left: i32, right: i32) -> Score {
    Score { left, right }
}

pub fn sides(blue: &str, red: &str) -> Sides {
    Sides {
        blue: blue.into(),
        red: red.into(),
    }
}

/// `score` as left and right of the plates at the start.
fn pair_of(score: &ScoreMap) -> Score {
    s(score[LEFT], score[RIGHT])
}

/// The real tracker with one map running, and everything that left it.
struct World {
    tracker: Tracker,
    riot: FakeRiot,
    recognizer: FixedPairRecognizer,
    publisher: FakePublisher,
    events: Arc<Mutex<Vec<Event>>>,
    second: i64,
    start: Score,
    /// The score the map really has.
    truth: Score,
    shown: Vec<(i64, Look)>,
}

type Case = (Score, i64, Vec<Op>);

/// `tear_pbt::property` without its time limits, which a busy machine would break.
pub fn property<T, F>(cases: Gen<T>, check: F) -> Property<Gen<T>, F, tear_pbt::StdEnv>
where
    T: Clone + Debug + 'static,
    F: FnMut(&mut PropCx<'_>, T),
{
    tear_pbt::property(cases, check).suppress_health_check(HealthCheck::TooSlow)
}

impl World {
    /// `phase` moves the start against the seconds on which the recognizer always runs.
    fn new(start: Score, phase: i64) -> World {
        let (mut tracker, riot) = test_tracker();
        {
            let mut state = riot.get();
            state.live = true;
            state.event = true;
            state.sides.insert(1, sides(LEFT, RIGHT));
        }
        let (recognizer, publisher) = script(&mut tracker);
        let second = 1000 + phase;
        set_active(
            &mut tracker,
            MapRun {
                name: "Ascent".into(),
                match_id: "match".into(),
                map_number: 1,
                left_code: LEFT.into(),
                right_code: RIGHT.into(),
                score: start,
                last_hud_second: Some(second),
                last_known_second: Some(second),
                last_read_second: second,
                ..Default::default()
            },
        );
        let events = capture(&mut tracker);
        World {
            tracker,
            riot,
            recognizer,
            publisher,
            events,
            second,
            start,
            truth: start,
            shown: Vec::new(),
        }
    }

    fn played((start, phase, ops): &Case) -> World {
        let mut world = World::new(*start, *phase);
        world.play(ops);
        world
    }

    fn play(&mut self, ops: &[Op]) {
        for op in ops {
            let truth = self.truth;
            let (seconds, view, pair, pause) = match *op {
                Op::Show(n) => (n, View::Hud, Some(truth), ""),
                Op::Round(_) if truth.won() => continue,
                Op::Round(true) => {
                    self.truth.left += 1;
                    continue;
                }
                Op::Round(false) => {
                    self.truth.right += 1;
                    continue;
                }
                Op::Misread(left, right, n) => {
                    let read = s((truth.left + left).max(0), (truth.right + right).max(0));
                    (n, View::Hud, Some(read), "")
                }
                Op::Other(read, n) => (n, View::Hud, Some(read), ""),
                Op::Unreadable(n) => (n, View::Hud, None, ""),
                Op::Timer(n) => (n, View::Timer, None, ""),
                Op::Hidden(n) => (n, View::Hidden, None, ""),
                Op::Replay(n) => (n, View::Replay, Some(truth), ""),
                Op::Pause(kind, n) => (n, View::Hidden, None, kind),
                Op::Stall(n) => {
                    self.second += n;
                    continue;
                }
            };
            {
                let mut state = self.recognizer.get();
                state.unreadable = pair.is_none();
                state.pair = pair.unwrap_or_default();
                state.on = !pause.is_empty();
                state.pause.kind = pause.into();
            }
            for _ in 0..seconds {
                self.second += 1;
                self.publisher.get().current_second = self.second;
                self.tracker.step(self.second, &FRAMES[view as usize]);
                self.shown.push((self.second, Look { view, pair, pause }));
            }
        }
    }

    /// Riot completes the game for the team in front.
    fn complete(&self) {
        let mut state = self.riot.get();
        state.states.insert(1, game_state::COMPLETED.into());
        state.wins = ScoreMap::from([(self.leader().into(), 1)]);
    }

    fn leader(&self) -> &'static str {
        if self.truth.left > self.truth.right {
            LEFT
        } else {
            RIGHT
        }
    }

    fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    fn events_of(&self, kind: &str) -> Vec<Event> {
        let mut events = self.events();
        events.retain(|e| e.kind == kind);
        events
    }

    /// The tracked score, from the last ledger line that changed it.
    fn tracked(&self) -> Score {
        let kinds = [kind::ROUND, kind::SYNC, kind::RESYNC, kind::SCORE_ROLLBACK];
        let events = self.events();
        let last = events.iter().rfind(|e| kinds.contains(&e.kind.as_str()));
        last.map_or(self.start, |e| pair_of(e.score.as_ref().unwrap()))
    }

    /// The index in `shown` of the frame at `second`.
    fn frame_at(&self, second: i64) -> usize {
        self.shown
            .binary_search_by_key(&second, |(at, _)| *at)
            .unwrap()
    }

    fn published(&self) -> Vec<(i64, Published)> {
        self.publisher.published()
    }
}

fn short() -> Gen<i64> {
    gens::constant_from([1, 2, 3, 4, 5, 6, 10])
}

/// Lengths around the tracker's limits.
fn any_length() -> Gen<i64> {
    gens::constant_from([
        1, 2, 3, 5, 6, 10, 19, 20, 21, 44, 45, 46, 60, 90, 91, 120, 181,
    ])
}

fn start_score() -> Gen<Score> {
    gens::constant_from([
        s(0, 0),
        s(1, 0),
        s(5, 3),
        s(8, 3),
        s(11, 5),
        s(12, 5),
        s(12, 11),
        s(11, 12),
        s(12, 12),
        s(13, 12),
    ])
}

fn other_score() -> Gen<Score> {
    gens::one_of([
        gens::constant_from([s(0, 0), s(10, 10), s(13, 5), s(3, 3), s(14, 3), s(12, 12)]),
        gens::tuple((gens::i32_range(0..=14), gens::i32_range(0..=14))).map(|(l, r)| s(l, r)),
    ])
}

fn misread(seconds: Gen<i64>) -> Gen<Op> {
    gens::tuple((gens::i32_range(-2..=2), gens::i32_range(-2..=2), seconds))
        .map(|(left, right, n)| Op::Misread(left, right, n))
}

fn pause(seconds: Gen<i64>) -> Gen<Op> {
    gens::tuple((gens::constant_from(PAUSES), seconds)).map(|(kind, n)| Op::Pause(kind, n))
}

fn case(start: Gen<Score>, stories: Gen<Vec<Vec<Op>>>) -> Gen<Case> {
    gens::tuple((
        start,
        gens::i64_range(0..=4),
        stories.map(|stories| stories.concat()),
    ))
}

/// Every kind of `Op` in any order, and two stories that chance rarely makes.
fn any_case() -> Gen<Case> {
    let op = gens::frequency([
        (5, any_length().map(Op::Show)),
        (4, gens::bool().map(Op::Round)),
        (4, misread(short())),
        (
            2,
            gens::tuple((other_score(), any_length())).map(|(read, n)| Op::Other(read, n)),
        ),
        (3, any_length().map(Op::Unreadable)),
        (1, short().map(Op::Timer)),
        (3, any_length().map(Op::Hidden)),
        (1, short().map(Op::Replay)),
        (2, pause(any_length())),
        (1, any_length().map(Op::Stall)),
    ]);
    // Plates that come back from a cover with a wrong digit, for the holds and rollbacks.
    let covers = gens::vec(gens::tuple((short(), misread(short()))), 1..=2);
    let covered = gens::tuple((covers, short())).map(|(covers, n)| {
        let mut ops = Vec::new();
        for (n, misread) in covers {
            ops.extend([Op::Unreadable(n), misread]);
        }
        ops.push(Op::Show(n));
        ops
    });
    // Rounds behind a cut, for the syncs.
    let rounds = gens::vec(gens::tuple((gens::bool(), any_length())), 1..=3);
    let cut = gens::tuple((rounds, any_length())).map(|(rounds, n)| {
        let mut ops = vec![Op::Show(2)];
        for (left, n) in rounds {
            ops.extend([Op::Hidden(n), Op::Round(left)]);
        }
        ops.push(Op::Show(n));
        ops
    });
    let story = gens::frequency([(6, op.map(|op| vec![op])), (2, covered), (2, cut)]);
    case(start_score(), gens::vec(story, 1..=8))
}

/// One `Op` that shows no wrong score, or one misread frame between two true ones.
fn true_story() -> Gen<Vec<Op>> {
    let wrong = gens::one_of([
        misread(gens::constant(1)),
        other_score().map(|read| Op::Other(read, 1)),
    ]);
    let op = gens::frequency([
        (4, any_length().map(Op::Show)),
        (4, gens::bool().map(Op::Round)),
        (2, any_length().map(Op::Unreadable)),
        (2, any_length().map(Op::Hidden)),
        (1, short().map(Op::Timer)),
        (1, short().map(Op::Replay)),
        (2, pause(any_length())),
        (1, any_length().map(Op::Stall)),
    ]);
    gens::frequency([
        (3, op.map(|op| vec![op])),
        (
            1,
            gens::tuple((wrong, short())).map(|(wrong, n)| vec![Op::Show(1), wrong, Op::Show(n)]),
        ),
    ])
}

// docs/ledger.md: a `round` is one more for its winner, a `sync` more than one, `score_held`
// carries the last corroborated score, a rollback returns to it, `previous_score` is the score
// that was replaced, and nothing about the map follows its `map_end`. README, "Push contract":
// a body carries the last corroborated score.
#[tear_pbt::test(runs = 40)]
fn ledger_lines_chain_and_the_backend_has_the_last_corroborated_score() {
    property(any_case(), |_cx, case| {
        let world = World::played(&case);
        let mut score = case.0;
        let mut corroborated = vec![(0, score)];
        let (mut held, mut pending, mut ended) = (false, false, false);
        for e in world.events() {
            if e.kind.starts_with("pause_") {
                continue;
            }
            let line = pair_of(e.score.as_ref().unwrap());
            let read = e.read_score.as_ref().map(pair_of);
            let before = corroborated.last().unwrap().1;
            let gained = (line.left - score.left, line.right - score.right);
            let fits = match e.kind.as_str() {
                kind::ROUND => {
                    [(LEFT, (1, 0)), (RIGHT, (0, 1))].contains(&(e.winner.as_str(), gained))
                }
                kind::SYNC => {
                    e.winner.is_empty() && gained.0.min(gained.1) >= 0 && gained.0 + gained.1 >= 2
                }
                kind::REJECT => line == score && read != Some(score),
                kind::SCORE_HELD => line == before,
                kind::SCORE_CORROBORATED => held && line == score && read == Some(score),
                kind::SCORE_ROLLBACK => held && line == before,
                kind::RESYNC => e.previous_score.as_ref().map(pair_of) == Some(score),
                kind::PENDING_END => !pending,
                kind::PENDING_CLEARED => pending,
                // A 0-0 series at match point is the next map, and closes this one.
                kind::MAP_END => e.source == "next_map" || (score.won() && line == score && !held),
                _ => false,
            };
            prop_assert!(fits && !ended, "{e:?} after {score:?}, held: {held}");
            match e.kind.as_str() {
                kind::ROUND | kind::SYNC => score = line,
                kind::SCORE_HELD => held = true,
                kind::SCORE_CORROBORATED => held = false,
                kind::SCORE_ROLLBACK => (held, score) = (false, line),
                kind::RESYNC => (held, pending, score) = (false, false, line),
                kind::PENDING_END => pending = true,
                kind::PENDING_CLEARED => pending = false,
                kind::MAP_END => ended = true,
                _ => {}
            }
            prop_assert!(ended || e.held == held, "{e:?}");
            if !held {
                corroborated.push((e.second, score));
            }
        }
        for (second, body) in world.published() {
            let (_, want) = corroborated.iter().rfind(|(at, _)| *at <= second).unwrap();
            prop_assert!(
                pair_of(&body.score) == *want && valid_map_score(*want),
                "{body:?} at {second}, after {want:?}"
            );
        }
    })
    // A second suspect change during a hold still goes back to the score before the first.
    .example((
        s(0, 0),
        0,
        vec![
            Op::Unreadable(1),
            Op::Misread(0, 1, 2),
            Op::Unreadable(1),
            Op::Misread(0, 2, 2),
            Op::Show(2),
        ],
    ))
    // 14-5 after a cut long enough for two rounds, which no map can reach.
    .example((
        s(12, 5),
        0,
        vec![Op::Show(2), Op::Hidden(46), Op::Other(s(14, 5), 2)],
    ))
    .check();
}

// README, "How it works": what a two-read round does not explain "waits for more evidence", so
// it must not wait forever. Whatever came before, the true score is sent once it has been on
// screen for the 120 s a rejected series must stand, and 45 s for each round vbt is behind.
#[tear_pbt::test(runs = 30)]
fn a_steady_true_score_is_published_in_the_end() {
    property(any_case(), |_cx, case| {
        let mut world = World::played(&case);
        let truth = world.truth;
        let before = world.tracked();
        // The end of the map, a 0-0 that can be the next map's and a side flip have other rules.
        assume!(world.events_of(kind::MAP_END).is_empty() && !truth.won() && truth != s(0, 0));
        assume!(truth != s(before.right, before.left) || truth == before);
        let behind = (truth.left + truth.right - before.left - before.right).max(0);
        world.play(&[Op::Show(130 + 45 * i64::from(behind))]);
        let (second, body) = world.published().pop().unwrap();
        prop_assert_eq!(
            (pair_of(&body.score), body.status),
            (truth, Status::Ok),
            "at {second}"
        );
    })
    .check();
}

// README, "Push contract": a change is written at once. With at least 45 s of play to a round,
// three frames of the true score are enough, however many rounds a cut hid before them. A cut to
// the crowd can light up the timer box, which the scene check takes for gameplay. One such frame
// in a cut that hid three rounds kept them from the backend for two more minutes, and right before
// a new score it held that back as suspect, as if a plate had been covered.
#[tear_pbt::test(runs = 40)]
fn a_real_score_is_published_within_three_frames() {
    let scene = gens::frequency([
        (4, any_length().map(Op::Show)),
        (4, any_length().map(Op::Hidden)),
        (1, short().map(Op::Replay)),
        (1, short().map(Op::Timer)),
        (1, any_length().map(Op::Stall)),
        (2, pause(any_length())),
    ]);
    // What comes after the round, who won it, and whether the HUD is back then.
    let round = gens::tuple((gens::vec(scene, 0..=3), gens::bool(), gens::bool()));
    let rounds = gens::vec(round, 1..=6);
    let case = gens::tuple((start_score(), gens::i64_range(0..=4), rounds));
    property(case, |_cx, (start, phase, rounds)| {
        let mut world = World::new(start, phase);
        for (scenes, left, back) in &rounds {
            world.play(&[Op::Hidden(MIN_ROUND_SECONDS), Op::Round(*left)]);
            for op in scenes {
                world.play(std::slice::from_ref(op));
                if let Op::Pause(..) = op {
                    // The pause lasts until the HUD is back, and no play passes in it.
                    world.play(&[Op::Show(2)]);
                }
            }
            if !back {
                continue;
            }
            world.play(&[Op::Show(3)]);
            let (second, body) = world.published().pop().unwrap();
            let won = world.truth.won();
            let status = if won { Status::Error } else { Status::Ok };
            prop_assert_eq!(
                (pair_of(&body.score), body.status, body.pause.as_str()),
                (world.truth, status, ""),
                "at {second}"
            );
        }
        prop_assert!(world.events_of(kind::REJECT).is_empty());
    })
    // Three rounds behind one cut.
    .example((
        s(0, 0),
        0,
        vec![
            (vec![], true, false),
            (vec![], true, false),
            (vec![], true, true),
        ],
    ))
    .example((
        s(0, 0),
        0,
        vec![
            (vec![], true, false),
            (vec![Op::Timer(1)], true, false),
            (vec![], true, true),
        ],
    ))
    .example((s(0, 0), 0, vec![(vec![Op::Timer(1)], true, true)]))
    .check();
}

// README, "Push contract": `ok` while a read has matched within 90 s or a pause is on, `error`
// once the map has ended, while a suspect score is held, and while consistent reads have
// disagreed for 20 s.
#[tear_pbt::test(runs = 40)]
fn ok_means_the_score_is_on_screen_or_play_is_paused() {
    property(any_case(), |_cx, case| {
        let world = World::played(&case);
        let events = world.events();
        let published = world.published();
        for (second, body) in published
            .iter()
            .filter(|(_, body)| body.status == Status::Ok)
        {
            let score = pair_of(&body.score);
            let seen = world
                .shown
                .iter()
                .rfind(|(at, look)| at <= second && look.pair == Some(score))
                .map_or(1000 + case.1, |(at, _)| *at);
            prop_assert!(
                !body.pause.is_empty() || second - seen <= 90,
                "ok at {second}, {score:?} last seen at {seen}"
            );
            let last = events
                .iter()
                .rfind(|e| e.second <= *second && e.score.is_some() && e.kind != kind::REJECT);
            prop_assert!(
                !last.is_some_and(|e| e.held || e.kind == kind::MAP_END),
                "ok after {last:?}"
            );
        }
        // 20 s from the second of two equal reads, and one scheduled read more.
        for steady in world.shown.windows(26) {
            let ((from, first), (to, _)) = (steady[0], steady[25]);
            let same = |(_, look): &(i64, Look)| look.pair == first.pair && look.view == View::Hud;
            let Some(pair) = first
                .pair
                .filter(|_| steady.iter().all(same) && to - from == 25)
            else {
                continue;
            };
            let (_, body) = published.iter().rfind(|(at, _)| *at <= to).unwrap();
            let sent = pair_of(&body.score);
            // `track_contender` leaves out impossible scores and a side flip.
            prop_assert!(
                body.status == Status::Error
                    || pair == sent
                    || !valid_map_score(pair)
                    || pair == s(sent.right, sent.left),
                "{pair:?} on screen for 25 s up to {to}, {sent:?} sent as ok"
            );
        }
    })
    .check();
}

// README, "Push contract": an unchanged body is written again every 30 s. docs/ledger.md: a
// `--shadow` run writes the same lines and its own two kinds, and it publishes nothing.
#[tear_pbt::test(runs = 25)]
fn writes_keep_their_pace_and_a_shadow_run_reads_the_same() {
    property(any_case(), |_cx, case| {
        let world = World::played(&case);
        let published = world.published();
        for ((from, before), (to, after)) in published.iter().zip(published.iter().skip(1)) {
            prop_assert!(before != after || to - from >= 30, "repeated at {to}");
            let due = world.shown.iter().find(|(at, _)| at - from >= 30);
            prop_assert!(
                due.is_none_or(|(due, _)| to <= due),
                "no write from {from} to {to}"
            );
        }

        let mut shadow = World::new(case.0, case.1);
        shadow.tracker.shadow = true;
        shadow.events = capture(&mut shadow.tracker);
        shadow.play(&case.2);
        prop_assert!(shadow.published().is_empty(), "a shadow run published");
        let mut lines = shadow.events();
        lines.retain(|e| e.kind != kind::FRAME_OBSERVATION);
        for (line, accepted) in lines.iter().zip(lines.iter().skip(1)) {
            let repeats = (&accepted.source, &accepted.score) == (&line.kind, &line.score);
            prop_assert!(
                accepted.kind != kind::VIDEO_ACCEPTED || (repeats && !line.held),
                "{accepted:?} after {line:?}"
            );
        }
        lines.retain(|e| e.kind != kind::VIDEO_ACCEPTED);
        let key = |e: &Event| format!("{} {} {:?} {:?}", e.second, e.kind, e.score, e.read_score);
        prop_assert_eq!(
            world.events().iter().map(key).collect::<Vec<_>>(),
            lines.iter().map(key).collect::<Vec<_>>()
        );
    })
    .check();
}

// README, "Known limits": a side reversal is applied only after Riot has reported it for 120 s,
// and until then the last sent score and sides go out as `error`. The rounds stay with the
// plates: a correction changes the names and not the numbers. When the map ended 13-5 with a
// reversal pending, and Riot took it back, vbt went on sending 12-5 until the next map started.
#[tear_pbt::test(runs = 40)]
fn a_side_reversal_waits_and_keeps_the_plates_scores() {
    // Riot's sides from here on: as at the start, reversed, or none.
    let riot = gens::constant_from([Some(true), Some(false), None]);
    let steps = gens::vec(gens::tuple((riot, true_story())), 1..=8);
    let case = gens::tuple((start_score(), gens::i64_range(0..=4), steps));
    property(case, |_cx, (start, phase, steps)| {
        let mut world = World::new(start, phase);
        let mut reported = Vec::new();
        for (reversed, ops) in &steps {
            match reversed {
                Some(true) => world.riot.get().sides.insert(1, sides(RIGHT, LEFT)),
                Some(false) => world.riot.get().sides.insert(1, sides(LEFT, RIGHT)),
                None => world.riot.get().sides.remove(&1),
            };
            world.play(ops);
            reported.resize(world.shown.len(), *reversed);
        }
        let riot = |second| reported[world.frame_at(second)];
        let events = world.events();
        let mut last: Option<Published> = None;
        for (second, body) in world.published() {
            let reversed = body.blue == RIGHT;
            let ended = events
                .iter()
                .any(|e| e.kind == kind::MAP_END && e.second <= second);
            if riot(second).is_none_or(|now| now == reversed) || ended {
                let red = if reversed { LEFT } else { RIGHT };
                let plates = s(body.score[&body.blue], body.score[red]);
                let seen = |(at, look): &(i64, Look)| *at <= second && look.pair == Some(plates);
                prop_assert!(plates == start || world.shown.iter().any(seen), "{body:?}");
            } else {
                prop_assert_eq!(body.status, Status::Error, "sent at {second}");
                if let Some(last) = last {
                    prop_assert_eq!((&body.score, &body.blue), (&last.score, &last.blue));
                }
            }
            last = Some(body);
        }
        for e in events.iter().filter(|e| e.kind == kind::SIDES_CORRECTED) {
            let held = world
                .shown
                .iter()
                .filter(|(at, _)| (e.second - 120..=e.second).contains(at))
                .all(|(at, _)| riot(*at) == Some(e.riot_blue == RIGHT));
            prop_assert!(held, "{e:?} before Riot held it for 120 s");
        }
        if let Some(end) = events.iter().find(|e| e.kind == kind::MAP_END) {
            // Riot is back at the sides that were last sent.
            let own = match last {
                Some(body) if body.blue == RIGHT => sides(RIGHT, LEFT),
                _ => sides(LEFT, RIGHT),
            };
            world.riot.get().sides.insert(1, own);
            world.play(&[Op::Hidden(1)]);
            let (_, body) = world.published().pop().unwrap();
            prop_assert_eq!(Some(body.score), end.score.clone());
        }
    })
    .example((
        s(12, 5),
        0,
        vec![
            (Some(false), vec![Op::Show(1)]),
            (Some(true), vec![Op::Round(true), Op::Show(2)]),
        ],
    ))
    .check();
}

// Riot's details can arrive after a map started. Until then nothing is sent, and the first
// frame after they arrive gives the map its teams (`MapRun::provisional`). When they came in the
// break after a map that ended 13-5, vbt sent `LEFT` 13, `RIGHT` 5 until the next map started.
// Details without sides only list the teams, in an order that need not be the plates'. A map that
// runs takes it, because a side reversal can correct it. A map that had ended took it too, and vbt
// sent the 13 for the team that lost. It must wait for the sides.
#[tear_pbt::test(runs = 40)]
fn a_map_from_before_riots_details_takes_its_teams_from_them() {
    let later = gens::vec(true_story(), 1..=4).map(|stories| stories.concat());
    // Riot lists sides with the details, or only the teams, the other way round.
    let case = gens::tuple((any_case(), later, gens::bool()));
    property(case, |_cx, (case, later, listed)| {
        let mut world = World::new(case.0, case.1);
        {
            let mut state = world.riot.get();
            state.event = false;
            state.sides.clear();
            state.order = sides("LEFT", "RIGHT");
        }
        update_active(&mut world.tracker, |run| {
            run.left_code = "LEFT".into();
            run.right_code = "RIGHT".into();
            run.provisional = true;
        });
        world.play(&case.2);
        prop_assert!(world.published().is_empty(), "sent without teams");
        {
            let mut state = world.riot.get();
            state.event = true;
            state.order = sides(RIGHT, LEFT);
            if listed {
                state.sides.insert(1, sides(LEFT, RIGHT));
            }
        }
        let details = world.second + 1;
        world.play(&[Op::Show(1)]);
        // The map can also end on this frame, before it looks for its teams.
        let guessed = !listed && world.events_of(kind::MAP_END).is_empty();
        world.play(&later);
        world.riot.get().sides.insert(1, sides(LEFT, RIGHT));
        world.play(&[Op::Show(1)]);
        let named = if listed || guessed {
            details
        } else {
            world.second
        };
        let corrected = world.events_of(kind::SIDES_CORRECTED);
        prop_assert!(
            corrected.iter().map(|e| e.second).eq([named]),
            "{corrected:?}, not at {named}"
        );
        let blue = if guessed { RIGHT } else { LEFT };
        for (second, body) in world.published() {
            prop_assert!(
                second < named || (body.blue == blue && body.score.keys().eq([RIGHT, LEFT])),
                "{body:?} at {second}"
            );
        }
    })
    .example((
        (s(12, 5), 0, vec![Op::Round(true), Op::Show(5)]),
        vec![Op::Hidden(60)],
        true,
    ))
    .example((
        (s(12, 5), 0, vec![Op::Round(true), Op::Show(1)]),
        vec![Op::Hidden(60)],
        false,
    ))
    .check();
}

// docs/ledger.md, `map_end`: Riot's completion ends a map whose last round was never read, once
// the HUD has been gone for 20 s, for the team that won it. When the stream was lost in a timeout
// at 12-5 until the map was over, no HUD ended the pause, and vbt sent 12-5 as `ok` for as long
// as none came back. README, "Push contract": `error` once the map has ended.
#[tear_pbt::test(runs = 40)]
fn a_hidden_end_names_the_winner() {
    let start = gens::constant_from([
        s(12, 5),
        s(5, 12),
        s(12, 11),
        s(11, 12),
        s(13, 12),
        s(11, 5),
    ]);
    let after = gens::one_of([
        any_length().map(Op::Hidden),
        any_length().map(Op::Hidden),
        any_length().map(Op::Show),
        any_length().map(Op::Unreadable),
        short().map(Op::Timer),
    ]);
    let case = gens::tuple((
        case(start, gens::vec(true_story(), 0..=6)),
        // Whether the last rounds are on screen.
        gens::bool(),
        gens::vec(after.clone(), 0..=2),
        gens::vec(after, 1..=3),
    ));
    property(case, |_cx, (case, on_screen, before, after)| {
        let mut world = World::new(case.0, case.1);
        world.play(&[Op::Show(2)]);
        world.play(&case.2);
        while !world.truth.won() {
            let round = if on_screen { Op::Show } else { Op::Hidden }(MIN_ROUND_SECONDS);
            world.play(&[round, Op::Round(world.truth.left >= world.truth.right)]);
        }
        world.play(&before);
        let score = world.tracked();
        let completed = world.shown.len();
        world.complete();
        world.play(&after);
        let ends = world.events_of(kind::MAP_END);
        prop_assert!(ends.len() <= 1, "{ends:?}");
        for e in &ends {
            prop_assert_eq!(e.winner.as_str(), world.leader(), "{e:?}");
            let line = pair_of(e.score.as_ref().unwrap());
            prop_assert!(e.source == "riot" || line == world.truth, "{e:?}");
        }
        let gone = |(_, look): &&(i64, Look)| look.view == View::Hidden;
        let away = world.shown[completed..].iter().take_while(gone).count();
        let match_point = score.left.max(score.right) >= 12 && score.left != score.right;
        prop_assert!(
            !ends.is_empty() || !match_point || away <= 21,
            "{score:?} is still open {away} s after Riot completed the game"
        );
        let (_, body) = world.published().pop().unwrap();
        prop_assert!(ends.is_empty() || body.status == Status::Error, "{body:?}");
    })
    .example((
        (s(12, 5), 0, vec![Op::Pause(TIMEOUT, 30), Op::Stall(180)]),
        false,
        vec![],
        vec![Op::Hidden(60)],
    ))
    .check();
}

// README, "Push contract": `pause` is in the body from the overlay until play returns.
// docs/ledger.md: `pause_since` is the second of the first overlay frame. No score moves in a
// pause, and no map ends. When a replay follows a 30 s timeout at 12-5, vbt wrote `pending_end`
// on its first frame, with the HUD on screen: the pause counted towards the 20 s without one.
#[tear_pbt::test(runs = 40)]
fn a_pause_is_sent_until_play_returns_and_moves_no_score() {
    let op = gens::frequency([
        (4, pause(any_length())),
        (2, any_length().map(Op::Show)),
        (2, any_length().map(Op::Hidden)),
        (1, short().map(Op::Unreadable)),
        (1, short().map(Op::Timer)),
        (1, short().map(Op::Replay)),
        (1, any_length().map(Op::Stall)),
    ]);
    let start = gens::constant_from([s(12, 5), s(5, 3), s(12, 11)]);
    let case = case(start, gens::vec(op.map(|op| vec![op]), 1..=10));
    property(case, |_cx, case| {
        let world = World::played(&case);
        for (second, body) in world.published() {
            prop_assert_eq!(pair_of(&body.score), case.0, "at {second}");
            let i = world.frame_at(second);
            let [(_, before), (_, now)] = world.shown[i.saturating_sub(1)..=i] else {
                continue;
            };
            if before.paused() && now.paused() {
                prop_assert!(!body.pause.is_empty(), "no pause at {second}");
            }
            let hud = |look: Look| !look.paused() && matches!(look.view, View::Hud | View::Replay);
            if hud(before) && hud(now) {
                prop_assert_eq!(body.pause.as_str(), "", "at {second}");
            }
        }
        let ends = world.events_of(kind::PAUSE_END);
        for e in world.events() {
            match e.kind.as_str() {
                kind::PENDING_END => {
                    let back = ends.iter().rfind(|end| end.second <= e.second);
                    prop_assert!(
                        back.is_none_or(|end| e.second - end.second >= 20),
                        "armed at {}, right after {back:?}",
                        e.second
                    );
                }
                kind::PAUSE_START => {
                    let overlay = world
                        .shown
                        .iter()
                        .rev()
                        .skip_while(|(at, _)| *at > e.second)
                        .take_while(|(_, look)| look.paused());
                    prop_assert_eq!(Some(e.pause_since), overlay.map(|(at, _)| *at).last());
                }
                kind::PAUSE_END | kind::PENDING_CLEARED => {}
                other => prop_assert!(false, "{other} while only {:?} was on screen", case.0),
            }
        }
    })
    .example((
        s(12, 5),
        0,
        vec![
            Op::Show(2),
            Op::Pause(TIMEOUT, 30),
            Op::Replay(3),
            Op::Show(2),
        ],
    ))
    .check();
}

// `MapRun::held`: a real round behind a covered plate is sent 5 to 9 s after its second read,
// and until then the score before it goes out as `error`.
#[tear_pbt::test(runs = 25)]
fn a_round_behind_a_covered_plate_is_at_most_nine_seconds_late() {
    let start = gens::constant_from([s(0, 0), s(5, 3), s(11, 5), s(12, 11)]);
    let covered = gens::i64_range(1..=30);
    let case = gens::tuple((start, gens::i64_range(0..=4), covered, gens::bool()));
    property(case, |_cx, (start, phase, covered, left)| {
        let mut world = World::new(start, phase);
        world.play(&[Op::Show(5), Op::Round(left), Op::Unreadable(covered)]);
        let second_read = world.second + 2;
        world.play(&[Op::Show(12)]);
        let published = world.published();
        let sent = published
            .iter()
            .position(|(_, body)| pair_of(&body.score) == world.truth)
            .expect("never sent");
        let late = published[sent].0 - second_read;
        prop_assert!(
            (5..=9).contains(&late),
            "sent {late} s after its second read"
        );
        let (_, before) = &published[sent - 1];
        prop_assert_eq!(
            (pair_of(&before.score), before.status),
            (start, Status::Error)
        );
    })
    .check();
}

// When a tech pause at 5-3 shows two 9 s clips of an earlier map at 2-1, almost two minutes apart,
// vbt sent 2-1 as `ok` for 80 s and as `error` for another 160 s. At 12-5, two clips of an
// opening at 0-0 ended the map that was still being played. The seconds under the overlay counted
// towards the 120 s that a rejected score must stand, but no play passes in a pause: the score
// must stay, and the map must go on.
#[tear_pbt::test(runs = 40)]
fn clips_in_a_pause_do_not_change_the_score() {
    // Less than 120 s of clips in all, each before more of the overlay.
    let clips = gens::vec(
        gens::tuple((
            gens::i64_range(1..=29),
            gens::constant_from([20, 45, 60, 90, 110, 120]),
        )),
        1..=4,
    );
    let case = gens::tuple((
        gens::constant_from([s(5, 3), s(12, 5)]),
        gens::constant_from([s(2, 1), s(0, 0), s(4, 4), s(10, 10)]),
        gens::i64_range(0..=4),
        clips,
    ));
    property(case, |_cx, (start, clip, phase, clips)| {
        let mut world = World::new(start, phase);
        world.play(&[Op::Show(5), Op::Pause(TECH_PAUSE, 30)]);
        for (seconds, overlay) in clips {
            world.play(&[Op::Other(clip, seconds), Op::Pause(TECH_PAUSE, overlay)]);
        }
        world.play(&[Op::Show(60)]);
        for e in world.events() {
            let moved =
                [kind::ROUND, kind::SYNC, kind::RESYNC, kind::MAP_END].contains(&e.kind.as_str());
            prop_assert!(!moved, "{} to {:?} at {}", e.kind, e.score, e.second);
        }
        for (second, body) in world.published() {
            prop_assert_eq!(pair_of(&body.score), start, "sent at {second}");
        }
    })
    .example((s(5, 3), s(2, 1), 0, vec![(9, 110), (9, 60)]))
    .example((s(12, 5), s(0, 0), 0, vec![(9, 110), (9, 60)]))
    .check();
}

// docs/ledger.md, `exact`: `true` means that `score` includes the last round. At 12-5 the plates
// went unread for a round of the trailing team and for the last one, in an ad break or behind a
// cover. Riot completed the game, and the ledger said 13-5 with `exact` `true` for a map that
// ended 13-6. 45 s unread can hold a round that nobody saw, so then `score` stays the last one
// read and `exact` is `false`. With less, only the last round can be missing. A timeout that no
// HUD ended does not explain the seconds: the map went on after it.
#[tear_pbt::test(runs = 40)]
fn an_exact_end_has_the_real_final_score() {
    let case = gens::tuple((
        gens::constant_from([s(12, 5), s(5, 12), s(12, 11), s(13, 12)]),
        gens::i64_range(0..=4),
        // Rounds of the trailing team before the leader closes the map.
        gens::i32_range(0..=2),
        // How long the first round goes unread, whether the stream stalls meanwhile, and whether
        // that begins in a timeout.
        gens::constant_from([1, 10, 30, 45, 100]),
        gens::constant_from([(false, false), (true, false), (true, true)]),
        // Whether each score is on screen for one frame, which confirms nothing. Not in a timeout,
        // and not for the last round alone, which one frame does confirm.
        gens::bool(),
        // Until Riot completes the game.
        gens::i64_range(20..=240),
    ));
    property(
        case,
        |_cx, (start, phase, others, unread, (stalled, paused), glimpsed, lag)| {
            let mut world = World::new(start, phase);
            world.play(&[Op::Show(5)]);
            if paused {
                world.play(&[Op::Pause(TIMEOUT, 30)]);
            }
            let leads = start.left > start.right;
            let mut seconds = unread;
            for round in 0.. {
                if world.truth.won() {
                    break;
                }
                let away = if stalled { Op::Stall } else { Op::Unreadable }(seconds);
                world.play(&[away, Op::Round(leads != (round < others))]);
                if glimpsed && others > 0 && !paused {
                    world.play(&[Op::Show(1)]);
                }
                seconds = unread.max(MIN_ROUND_SECONDS);
            }
            world.play(&[Op::Hidden(lag)]);
            world.complete();
            world.play(&[Op::Hidden(5)]);
            let exact = others == 0 && unread < MIN_ROUND_SECONDS && !paused;
            let score = if exact { world.truth } else { start };
            prop_assert_eq!(
                world
                    .events_of(kind::MAP_END)
                    .iter()
                    .map(|e| (e.exact, pair_of(e.score.as_ref().unwrap())))
                    .collect::<Vec<_>>(),
                [(Some(exact), score)]
            );
            prop_assert_eq!(pair_of(&world.published().pop().unwrap().1.score), score);
        },
    )
    .example((s(12, 5), 0, 1, 45, (true, false), false, 20))
    .example((s(12, 5), 0, 1, 45, (false, false), true, 20))
    .check();
}
