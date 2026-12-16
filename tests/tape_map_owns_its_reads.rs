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
//!
//! Two spellings go round those names, and the same scan catches them in
//! code ([`scan_by_hand`]): a bounded read of File 0 or the front index by
//! its position written out (`read_file_head(0, ..)`, `read_file_head(3,
//! ..)`, `read_file_head(FRONT_INDEX_POSITION, ..)`), and rule 6's
//! short-seal test written out (a `file_count` held equal, or unequal, to a
//! position plus one, in one statement).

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

/// A bounded read of File 0 or the front index by its position, written
/// out: [`scan_by_hand`]'s name for the hit.
const MAP_FILE_HEAD: &str = "read_file_head(0|3, ..)";

/// Rule 6's short-seal test written out: [`scan_by_hand`]'s name for the hit.
const RULE_6_BY_HAND: &str = "file_count == position + 1";

/// `src` with its comments and literals blanked to spaces, newlines kept,
/// so what is left is code and line numbers hold.
fn code_only(src: &str) -> String {
    let s = src.as_bytes();
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if let Some((end, _)) = non_code_at(s, i) {
            out.extend(
                s[i..end]
                    .iter()
                    .map(|&b| if b == b'\n' { b'\n' } else { b' ' }),
            );
            i = end;
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What the tape map owns written out by hand in `src`'s code (test modules
/// dropped), with its line: a `read_file_head` whose position argument is
/// File 0's or the front index's (`0`, `3`, `FRONT_INDEX_POSITION`), and a
/// statement that holds a `file_count` equal (or unequal) to something plus
/// one (rule 6's short-seal test, `format::ParsedSeal::is_short_seal_at`).
fn scan_by_hand(src: &str) -> Vec<(usize, &'static str)> {
    hand_spellings(&code_only(&production(src).text))
}

/// [`scan_by_hand`] over text already reduced to code.
fn hand_spellings(code: &str) -> Vec<(usize, &'static str)> {
    let s = code.as_bytes();
    let line_of = |at: usize| code[..at].matches('\n').count() + 1;
    let mut hits = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if (i == 0 || !is_ident(s[i - 1])) && is_ident(s[i]) {
            let (word, end) = ident_at(s, i).unwrap();
            if word == "read_file_head" {
                let open = skip_ws(s, end);
                if s.get(open) == Some(&b'(') {
                    let from = open + 1;
                    let to = from
                        + s[from..]
                            .iter()
                            .position(|&b| b == b',' || b == b')')
                            .unwrap_or(s.len() - from);
                    let arg = code[from..to].trim();
                    if matches!(arg, "0" | "3" | "0u32" | "3u32")
                        || arg.ends_with("FRONT_INDEX_POSITION")
                    {
                        hits.push((line_of(i), MAP_FILE_HEAD));
                    }
                }
            } else if word == "file_count" {
                // The statement around it: from the last `;`, `{` or `}`
                // before it to the next one after it.
                let start = code[..i].rfind([';', '{', '}']).map_or(0, |p| p + 1);
                let stop = code[end..]
                    .find([';', '{', '}'])
                    .map_or(code.len(), |p| end + p);
                let statement: String = code[start..stop].split_whitespace().collect();
                let compares = statement.contains("==") || statement.contains("!=");
                let plus_one = statement
                    .match_indices("+1")
                    .any(|(at, _)| !statement[at + 2..].starts_with(|c: char| c.is_ascii_digit()));
                if compares && (plus_one || statement.contains("checked_add(1)")) {
                    hits.push((line_of(i), RULE_6_BY_HAND));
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
                .chain(scan_by_hand(src))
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

/// The negative control for [`scan_by_hand`]: a planted read of File 0 and
/// of the front index by position, and rule 6 written out, are caught, in
/// each spelling; a read at a position the caller holds, the spellings in a
/// comment or a string, a test module, and a `file_count` compared with no
/// plus one, are not.
#[test]
fn the_scan_sees_a_planted_read_of_a_map_file_and_rule_6_by_hand() {
    let planted = r##"
fn a(store: &mut dyn Store, position: u32, seal: &ParsedSeal) -> bool {
    let _ = store.read_file_head(0, CAP, &mut head);
    let _ = store.read_file_head(
        3,
        CAP,
        &mut head,
    );
    let _ = store.read_file_head(tape_map::FRONT_INDEX_POSITION, CAP, &mut head);
    let _ = store.read_file_head(position, CAP, &mut head);
    let _ = store.read_file_head(30, CAP, &mut head);
    // store.read_file_head(0, CAP, &mut head) in a comment
    let _ = "read_file_head(3, CAP, sink)";
    let counts = i64::from(seal.file_count) == i64::from(position) + 1;
    let also = seal.file_count as u32 != position
        + 1;
    let by_add = Some(seal.file_count as u32) == position.checked_add(1);
    let not_rule_6 = seal.file_count == 0 || seal.file_count + 10 > position as i32;
    // seal.file_count == position + 1 in a comment
    counts && also && by_add && not_rule_6
}

#[cfg(test)]
mod tests {
    fn t(store: &mut dyn Store, seal: &ParsedSeal) -> bool {
        let _ = store.read_file_head(0, CAP, &mut head);
        seal.file_count == 4 + 1
    }
}
"##;
    let hits = scan_by_hand(planted);
    let names: Vec<(usize, &str)> = hits.iter().map(|(l, n)| (*l, *n)).collect();
    assert_eq!(
        names,
        [
            (3, MAP_FILE_HEAD),
            (4, MAP_FILE_HEAD),
            (9, MAP_FILE_HEAD),
            (14, RULE_6_BY_HAND),
            (15, RULE_6_BY_HAND),
            (17, RULE_6_BY_HAND),
        ],
        "{hits:?}"
    );
}

/// The positive control for [`scan_by_hand`] on the tree itself: the one
/// spelling of rule 6, `format.rs`'s `is_short_seal_at` (an owner, so not
/// scanned for it), is what the scan sees there, and a bounded read of File
/// 0 written out in `store.rs`'s own tests is seen when its test code is
/// read, not dropped.
#[test]
fn the_scan_sees_rule_6_where_format_spells_it() {
    let tree = tree();
    let source = |file: &str| {
        tree.files
            .iter()
            .find(|(p, _)| rel(p) == file)
            .map(|(_, src)| src.as_str())
            .unwrap_or_else(|| panic!("{file} not walked"))
    };
    let format_hits = scan_by_hand(source("src/volume/format.rs"));
    assert_eq!(
        format_hits
            .iter()
            .filter(|(_, n)| *n == RULE_6_BY_HAND)
            .count(),
        1,
        "is_short_seal_at: {format_hits:?}"
    );
    let store_all = hand_spellings(&code_only(source("src/store.rs")));
    assert!(
        store_all.iter().any(|(_, n)| *n == MAP_FILE_HEAD),
        "store.rs's tests read File 0 by position: {store_all:?}"
    );
    assert!(
        scan_by_hand(source("src/store.rs"))
            .iter()
            .all(|(_, n)| *n != MAP_FILE_HEAD),
        "and only in its test code"
    );
}
