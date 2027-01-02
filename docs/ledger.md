# Event ledger

`--events-file <path>` appends every tracked change to a JSON-lines file, one object per line. Other
programs read it. The tests check every line the tracker writes against these tables
(`vbt/tests/common/ledger_doc.rs`).

To compare two runs, use `--canonical`: every ledger line carries the wall clock.

## Every line

| Key | Type | Meaning |
| --- | --- | --- |
| `at` | string | wall-clock time, RFC 3339, UTC |
| `second` | int | seconds since the tracker started, or into the file on a replay |
| `kind` | string | see [Kinds](#kinds) |
| `map` | string | map name, `""` when unknown |
| `map_number` | int | game number in the series, `0` when unknown |
| `match_id` | string | Riot's match id, `"unknown"` while Riot lists none (as on every replay), `""` on stream lines and on a pause before the first map |
| `score` | object or null | the tracked score by team code: `LEFT` and `RIGHT` while Riot has not named the teams, as on every replay. On `score_held`, the last corroborated score. `null` on pause, stream and observation lines |
| `winner` | string | team code, `""` when there is none. On `pending_end`, the team at match point |
| `source` | string | see [Sources](#sources), `""` when there is none |
| `held` | bool | the line reports a score that is withheld from publishing until a second look confirms it |

## Some lines

An audit key is also on every other line about a tracked map in a `--shadow` run.

| Key | Type | Kinds | Meaning |
| --- | --- | --- | --- |
| `read_score` | object | `reject`, `score_held`, `score_corroborated`, `score_rollback`, `resync` | the score that was read, by team code |
| `previous_score` | object | `resync` | the score that was replaced |
| `exact` | bool | `map_end` | only when the broadcast never showed the final score. `true`: Riot confirmed the team at match point, and `score` includes the last round. `false`: `score` is the last one seen, because another round can be missing or the team at match point is not known to have won. A round can be missing when the plates went unread for 45 s or more of play before the `pending_end`, or before the next map's start when no end was pending. With `source` `next_map` the winner can be a guess, or `""`. A later `map_end` for the same map corrects it |
| `pause` | string | `pause_start`, `pause_end` | `tech_pause`, `timeout` or `halftime` |
| `pause_since` | int | `pause_start`, `pause_end` | the second of the first overlay frame |
| `reason` | string | `pause_start`, `pause_end` | the overlay's reason, when a template reads one |
| `stream` | string | `stream_connect`, `stream_failed` | the URL |
| `scoreboard` | object | `scoreboard_observation` | `{round_displayed, layout, teams: [{name, score}], players: [{team, name, kda}]}`, left team first. An unread tag is `""`, an unread round or score `null`. A player is listed only when the name and all three numbers were read |
| `riot_state` | string | audit, `map_start`, `map_join`, `sides_corrected`, `frame_observation` | Riot's state for the game at that second: `unstarted`, `inProgress` or `completed`. The three `riot_` keys are absent when Riot lists neither a state nor sides |
| `riot_blue`, `riot_red` | string | audit, `map_start`, `map_join`, `sides_corrected`, `frame_observation` | Riot's team codes by side at that second, `""` when it lists none. They can change later |
| `visual_left`, `visual_right` | string | audit, `frame_observation` | the team tags read on the plates, `""` when unread |
| `left_score`, `right_score` | int or null | audit, `frame_observation` | the plates' scores, `null` when unread. On other lines, the tracked score |
| `video_score` | object or null | audit, `frame_observation` | the same by the tags read, `null` unless both tags and both scores were. Compare results with this one: `score` and `winner` carry Riot's labels |
| `plate_ok` | bool | `frame_observation` | the tags were read as two different teams |
| `left_confidence`, `right_confidence` | float | `frame_observation` | similarity to the best learned tag crop of the two teams, `0` before one is learned |
| `scene` | string | `frame_observation` | `gameplay`, `replay` or `no_hud` |

## Kinds

| Kind | Meaning |
| --- | --- |
| `map_start`, `map_join` | a map is tracked from 0-0, or from a score in progress |
| `round`, `sync` | the score went up by one, or by more behind a hidden HUD |
| `reject` | a read that cannot follow the tracked score |
| `score_held`, `score_corroborated`, `score_rollback` | a suspect score is withheld, then confirmed or taken back |
| `resync` | a steady series of rejected reads replaced the score |
| `pending_end`, `pending_cleared` | the HUD went away at match point, or came back |
| `map_end` | the map is over |
| `sides_corrected` | Riot's teams or sides replaced the run's |
| `pause_start`, `pause_end` | a pause overlay appeared, or play returned after it |
| `stream_connect`, `stream_failed` | a connection was tried, or it failed. One that ends normally writes nothing |
| `scoreboard_observation` | with `--scoreboard-context`: the buy-phase table |
| `frame_observation` | `--shadow` only: what one frame showed |
| `video_accepted` | `--shadow` only: repeats the line before it, with that line's kind as `source`. It follows every `map_start`, `map_join`, `round`, `sync`, `score_corroborated`, `score_rollback` and `resync` that is not `held` |

Without a `map_end`, the last `video_accepted` score is partial.

## Sources

| Source | On | Meaning |
| --- | --- | --- |
| `normal` | `map_end` | the final score was read |
| `riot` | `map_end` | Riot completed the game |
| `next_map` | `map_end` | the next map started first |
| `contender_series`, `contender_stable` | `resync` | the series advanced, or held still |
| `confirmed_held_score` | `score_rollback` | the score before the hold was read again |
| `overlay_gone`, `match_change` | `pause_end` | play returned, or Riot's match changed |
