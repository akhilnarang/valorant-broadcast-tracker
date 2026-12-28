//! Holds ledger lines to the tables of `docs/ledger.md`.

use serde_json::{Map, Value};
use vbt::tracker::kind::VIDEO_ACCEPTED;

const DOC: &str = include_str!("../../../docs/ledger.md");

/// The table rows under `heading`, split at `|`: the first column is cell 1.
pub fn table(heading: &str) -> Vec<Vec<&'static str>> {
    DOC.split("\n## ")
        .find(|section| section.starts_with(heading))
        .unwrap_or_else(|| panic!("docs/ledger.md has no section {heading:?}"))
        .lines()
        .filter(|line| line.starts_with("| `"))
        .map(|line| line.split('|').collect())
        .collect()
}

/// The names in backticks in a table cell.
pub fn names(cell: &str) -> Vec<&str> {
    cell.split('`').skip(1).step_by(2).collect()
}

/// Panics unless the tables have the line's kind and, for that kind, its source and each of
/// its keys with the type of its value.
pub fn check(line: &Map<String, Value>, shadow: bool) {
    let lists = |cell, name| names(cell).contains(&name);
    let is_kind = |name| table("Kinds").iter().any(|row| lists(row[1], name));
    let [mut kind, source] = ["kind", "source"].map(|key| line[key].as_str().unwrap_or_default());
    assert!(is_kind(kind), "docs/ledger.md has no kind {kind:?}");
    if kind == VIDEO_ACCEPTED {
        let repeats = table("Kinds")
            .iter()
            .any(|row| lists(row[1], kind) && lists(row[2], source));
        assert!(
            repeats,
            "docs/ledger.md does not say that {kind} repeats {source:?}"
        );
        kind = source;
    } else {
        let sources: Vec<&str> = table("Sources")
            .iter()
            .filter(|row| lists(row[2], kind))
            .flat_map(|row| names(row[1]))
            .collect();
        assert!(
            sources.contains(&source) || (sources.is_empty() && source.is_empty()),
            "docs/ledger.md has no source {source:?} on {kind}"
        );
    }
    let [mut keys, some] = ["Every line", "Some lines"].map(table);
    keys.extend(
        some.into_iter()
            .filter(|row| lists(row[3], kind) || (shadow && row[3].contains("audit"))),
    );
    for (key, value) in line {
        let row = keys
            .iter()
            .find(|row| lists(row[1], key))
            .unwrap_or_else(|| panic!("docs/ledger.md has no {key:?} on {kind}"));
        let types = row[2].trim();
        assert!(
            types.split(" or ").any(|name| match name {
                "string" => value.is_string(),
                "int" => value.is_i64(),
                "float" => value.is_f64(),
                "bool" => value.is_boolean(),
                "object" => value.is_object(),
                "null" => value.is_null(),
                _ => false,
            }),
            "docs/ledger.md says that {key:?} is {types}, and on {kind} it is {value}"
        );
    }
    let read = keys.iter().any(|row| lists(row[1], "read_score"));
    assert_eq!(
        line.contains_key("read_score"),
        read,
        "read_score on {kind}"
    );
}
