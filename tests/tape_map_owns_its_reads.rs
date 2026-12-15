//! The tape map (`src/volume/tape_map.rs`) owns the bounded reads of the
//! small files a reader learns a volume's map from, and the one spelling of
//! `volume-format-v3.md` §1.2 rule 6 (ADR-0012 items 343 and 344): above the
//! store, no other module reads File 0, the front index or the seal bounded
//! (`read_small`, `read_small_bytes`), finds a seal (`locate_seal`), parses a
//! front index it read (`parse_front_index`, `parse_front_index_document`),
//! or asks rule 6's short-seal test (`is_short_seal_at`). This test holds it,
//! the way `coverage_owns_volume_status` holds coverage's predicates.
//!
//! The scan reads every `src/**/*.rs` but the owners (the map; `store.rs`,
//! which defines the reads and `locate_seal` and whose `confirm` chain walk
//! sits below the map; `format.rs`, the grammar), drops test code with the
//! shared walk (`tests/common/source_walk.rs`), and looks for each banned
//! name as a whole identifier in code: a call, a path call, or an import.
//! Comments, string literals and a `fn NAME` definition are not hits. A hit
//! with a reason to stay is named in [`EXEMPT`], with its exact count, so a
//! stale entry fails too.

use std::collections::BTreeMap;

#[path = "common/source_walk.rs"]
#[allow(dead_code)]
mod source_walk;
use source_walk::*;

/// The names only the owners use.
const BANNED: &[&str] = &[
    "locate_seal",
    "is_short_seal_at",
    "read_small",
    "read_small_bytes",
    "parse_front_index",
    "parse_front_index_document",
];

/// The modules that own the banned names, not scanned for them.
const OWNERS: &[&str] = &[
    "src/volume/tape_map.rs",
    "src/store.rs",
    "src/volume/format.rs",
];

/// `(file, name, count, why)`: each hit outside the owners with a reason to
/// stay, at its exact count.
const EXEMPT: &[(&str, &str, usize, &str)] = &[(
    "src/volume/build.rs",
    "parse_front_index",
    1,
    "validates the front index it generated, on the staging disk, before a write: no tape read",
)];

/// Each banned name used in `src`'s code (test modules dropped), with its
/// line: whole identifiers outside comments and literals, a `fn NAME`
/// definition excepted.
fn scan_source(src: &str) -> Vec<(usize, &'static str)> {
    let text = production(src).text;
    let s = text.as_bytes();
    let mut hits = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if let Some((end, _)) = non_code_at(s, i) {
            i = end;
            continue;
        }
        if (i == 0 || !is_ident(s[i - 1])) && is_ident(s[i]) {
            let (word, end) = ident_at(s, i).unwrap();
            if let Some(name) = BANNED.iter().find(|b| **b == word) {
                if !defined_at(s, i) {
                    let line = text[..i].matches('\n').count() + 1;
                    hits.push((line, *name));
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }
    hits
}

/// Whether the identifier at `i` is a function's name in its definition:
/// `fn` before it, whitespace between.
fn defined_at(s: &[u8], i: usize) -> bool {
    let mut j = i;
    while j > 0 && s[j - 1].is_ascii_whitespace() {
        j -= 1;
    }
    j >= 2 && &s[j - 2..j] == b"fn" && (j == 2 || !is_ident(s[j - 3]))
}

/// Every hit outside the owners, by file, and the files scanned.
fn scan_tree(tree: &Tree) -> (Vec<(String, usize, &'static str)>, Vec<String>) {
    let (mut hits, mut scanned) = (Vec::new(), Vec::new());
    for (path, src) in &tree.files {
        let file = rel(path);
        if OWNERS.contains(&file.as_str()) || tree.test_only.contains(path) {
            continue;
        }
        hits.extend(
            scan_source(src)
                .into_iter()
                .map(|(line, name)| (file.clone(), line, name)),
        );
        scanned.push(file);
    }
    (hits, scanned)
}

#[test]
fn no_bounded_read_or_rule_6_outside_the_tape_map() {
    let (hits, scanned) = scan_tree(&tree());
    assert!(scanned.len() > 100, "the walk scanned {scanned:?}");
    let mut by_exemption: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    let mut unexplained = Vec::new();
    for (file, line, name) in &hits {
        match EXEMPT.iter().find(|(f, n, _, _)| f == file && n == name) {
            Some((f, n, _, _)) => *by_exemption.entry((f, n)).or_default() += 1,
            None => unexplained.push(format!("{file}:{line}: {name}")),
        }
    }
    assert!(
        unexplained.is_empty(),
        "read File 0, the front index or the seal through src/volume/tape_map.rs, and ask \
         rule 6 there (tape_map::accepts); a hit that must stay needs an EXEMPT entry with \
         its reason:\n{}",
        unexplained.join("\n")
    );
    for (file, name, count, why) in EXEMPT {
        assert_eq!(
            by_exemption.get(&(*file, *name)).copied().unwrap_or(0),
            *count,
            "EXEMPT ({file}, {name}) is stale: {why}"
        );
    }
}

/// The negative control: a planted read in each spelling is caught, and
/// what is not a use is not.
#[test]
fn the_scan_sees_a_planted_read_in_each_spelling() {
    let planted = r##"
use crate::store::{read_small, Store};

fn a(store: &mut dyn Store) {
    let _ = crate::store::locate_seal(store, 9);
    let _ = read_small_bytes(store, 0, "ID thunk");
}

#[cfg(test)]
mod early {
    fn t(store: &mut dyn Store) {
        let _ = crate::store::locate_seal(store, 9);
        seal.is_short_seal_at(3);
    }
}

fn b(seal: &ParsedSeal) -> bool {
    // read_small(store, 0) in a comment, and "locate_seal" in a string
    let _ = r#"parse_front_index(raw)"#;
    let _ = judge_seal_by_both_plans;
    seal.is_short_seal_at(3)
}

fn read_small(store: &mut dyn Store) {}

#[cfg(test)]
mod other_name {
    fn u() {
        let _ = format::parse_front_index_document(raw);
    }
}

fn c(raw: &str) {
    let _ = format::parse_front_index(raw);
}
"##;
    let hits = scan_source(planted);
    let names: Vec<&str> = hits.iter().map(|(_, n)| *n).collect();
    assert_eq!(
        names,
        [
            "read_small",
            "locate_seal",
            "read_small_bytes",
            "is_short_seal_at",
            "parse_front_index",
        ],
        "{hits:?}"
    );
}

/// The positive control: the same scanner over the map itself finds what
/// the map owns, and the walk reached the map's last readers.
#[test]
fn the_scan_sees_the_reads_in_the_tape_map() {
    let tree = tree();
    let map = tree
        .files
        .iter()
        .find(|(p, _)| rel(p) == "src/volume/tape_map.rs")
        .map(|(_, src)| src)
        .expect("the tape map");
    let hits = scan_source(map);
    let count = |name: &str| hits.iter().filter(|(_, n)| *n == name).count();
    assert_eq!(
        count("is_short_seal_at"),
        2,
        "accepts and judge_located_seal: {hits:?}"
    );
    for name in [
        "locate_seal",
        "read_small",
        "read_small_bytes",
        "parse_front_index_document",
    ] {
        assert!(count(name) >= 1, "{name}: {hits:?}");
    }
    let (_, scanned) = scan_tree(&tree);
    for reader in [
        "src/volume/session.rs",
        "src/volume/write.rs",
        "src/volume/verify.rs",
        "src/volume/adopt_lost.rs",
    ] {
        assert!(scanned.iter().any(|f| f == reader), "{reader} not scanned");
    }
}
