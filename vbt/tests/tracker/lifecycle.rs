//! Properties of the maps of a series, over generated broadcasts. As in `scores.rs`, the maps are
//! played as drawn frames into the real `Tracker::step`, and the assertions are on the ledger's
//! events and on the bodies handed to the publisher. Riot's answers come late, vbt can restart,
//! and a map's start, its last rounds or all of it can be missing from the broadcast.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tear_pbt::prelude::*;
use vbt::tracker::game_state::{COMPLETED, IN_PROGRESS};
use vbt::tracker::{Event, ScoreMap, Status, TagReader, Tracker, kind};
use vbt_vision::frame::Frame;
use vbt_vision::learned::Crops;
use vbt_vision::templates::Templates;

use crate::common::*;
use crate::scores::{FRAMES, LEFT, RIGHT, View, property, s, sides};

const TEAMS: [&str; 2] = [LEFT, RIGHT];
/// The maps in the order they are played, and one that no series reaches.
const MAPS: [&str; 6] = ["Ascent", "Lotus", "Haven", "Split", "Abyss", "Sunset"];

#[derive(Clone, Copy, Debug, PartialEq, Arbitrary)]
enum Restart {
    #[arbitrary(weight = 16)]
    No,
    /// In the break before the map.
    #[arbitrary(weight = 3)]
    Break,
    /// While the third to last score on screen is up.
    Late,
}

/// How one map goes, and what of it is on screen.
#[derive(Clone, Debug, Arbitrary)]
struct Map {
    /// The team that wins, and the one on the left plate, as indexes of `TEAMS`.
    #[arbitrary(with = gens::usize_range(0..=1))]
    winner: usize,
    #[arbitrary(with = gens::usize_range(0..=1))]
    left: usize,
    /// The loser's rounds. From 12 on the map goes to overtime.
    #[arbitrary(with = gens::constant_from([5, 0, 10, 11, 12, 13, 14]))]
    lost: usize,
    /// The loser wins the first round of each pair, so it can reach match point first.
    #[arbitrary(with = gens::bool())]
    comeback: bool,
    /// How many of the last rounds a cut hides. A map last seen below 11 rounds is not
    /// expected to end, so without overtime it is two at most.
    #[arbitrary(with = gens::constant_from([0, 0, 1, 2, 3, 3]))]
    hidden: usize,
    /// How long the 0-0 is on screen.
    #[arbitrary(with = gens::constant_from([90, 90, 90, 90, 30, 0]))]
    opening: i64,
    /// Whether the strip can be read at 0-0. Later it always can.
    #[arbitrary(with = gens::bool_with_prob(0.75))]
    strip: bool,
    #[arbitrary(with = gens::bool_with_prob(0.9))]
    on_screen: bool,
    restart: Restart,
    /// Seconds from the map's end until Riot completes the game, and from then until it lists the
    /// next one in progress. Riot has been 2 to 5 minutes late.
    #[arbitrary(with = gens::i64_range(0..=330))]
    completed: i64,
    #[arbitrary(with = gens::i64_range(0..=150))]
    next: i64,
}

/// 13-5 with all of it on screen but the strip at 0-0, and a Riot that is never late.
const PLAIN: Map = Map {
    winner: 0,
    left: 0,
    lost: 5,
    comeback: false,
    hidden: 0,
    opening: 90,
    strip: false,
    on_screen: true,
    restart: Restart::No,
    completed: 0,
    next: 0,
};

#[derive(Clone, Debug, Arbitrary)]
struct Series {
    #[arbitrary(with = gens::constant_from([3, 5]))]
    best_of: usize,
    /// Whether the backend knows the map order.
    #[arbitrary(with = gens::bool())]
    veto: bool,
    #[arbitrary(with = gens::vec(Map::arbitrary(), 5))]
    maps: Vec<Map>,
}

/// Reads the tags of both teams, the one with this index on the left plate.
struct Tags(usize);

impl TagReader for Tags {
    fn read(&self, _: &Frame, _: [&str; 2]) -> [String; 2] {
        [TEAMS[self.0].into(), TEAMS[1 - self.0].into()]
    }
}

/// One vbt process.
struct Vbt {
    since: i64,
    tracker: Tracker,
    recognizer: FixedPairRecognizer,
    publisher: FakePublisher,
    events: Arc<Mutex<Vec<Event>>>,
}

/// A series that was played, with every process that watched it.
struct Broadcast {
    series: Series,
    riot: FakeRiot,
    second: i64,
    /// The second from which Riot lists a game in a state.
    listed: Vec<(i64, i64, &'static str)>,
    /// The second from which a map is on air, up to its number.
    on_air: Vec<(i64, i64)>,
    /// The second, the map's number and the score of every frame with a HUD.
    shown: Vec<(i64, i64, ScoreMap)>,
    /// The final scores, by the index of the team.
    finals: Vec<[i32; 2]>,
    processes: Vec<Vbt>,
}

fn by_team(score: [i32; 2]) -> ScoreMap {
    ScoreMap::from([(LEFT.into(), score[0]), (RIGHT.into(), score[1])])
}

impl Broadcast {
    fn play(series: Series) -> Broadcast {
        let mut air = Broadcast {
            riot: test_tracker().1,
            second: 0,
            listed: vec![(0, 1, IN_PROGRESS)],
            on_air: Vec::new(),
            shown: Vec::new(),
            finals: Vec::new(),
            processes: Vec::new(),
            series,
        };
        let maps = air.series.maps.clone();
        {
            let mut state = air.riot.get();
            (state.live, state.event) = (true, true);
            state.best_of = air.series.best_of as i64;
            for (number, map) in (1..).zip(&maps) {
                state
                    .sides
                    .insert(number, sides(TEAMS[map.left], TEAMS[1 - map.left]));
            }
        }
        air.start_vbt();
        for (number, map) in (1..).zip(&maps) {
            let mut pair = [map.winner, 1 - map.winner];
            if map.comeback {
                pair.reverse();
            }
            let rest = 13.max(map.lost + 2) - map.lost;
            let winners = [pair.repeat(map.lost), vec![map.winner; rest]].concat();
            let seen = winners.len() - map.hidden.min(if map.lost < 12 { 2 } else { 3 });

            air.on_air.push((air.second, number));
            if map.restart == Restart::Break {
                air.start_vbt();
            }
            let mut score = [0, 0];
            air.show(None, 150 - map.opening);
            air.show(Some((map, score)), map.opening);
            for (round, winner) in winners.into_iter().enumerate() {
                score[winner] += 1;
                if round + 3 == seen && map.restart == Restart::Late {
                    air.show(Some((map, score)), 20);
                    air.start_vbt();
                    air.show(Some((map, score)), 50);
                } else if round >= seen {
                    air.show(None, 70);
                } else if (3..seen - 3).contains(&round) {
                    // Nothing is new in the middle of a map, so the stream stalls through it.
                    air.second += 70;
                } else {
                    air.show(Some((map, score)), 70);
                }
            }
            air.finals.push(score);
            let completed = air.second + map.completed;
            air.listed.push((completed, number, COMPLETED));
            let decided = air.decided(completed);
            if !decided {
                // At the latest when the next map's third round is on screen.
                let next = (completed + map.next).min(air.second + 330);
                air.listed.push((next, number + 1, IN_PROGRESS));
            }
            air.show(None, 40);
            if decided {
                // A 0-0 HUD after the match, once Riot has credited the last map.
                air.second += 330;
                air.on_air.push((air.second, number + 1));
                air.show(Some((map, [0, 0])), 30);
                break;
            }
        }
        air
    }

    fn start_vbt(&mut self) {
        let riot = Box::new(self.riot.clone());
        let mut tracker = Tracker::new(Templates::default(), None, riot, None, None);
        tracker.plates = Some(Crops::open(None).unwrap());
        if self.series.veto {
            let order = &MAPS[..self.series.best_of];
            tracker.map_order = Some(Box::new(FakeMapOrder::new(&[("match", order)])));
        }
        let (recognizer, publisher) = script(&mut tracker);
        self.processes.push(Vbt {
            since: self.second,
            events: capture(&mut tracker),
            tracker,
            recognizer,
            publisher,
        });
    }

    /// The same picture for some seconds: a HUD with the score by team, or none. Two frames in a
    /// row, and then only the ones on which the recognizer always runs.
    fn show(&mut self, hud: Option<(&Map, [i32; 2])>, seconds: i64) {
        let hud = hud.filter(|(map, _)| map.on_screen);
        let from = self.second;
        for second in (from..from + seconds).filter(|at| *at < from + 2 || at % 5 == 0) {
            self.second = second;
            self.update_riot();
            let number = self.number_at(second);
            let vbt = self.processes.last_mut().unwrap();
            vbt.publisher.get().current_second = second;
            if let Some((map, score)) = hud {
                let mut read = vbt.recognizer.get();
                read.pair = s(score[map.left], score[1 - map.left]);
                let strip = map.strip || score != [0, 0];
                read.map = if strip { MAPS[number as usize - 1] } else { "" }.into();
                vbt.tracker.tag_reader = Some(Box::new(Tags(map.left)));
                self.shown.push((second, number, by_team(score)));
            }
            let view = hud.map_or(View::Hidden, |_| View::Hud);
            vbt.tracker.step(second, &FRAMES[view as usize]);
        }
        self.second = from + seconds;
    }

    fn update_riot(&self) {
        let mut state = self.riot.get();
        for (_, game, listed) in self.listed.iter().filter(|(at, ..)| *at <= self.second) {
            state.states.insert(*game, (*listed).into());
        }
        let running = state
            .states
            .iter()
            .find(|(_, listed)| *listed == IN_PROGRESS);
        state.game = running.map_or(0, |(game, _)| *game);
        state.wins = by_team(self.wins_at(self.second));
    }

    /// The maps Riot has credited to each team.
    fn wins_at(&self, second: i64) -> [i32; 2] {
        let mut wins = [0, 0];
        for (number, score) in (1..).zip(&self.finals) {
            wins[usize::from(score[1] > score[0])] +=
                i32::from(self.lists(second, number, COMPLETED));
        }
        wins
    }

    fn decided(&self, second: i64) -> bool {
        self.wins_at(second)
            .iter()
            .any(|won| *won as usize > self.series.best_of / 2)
    }

    fn lists(&self, second: i64, number: i64, state: &str) -> bool {
        let listed = |(at, game, listed): &(i64, i64, &str)| {
            *at <= second && (*game, *listed) == (number, state)
        };
        self.listed.iter().any(listed)
    }

    /// The number of the map on air.
    fn number_at(&self, second: i64) -> i64 {
        let on_air = self.on_air.iter().rfind(|(at, _)| *at <= second);
        on_air.unwrap().1
    }

    /// The processes that gave every map its number, with their events. Neither the screen nor
    /// Riot always tells it: `a_map_starts_under_its_own_number` says when they do.
    fn numbered(&self) -> impl Iterator<Item = (&Vbt, Vec<Event>)> {
        let all = self
            .processes
            .iter()
            .map(|vbt| (vbt, vbt.events.lock().unwrap().clone()));
        all.filter(|(_, events)| starts(events).all(|e| e.map_number == self.number_at(e.second)))
    }
}

fn starts(events: &[Event]) -> impl Iterator<Item = &Event> {
    events
        .iter()
        .filter(|e| [kind::MAP_START, kind::MAP_JOIN].contains(&e.kind.as_str()))
}

// docs/ledger.md: `map_number` is the game number in the series, `map_end` says that the map is
// over, and only a guessed or missing winner gets a second one. `Tracker::process_frame`: a start
// never goes back to a game that was tracked, and a 0-0 HUD after the match starts nothing.
#[tear_pbt::test(runs = 25)]
fn every_map_starts_and_ends_once() {
    property(Series::arbitrary(), |_cx, series| {
        let air = Broadcast::play(series);
        for (_, events) in air.numbered() {
            let mut started: Vec<&Event> = Vec::new();
            let mut ended: BTreeMap<i64, &Event> = BTreeMap::new();
            for e in &events {
                match e.kind.as_str() {
                    kind::MAP_START | kind::MAP_JOIN => {
                        let later =
                            |old: &&Event| old.map_number < e.map_number && old.map != e.map;
                        prop_assert!(started.iter().all(later), "{e:?} after {started:?}");
                        prop_assert!(!air.decided(e.second), "{e:?} after the match");
                        started.push(e);
                    }
                    kind::MAP_END => {
                        if let Some(old) = ended.insert(e.map_number, e) {
                            let sources = (old.source.as_str(), e.source.as_str());
                            prop_assert_eq!(sources, ("next_map", "riot"), "{old:?}, then {e:?}");
                            prop_assert!(old.winner != e.winner, "{old:?}, then {e:?}");
                        }
                    }
                    _ => prop_assert!(!ended.contains_key(&e.map_number), "{e:?} after its end"),
                }
            }
        }
    })
    .check();
}

// docs/ledger.md: `map_number` is the game number in the series. The strip gives it by its place in
// the series map order, and otherwise Riot by the game it lists in progress, or by the one before
// it that it lists as completed. When vbt restarted after map 1, and Riot had completed game 1 but
// not started game 2, map 2 began as map 1: its 0-0 and 1-0 replaced map 1's final score as `ok`.
// When nothing of map 2 was on screen after a cut hid the end of map 1, map 3 began as map 2,
// though its strip named it. That was so when Riot had completed game 2, and when it had not yet.
#[tear_pbt::test(runs = 40)]
fn a_map_starts_under_its_own_number() {
    let unseen = |completed, next| Series {
        best_of: 3,
        veto: true,
        maps: vec![
            Map { hidden: 2, ..PLAIN },
            Map {
                winner: 1,
                on_screen: false,
                completed,
                next,
                ..PLAIN
            },
            Map {
                strip: true,
                ..PLAIN
            },
        ],
    };
    property(Series::arbitrary(), |_cx, series| {
        let air = Broadcast::play(series);
        for vbt in &air.processes {
            for e in starts(&vbt.events.lock().unwrap()) {
                let number = air.number_at(e.second);
                let named = air.series.veto && air.series.maps[number as usize - 1].strip;
                let after = air.lists(e.second, number - 1, COMPLETED);
                if named || after || air.lists(e.second, number, IN_PROGRESS) {
                    let own = (number, MAPS[number as usize - 1]);
                    prop_assert_eq!((e.map_number, e.map.as_str()), own, "{e:?}");
                }
            }
        }
    })
    .example(Series {
        best_of: 3,
        veto: true,
        maps: vec![
            Map { next: 150, ..PLAIN },
            Map {
                restart: Restart::Break,
                ..PLAIN
            },
        ],
    })
    .example(unseen(90, 150))
    .example(unseen(150, 0))
    .check();
}

// docs/ledger.md, `map_end`: `normal` means that the final score was read. With `next_map` the
// winner can be a guess or missing, and a later line corrects it. So once Riot has credited the
// game, the last line names the team that won it.
#[tear_pbt::test(runs = 40)]
fn the_last_map_end_names_the_team_that_won() {
    property(Series::arbitrary(), |_cx, series| {
        let air = Broadcast::play(series);
        for (vbt, events) in air.numbered() {
            let last = starts(&events).last().map(|e| e.map_number);
            for number in starts(&events).map(|e| e.map_number) {
                // A restart came before the end of this map or before Riot's credit.
                let restarted = vbt.since < air.processes.last().unwrap().since;
                if restarted && Some(number) == last {
                    continue;
                }
                let score = air.finals[number as usize - 1];
                let ends: Vec<_> = events
                    .iter()
                    .filter(|e| e.kind == kind::MAP_END && e.map_number == number)
                    .collect();
                for e in ends.iter().filter(|e| e.source == "normal") {
                    prop_assert_eq!(e.score.clone(), Some(by_team(score)), "{e:?}");
                }
                let Some(end) = ends.last() else {
                    // Below match point only the next map ends a map whose last rounds were hidden.
                    prop_assert!(
                        Some(number) == last && air.series.maps[number as usize - 1].hidden > 1,
                        "{number} never ended"
                    );
                    continue;
                };
                // While the next map is off the air Riot can credit both, and nothing tells which
                // team won this one.
                let next = air.series.maps.get(number as usize);
                if end.winner.is_empty() && next.is_some_and(|next| !next.on_screen) {
                    continue;
                }
                let winner = TEAMS[usize::from(score[1] > score[0])];
                prop_assert_eq!(end.winner.as_str(), winner, "{end:?}");
            }
        }
    })
    .check();
}

// The next map's rounds must not go to the map before it, as in KRU-TLV on 2026-10-28. When a cut
// hid the last two rounds of a map at 11-5 and the next map's 0-0, vbt sent the next map's 1-1 as
// `ok` for the old one, and closed that with 2-1, though the strip named the next map all along.
// The same happened when a whole map in between was not on screen.
// README, "Push contract": `ok` means that a read of the map has matched within 90 s.
#[tear_pbt::test(runs = 30)]
fn a_map_takes_only_its_own_scores() {
    property(Series::arbitrary(), |_cx, series| {
        let air = Broadcast::play(series);
        for (vbt, events) in air.numbered() {
            for e in &events {
                if [kind::ROUND, kind::SYNC, kind::RESYNC].contains(&e.kind.as_str()) {
                    prop_assert_eq!(e.map_number, air.number_at(e.second), "{e:?}");
                }
            }
            for (second, body) in vbt.publisher.published() {
                let read = |(at, number, score): &(i64, i64, ScoreMap)| {
                    (second - 90..=second).contains(at)
                        && (*number, score) == (body.map_number, &body.score)
                };
                prop_assert!(
                    body.status == Status::Error || air.shown.iter().any(read),
                    "{body:?} at {second}"
                );
            }
        }
    })
    .example(Series {
        best_of: 3,
        veto: true,
        maps: vec![
            Map { hidden: 2, ..PLAIN },
            Map {
                winner: 1,
                on_screen: false,
                completed: 330,
                ..PLAIN
            },
            Map {
                opening: 0,
                ..PLAIN
            },
        ],
    })
    .check();
}

// README, "Known limits": a vbt that starts mid-map joins after 60 s of corroborated reads. It then
// has the number and the score of the map on air.
#[tear_pbt::test(runs = 15)]
fn a_start_mid_map_joins_the_map_on_air() {
    let late = Series::arbitrary().map(|mut series| {
        for map in &mut series.maps {
            (map.on_screen, map.restart) = (true, Restart::Late);
        }
        series
    });
    property(late, |_cx, series| {
        let air = Broadcast::play(series);
        for vbt in &air.processes[1..] {
            let events = vbt.events.lock().unwrap();
            let e = starts(&events).next().expect("never joined");
            let after = e.second - vbt.since;
            prop_assert!((60..=65).contains(&after), "{e:?} after {after} s");
            let (_, number, score) = air.shown.iter().rfind(|(at, ..)| *at <= e.second).unwrap();
            prop_assert_eq!(
                (e.kind.as_str(), e.map_number, e.score.as_ref()),
                (kind::MAP_JOIN, *number, Some(score)),
                "{e:?}"
            );
        }
    })
    .check();
}
