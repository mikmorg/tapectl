//! `policy::coverage` owns every `volumes.status` predicate (ADR-0012's
//! 2026-09-17 amendment, point 1, #96; the 2026-11-26 review's R6; ADR-0015's
//! last section). CLAUDE.md says "never inline either again"; this test is
//! what holds it.
//!
//! The scan reads every `src/**/*.rs` outside `src/policy/coverage.rs`, drops
//! test code, and looks inside Rust string literals (the SQL) for a test of a
//! volume's `status`: `<alias>.status` where the alias is bound to `volumes`
//! in that file (`FROM`/`JOIN volumes <alias>`, or `volumes` itself), a
//! format placeholder's `{alias}.status`, or a bare `status` whose nearest
//! table is `volumes` (or a `{placeholder}` table). A test is the column
//! followed by `=`, `==`, `<>` or `!=` and an operand (`'…'`, `?N`,
//! `{…}`), by `IN (` or `NOT IN (`, or by `IS [NOT] NULL`. The `status` an
//! `UPDATE … SET` writes is a write, not a predicate, and is not matched.
//!
//! Test code is dropped two ways: every `#[cfg(test)]` module with a body
//! (`#[cfg(test)] [pub(..)] mod x { … }`, cut by brace matching, wherever it
//! sits: `volume/write.rs` has production code after an early test module),
//! and every file a `#[cfg(test)] mod x;` declares, with the files those
//! declare in turn. An inline `#[cfg(test)]` on a function is NOT test code
//! for this scan (its body stays scanned).
//!
//! Rust-side comparisons of a status string against a literal are not
//! scanned: a source scan cannot tell which table a variable was read from.
//!
//! The same scan, column `observed_condition`, holds that column's
//! predicates too (`coverage::condition_ok`, `coverage::quarantined`; the
//! module doc of `policy::coverage` names it the sole owner of both
//! columns, #96; review round 1's T11): see the section below.

use std::collections::{BTreeMap, BTreeSet};

#[path = "common/source_walk.rs"]
#[allow(dead_code)]
mod source_walk;
use source_walk::*;

/// A `volumes.status` predicate found outside `policy::coverage`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hit {
    file: String,
    line: usize,
    /// The predicate, rendered as `[qualifier.]status <op> <operand>`.
    predicate: String,
}

/// The explicit exemptions: `(file, predicate, how many, why)`. Each must
/// match exactly that many hits in that file, so a new predicate beside an
/// exempted one still fails, and a stale exemption fails too.
const EXEMPT: &[(&str, &str, usize, &str)] = &[
    // `destructive::restate_status` (ADR-0012 item 331): `UPDATE {table} SET
    // status = ?1 WHERE id = ?2 AND status = ?3`. A guard on a write, not a
    // coverage predicate: it restates the status the caller READ, whatever
    // that was, so the write lands only on the row the question was answered
    // on. It answers no question of what a volume is.
    (
        "src/destructive/commit.rs",
        "status = ?3",
        1,
        "restate_status's guard",
    ),
    // `SealedPending::confirm`'s sealing UPDATE: `UPDATE volumes SET status =
    // 'sealed', … WHERE id = ?1 AND status = 'initialized'`. A guard on a
    // write (the transition it makes), not a coverage predicate.
    (
        "src/volume/session.rs",
        "status = 'initialized'",
        1,
        "confirm's sealing UPDATE guard",
    ),
    // `volume adopt-lost`'s sealing UPDATE: `UPDATE volumes SET status =
    // 'sealed', … WHERE id = ?1 AND status = 'initialized' AND sealed_at IS
    // NULL`. A guard on a write, as above.
    (
        "src/volume/adopt_lost.rs",
        "status = 'initialized'",
        1,
        "adopt-lost's sealing UPDATE guard",
    ),
    // `volume list --status <S>`: the operator's own selector, bound as a
    // parameter. It selects the rows whose status is the one the operator
    // typed; it states no rule of what a volume is, so there is nothing for
    // coverage to own.
    (
        "src/cli/volume.rs",
        "v.status = ?1",
        1,
        "volume list's --status filter",
    ),
    // `report`'s `{unit_alias}.status IN (…)`: a UNIT's status, not a
    // volume's. The placeholder spelling is matched whatever its name.
    (
        "src/cli/report.rs",
        "{unit_alias}.status IN (",
        1,
        "a unit's status",
    ),
];

/// The string literals of `src` (comments skipped): each one's starting
/// line and its content, escapes left as written.
fn literals(src: &str) -> Vec<(usize, &str)> {
    let s = src.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut line) = (0, 1);
    while i < s.len() {
        if let Some((end, lit)) = non_code_at(s, i) {
            if let Some((a, b)) = lit {
                out.push((line + src[i..a].matches('\n').count(), &src[a..b]));
            }
            line += src[i..end].matches('\n').count();
            i = end;
            continue;
        }
        if s[i] == b'\n' {
            line += 1;
        }
        i += 1;
    }
    out
}

// ── The SQL inside a literal ──

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok<'a> {
    Word(&'a str),
    /// A format placeholder, `{name}` or `{}`.
    Hole(&'a str),
    /// A quoted SQL string, `'…'`.
    Quoted(&'a str),
    /// A bound parameter, `?` or `?N`.
    Param(&'a str),
    Punct(&'a str),
}

/// The SQL tokens of one literal, each with its byte offset. A literal's
/// escapes (`\n`, `\"`, a line continuation) are whitespace here.
fn tokens(lit: &str) -> Vec<(usize, Tok<'_>)> {
    let s = lit.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let b = s[i];
        if b.is_ascii_whitespace() || !b.is_ascii() {
            i += 1;
        } else if b == b'\\' {
            // An escape and the character it escapes (`\n` is not `n…`).
            i += 1 + lit[i + 1..].chars().next().map_or(0, char::len_utf8);
        } else if is_ident(b) {
            let end = i + s[i..].iter().take_while(|&&c| is_ident(c)).count();
            out.push((i, Tok::Word(&lit[i..end])));
            i = end;
        } else if b == b'{' {
            let end = s[i..]
                .iter()
                .position(|&c| c == b'}')
                .map_or(s.len(), |p| i + p);
            out.push((i, Tok::Hole(&lit[(i + 1).min(end)..end])));
            i = (end + 1).min(s.len());
        } else if b == b'\'' {
            let end = s[i + 1..]
                .iter()
                .position(|&c| c == b'\'')
                .map_or(s.len(), |p| i + 1 + p);
            out.push((i, Tok::Quoted(&lit[i..(end + 1).min(s.len())])));
            i = end + 1;
        } else if b == b'?' {
            let end = i + 1 + s[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
            out.push((i, Tok::Param(&lit[i..end])));
            i = end;
        } else {
            let two = lit.get(i..i + 2);
            let len = match two {
                Some("<>") | Some("!=") | Some("==") | Some("<=") | Some(">=") => 2,
                _ => 1,
            };
            out.push((i, Tok::Punct(&lit[i..i + len])));
            i += len;
        }
    }
    out
}

fn word_is(t: Option<&(usize, Tok<'_>)>, w: &str) -> bool {
    matches!(t, Some((_, Tok::Word(x))) if x.eq_ignore_ascii_case(w))
}

/// The test that follows a `status` column at token `k + 1`, if any.
fn test_after(toks: &[(usize, Tok<'_>)], k: usize) -> Option<String> {
    match toks.get(k + 1).map(|t| &t.1) {
        Some(Tok::Punct(op)) if ["=", "==", "<>", "!="].contains(op) => {
            match toks.get(k + 2).map(|t| &t.1) {
                Some(Tok::Quoted(v)) | Some(Tok::Param(v)) => Some(format!("{op} {v}")),
                Some(Tok::Hole(v)) => Some(format!("{op} {{{v}}}")),
                _ => None,
            }
        }
        Some(Tok::Word(w)) if w.eq_ignore_ascii_case("in") => {
            matches!(toks.get(k + 2), Some((_, Tok::Punct("(")))).then(|| "IN (".to_string())
        }
        Some(Tok::Word(w)) if w.eq_ignore_ascii_case("not") => (word_is(toks.get(k + 2), "in")
            && matches!(toks.get(k + 3), Some((_, Tok::Punct("(")))))
        .then(|| "NOT IN (".to_string()),
        Some(Tok::Word(w)) if w.eq_ignore_ascii_case("is") => {
            if word_is(toks.get(k + 2), "null") {
                Some("IS NULL".to_string())
            } else if word_is(toks.get(k + 2), "not") && word_is(toks.get(k + 3), "null") {
                Some("IS NOT NULL".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

const NOT_AN_ALIAS: &[&str] = &[
    "where",
    "on",
    "join",
    "left",
    "inner",
    "cross",
    "set",
    "group",
    "order",
    "using",
    "limit",
    "natural",
    "and",
    "or",
    "union",
    "except",
    "intersect",
    "window",
    "values",
    "as",
];

/// The aliases bound to `volumes` anywhere in `lits` (and `volumes` itself).
fn volume_aliases(lits: &[(usize, &str)]) -> BTreeSet<String> {
    let mut out = BTreeSet::from(["volumes".to_string()]);
    for (_, lit) in lits {
        let toks = tokens(lit);
        for k in 1..toks.len() {
            if !(word_is(toks.get(k), "volumes")
                && (word_is(toks.get(k - 1), "from") || word_is(toks.get(k - 1), "join")))
            {
                continue;
            }
            let mut a = k + 1;
            if word_is(toks.get(a), "as") {
                a += 1;
            }
            if let Some((_, Tok::Word(alias))) = toks.get(a) {
                if !NOT_AN_ALIAS.iter().any(|w| alias.eq_ignore_ascii_case(w)) {
                    out.insert(alias.to_ascii_lowercase());
                }
            }
        }
    }
    out
}

/// The table a bare column in `toks` before index `k` reads: the nearest
/// `FROM`/`JOIN`/`UPDATE`/`INTO` before it, with whether a `WHERE` follows
/// that keyword before `k` (an `UPDATE`'s `SET` column is a write).
fn nearest_table<'a>(toks: &[(usize, Tok<'a>)], k: usize) -> Option<(Tok<'a>, bool, bool)> {
    let at = (0..k).rev().find(|&j| {
        ["from", "join", "update", "into"]
            .iter()
            .any(|w| word_is(toks.get(j), w))
    })?;
    let table = toks.get(at + 1)?.1.clone();
    let update = word_is(toks.get(at), "update");
    let where_after = (at..k).any(|j| word_is(toks.get(j), "where"));
    Some((table, update, where_after))
}

/// Every `volumes.status` predicate in `src` (the whole file's text; test
/// code is dropped here).
fn scan_source(file: &str, src: &str) -> Vec<Hit> {
    scan_column(file, src, "status")
}

/// Every predicate on the `volumes` column `column` in `src`, matched as
/// [`scan_source`] matches `status` (test code dropped).
fn scan_column(file: &str, src: &str, column: &str) -> Vec<Hit> {
    let prod = production(src);
    let lits = literals(&prod.text);
    let aliases = volume_aliases(&lits);
    let mut hits = Vec::new();
    for (n, (line, lit)) in lits.iter().enumerate() {
        let toks = tokens(lit);
        for k in 0..toks.len() {
            if !word_is(toks.get(k), column) {
                continue;
            }
            let Some(test) = test_after(&toks, k) else {
                continue;
            };
            let qualified = k >= 2 && matches!(toks[k - 1].1, Tok::Punct("."));
            let qualifier = if qualified {
                match &toks[k - 2].1 {
                    Tok::Word(a) if aliases.contains(&a.to_ascii_lowercase()) => {
                        Some(a.to_string())
                    }
                    Tok::Hole(h) => Some(format!("{{{h}}}")),
                    _ => continue,
                }
            } else {
                // A bare column: the table it reads, from this literal or,
                // when this literal names none, the literals just before it
                // (a query split across `format!` arguments).
                let mut found = nearest_table(&toks, k);
                if found.is_none() {
                    for (l, prev) in lits[..n].iter().rev() {
                        if line - l > 40 {
                            break;
                        }
                        let pt = tokens(prev);
                        if let Some((t, u, _)) = nearest_table(&pt, pt.len()) {
                            found = Some((t, u, true));
                            break;
                        }
                    }
                }
                match found {
                    Some((Tok::Word(t), update, where_after))
                        if t.eq_ignore_ascii_case("volumes") =>
                    {
                        if update && !where_after {
                            continue;
                        }
                    }
                    Some((Tok::Hole(_), update, where_after)) => {
                        if update && !where_after {
                            continue;
                        }
                    }
                    _ => continue,
                }
                None
            };
            let offset = toks[k].0;
            hits.push(Hit {
                file: file.to_string(),
                line: line + lit[..offset].matches('\n').count(),
                predicate: match qualifier {
                    Some(q) => format!("{q}.{column} {test}"),
                    None => format!("{column} {test}"),
                },
            });
        }
    }
    hits
}

const COVERAGE: &str = "src/policy/coverage.rs";

/// Every `volumes.status` hit outside coverage, with how many files and
/// lines were scanned.
fn scan_tree(tree: &Tree) -> (Vec<Hit>, usize, usize) {
    scan_tree_for(tree, "status")
}

/// Every hit on the `volumes` column `column` outside coverage, with how
/// many files and lines were scanned.
fn scan_tree_for(tree: &Tree, column: &str) -> (Vec<Hit>, usize, usize) {
    let (mut hits, mut files, mut lines) = (Vec::new(), 0, 0);
    for (path, src) in &tree.files {
        if rel(path) == COVERAGE || tree.test_only.contains(path) {
            continue;
        }
        files += 1;
        lines += production(src)
            .text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count();
        hits.extend(scan_column(&rel(path), src, column));
    }
    (hits, files, lines)
}

#[test]
fn no_volumes_status_predicate_outside_policy_coverage() {
    let tree = tree();
    let (hits, files, lines) = scan_tree(&tree);
    // Positive control (b): the scan searched the tree, not nothing.
    assert!(files > 150, "scanned only {files} files");
    assert!(lines > 100_000, "scanned only {lines} non-blank lines");

    let mut by_exemption: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    let mut found = Vec::new();
    for hit in &hits {
        match EXEMPT
            .iter()
            .find(|(f, p, _, _)| *f == hit.file && *p == hit.predicate)
        {
            Some((f, p, _, _)) => *by_exemption.entry((f, p)).or_default() += 1,
            None => found.push(format!("{}:{}: {}", hit.file, hit.line, hit.predicate)),
        }
    }
    for (f, p, count, why) in EXEMPT {
        let seen = by_exemption.get(&(*f, *p)).copied().unwrap_or(0);
        assert_eq!(
            seen, *count,
            "exemption {f} `{p}` ({why}) expects {count} hit(s), the scan saw {seen}: \
             a new predicate beside it, or a stale exemption"
        );
    }
    assert!(
        found.is_empty(),
        "a volumes.status predicate outside policy::coverage (ADR-0012 2026-09-17 point 1, \
         #96): ask a coverage helper, or add one there named for what it means.\n{}",
        found.join("\n")
    );
}

/// Positive control (a): a planted predicate is seen, in each spelling the
/// scan matches; and what it must not match, it does not.
#[test]
fn the_scan_sees_a_planted_predicate_in_each_spelling() {
    let planted = r##"
fn a(conn: &Connection) {
    conn.query_row("SELECT COUNT(*) FROM volumes v WHERE v.status = 'sealed'", [], f);
    conn.query_row("SELECT 1 FROM writes w CROSS JOIN volumes vol ON vol.id = w.volume_id
                    WHERE vol.status NOT IN ('retired', 'erased')", [], f);
    conn.query_row("SELECT 1 FROM volumes WHERE volumes.status IN ('active')", [], f);
    conn.query_row("SELECT COUNT(*) FROM volumes WHERE status = 'sealed'", [], f);
    conn.query_row(r#"SELECT label FROM volumes AS x WHERE x.status <> ?1"#, [], f);
    let sql = format!("SELECT 1 FROM volumes v WHERE {alias}.status = 'sealed'");
    conn.execute("UPDATE volumes SET status = 'retired' WHERE id = ?1 AND status = 'sealed'", []);
    conn.query_row("SELECT 1 FROM volumes v WHERE v.sealed_at IS NULL AND v.status IS NOT NULL", [], f);
    conn.query_row("SELECT 1 FROM volumes WHERE status IS NULL", [], f);
    conn.query_row("SELECT 1 FROM volumes v WHERE v.status != 'erased' OR v.status == 'active'", [], f);
    let s = format!("SELECT 1 FROM volumes v WHERE v.status = {wanted}");
    tx.execute(&format!("UPDATE {table} SET status = ?1 WHERE id = ?2 AND status = ?3"), p);
    let from = "SELECT COUNT(*) FROM volumes";
    let sql = format!("{from} WHERE status = 'sealed'");
}
#[cfg(test)]
fn inline_test_helper(conn: &Connection) {
    conn.query_row("SELECT 1 FROM volumes WHERE status = 'initialized'", [], f);
}
#[cfg(test)]
mod tests {
    fn t() { conn.query_row("SELECT 1 FROM volumes v WHERE v.status = 'erased'", [], f); }
}
fn after_the_test_module(conn: &Connection) {
    let q = "SELECT 1 FROM volumes v WHERE v.status = 'active'";
}
"##;
    let got: Vec<String> = scan_source("planted.rs", planted)
        .into_iter()
        .map(|h| format!("{}: {}", h.line, h.predicate))
        .collect();
    assert_eq!(
        got,
        [
            "3: v.status = 'sealed'",
            "5: vol.status NOT IN (",
            "6: volumes.status IN (",
            "7: status = 'sealed'",
            "8: x.status <> ?1",
            "9: {alias}.status = 'sealed'",
            // The SET is a write; the WHERE is a guard, matched.
            "10: status = 'sealed'",
            "11: v.status IS NOT NULL",
            "12: status IS NULL",
            "13: v.status != 'erased'",
            "13: v.status == 'active'",
            // A placeholder operand.
            "14: v.status = {wanted}",
            // A placeholder table (`restate_status`'s shape): the SET is a
            // write, the WHERE's bare column is matched.
            "15: status = ?3",
            // A literal naming no table reads the one just before it.
            "17: status = 'sealed'",
            // An inline #[cfg(test)] fn stays scanned.
            "21: status = 'initialized'",
            // Production after a test module is scanned; the module is not.
            "28: v.status = 'active'",
        ],
    );

    let not_predicates = r##"
// FROM volumes v WHERE v.status = 'sealed'
/* SELECT 1 FROM volumes WHERE status = 'sealed' */
fn b(conn: &Connection) {
    conn.execute("UPDATE volumes SET status = 'sealed' WHERE id = ?1", []);
    let msg = "the volume's status is untouched (`volumes.status = \"retired\"`)";
    conn.query_row("SELECT status FROM volumes WHERE id = ?1", [], f);
    conn.query_row("SELECT 1 FROM writes w JOIN volumes v ON v.id = w.volume_id
                    WHERE w.status = 'completed'", [], f);
    conn.query_row("SELECT 1 FROM units u WHERE u.status = 'active'", [], f);
    let c = '"'; let d = '{';
}
"##;
    assert_eq!(scan_source("not.rs", not_predicates), Vec::<Hit>::new());
}

/// Positive control (c): pointed at `policy::coverage` itself, the scan sees
/// the helpers' real predicates, so the matcher works on real code.
#[test]
fn the_scan_sees_the_helpers_in_policy_coverage() {
    let src = std::fs::read_to_string(crate_root().join(COVERAGE)).unwrap();
    let hits = scan_source(COVERAGE, &src);
    let predicates: BTreeSet<&str> = hits.iter().map(|h| h.predicate.as_str()).collect();
    for expected in [
        // `eligible`
        "{alias}.status = 'sealed'",
        // `status_in` and `status_not_in`
        "{volume_alias}.status IN (",
        "{volume_alias}.status NOT IN (",
        // `is_sealed_but_unconfirmed`, a bare column in a FROM volumes query
        "status <> 'sealed'",
    ] {
        assert!(
            predicates.contains(expected),
            "coverage.rs: `{expected}` not seen; saw {predicates:?}"
        );
    }
    // The scan stops at coverage.rs's own test module.
    let prod = production(&src).text;
    assert!(prod.contains("pub fn eligible("));
    assert!(!prod.contains("fn setup_unit_with_deposit("));
}

/// The walk reaches production code past an early test module, and treats a
/// test-only file's own `#[path]` modules as test-only.
#[test]
fn the_walk_keeps_production_after_a_test_module_and_drops_test_files() {
    let tree = tree();
    let write = &tree.files[&crate_root().join("src/volume/write.rs")];
    let prod = production(write).text;
    // `shared_place_log` is a #[cfg(test)] module at the middle of the file.
    assert!(!prod.contains("pub(crate) mod shared_place_log"));
    assert!(prod.contains("fn plan_span_set("));
    assert!(prod.contains("fn find_staged_data("));
    assert!(!prod.contains("fn find_staged_data_returns_units_in_name_order"));
    assert_eq!(
        prod.lines().count(),
        write.lines().count(),
        "line numbers hold"
    );
    for f in [
        "src/volume/span_proofs.rs",
        "src/volume/range_carry_proofs.rs",
        "src/volume/compression_proofs.rs",
        "src/volume/restore/fixture.rs",
        "src/staging/tar_stage_tests.rs",
    ] {
        assert!(
            tree.test_only.contains(&crate_root().join(f)),
            "{f} should be test-only: {:?}",
            tree.test_only
        );
    }
    assert!(!tree
        .test_only
        .contains(&crate_root().join("src/volume/write.rs")));
}

// ── A volume's observed condition (review round 1, T11) ──
//
// `policy::coverage` owns every `volumes.observed_condition` predicate as it
// owns `status` (ADR-0012's 2026-09-17 amendment, #242: quarantine lives in
// that column; #96): `condition_ok` and `quarantined` render it. The scan is
// the one above, asked of the column `observed_condition`: an
// `UPDATE … SET observed_condition = …` is a write and is not matched, a
// `SELECT … observed_condition` column is not a test.

/// The explicit exemptions of the condition scan: `(file, predicate, how
/// many, why)`, held as [`EXEMPT`] is. None today.
const EXEMPT_CONDITION: &[(&str, &str, usize, &str)] = &[];

#[test]
fn no_volumes_observed_condition_predicate_outside_policy_coverage() {
    let tree = tree();
    let (hits, files, lines) = scan_tree_for(&tree, "observed_condition");
    // Positive control (b): the scan searched the tree, not nothing.
    assert!(files > 150, "scanned only {files} files");
    assert!(lines > 100_000, "scanned only {lines} non-blank lines");

    let mut by_exemption: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    let mut found = Vec::new();
    for hit in &hits {
        match EXEMPT_CONDITION
            .iter()
            .find(|(f, p, _, _)| *f == hit.file && *p == hit.predicate)
        {
            Some((f, p, _, _)) => *by_exemption.entry((f, p)).or_default() += 1,
            None => found.push(format!("{}:{}: {}", hit.file, hit.line, hit.predicate)),
        }
    }
    for (f, p, count, why) in EXEMPT_CONDITION {
        let seen = by_exemption.get(&(*f, *p)).copied().unwrap_or(0);
        assert_eq!(
            seen, *count,
            "condition exemption {f} `{p}` ({why}) expects {count} hit(s), the scan saw \
             {seen}: a new predicate beside it, or a stale exemption"
        );
    }
    assert!(
        found.is_empty(),
        "a volumes.observed_condition predicate outside policy::coverage (ADR-0012 \
         2026-09-17 amendment, #96): ask coverage::condition_ok's callers or \
         coverage::quarantined, or add a helper there named for what it means.\n{}",
        found.join("\n")
    );
}

/// Positive control (a) of the condition scan: a planted predicate is seen
/// in each spelling; writes, selected columns and message text are not.
#[test]
fn the_condition_scan_sees_a_planted_predicate_in_each_spelling() {
    let planted = r##"
fn a(conn: &Connection) {
    conn.query_row("SELECT COUNT(*) FROM volumes v WHERE v.observed_condition = 'quarantined'", [], f);
    conn.query_row("SELECT 1 FROM cartridge_volumes cv JOIN volumes v ON v.id = cv.volume_id
                    WHERE cv.cartridge_id = ?1 AND v.observed_condition <> 'ok'", [], f);
    conn.query_row("SELECT 1 FROM volumes WHERE observed_condition IN ('quarantined')", [], f);
    let sql = format!("SELECT 1 FROM volumes v WHERE {alias}.observed_condition = 'ok'");
    conn.execute("UPDATE volumes SET observed_condition = 'ok' WHERE id = ?1 AND observed_condition = ?2", []);
}
#[cfg(test)]
mod tests {
    fn t() { q("SELECT 1 FROM volumes v WHERE v.observed_condition = 'quarantined'"); }
}
"##;
    let got: Vec<String> = scan_column("planted.rs", planted, "observed_condition")
        .into_iter()
        .map(|h| format!("{}: {}", h.line, h.predicate))
        .collect();
    assert_eq!(
        got,
        [
            "3: v.observed_condition = 'quarantined'",
            "5: v.observed_condition <> 'ok'",
            "6: observed_condition IN (",
            "7: {alias}.observed_condition = 'ok'",
            // The SET is a write; the WHERE is a guard, matched.
            "8: observed_condition = ?2",
        ],
    );

    let not_predicates = r##"
// FROM volumes v WHERE v.observed_condition = 'quarantined'
fn b(conn: &Connection) {
    conn.execute("UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1", []);
    conn.query_row("SELECT status, observed_condition FROM volumes WHERE id = ?1", [], f);
    conn.query_row("SELECT v.status, v.observed_condition, {eligible_expr} FROM volumes v
                    WHERE v.id = ?1", [], f);
    let m = format!("volume \"{label}\" is sealed but its observed_condition is \"{condition}\"");
}
"##;
    assert_eq!(
        scan_column("not.rs", not_predicates, "observed_condition"),
        Vec::<Hit>::new()
    );
}

/// Positive control (c) of the condition scan: pointed at
/// `policy::coverage` itself, it sees the helpers' real predicates.
#[test]
fn the_condition_scan_sees_the_helpers_in_policy_coverage() {
    let src = std::fs::read_to_string(crate_root().join(COVERAGE)).unwrap();
    let predicates: BTreeSet<String> = scan_column(COVERAGE, &src, "observed_condition")
        .into_iter()
        .map(|h| h.predicate)
        .collect();
    for expected in [
        // `condition_ok`
        "{volume_alias}.observed_condition = 'ok'",
        // `quarantined`
        "{volume_alias}.observed_condition <> 'ok'",
    ] {
        assert!(
            predicates.contains(expected),
            "coverage.rs: `{expected}` not seen; saw {predicates:?}"
        );
    }
}

// ── The span in progress: a `range` row on a sealed volume (item 343) ──
//
// `policy::coverage` owns, besides every `volumes.status` predicate, the
// predicate "a `range` row on a sealed volume" (`coverage::sealed_range`)
// and the owed run built on it (ADR-0012 item 343, candidate 1; question
// Q7's answer (a)). Four modules once derived it by hand, and fixes
// 2b4ce900, 7cf787f5 and 6c9b5581 each brought one copy back into line.
//
// The volume half alone (`v.status = 'sealed'`) is held by the scan above,
// and `coverage::sealed_range_holder` is private to coverage. What is left
// to hold is the `range` half asked of a volume outside coverage: a test
// `<alias>.status = 'range'` (or a bare `status = 'range'`) in a literal
// that also names `'sealed'` or reads the `volumes` table (`FROM`/`JOIN
// volumes`): a `range` row's volume asked about in raw SQL, whatever helper
// fills its volume half. A `range` test that never reaches a volume
// (`stage clean`'s release rule, `adopt-lost`'s promotion through
// `every_slice_on_sealed_volume_sql`) is another question and is not
// matched; `IN ('completed', 'range')` (a write that holds slices) is not
// matched either.

/// The explicit exemptions of the range scan: `(file, predicate, how many,
/// why)`, held as [`EXEMPT`] is.
const EXEMPT_RANGE: &[(&str, &str, usize, &str)] = &[
    // `report`'s `range_holdings_by_unit`: which IN-SERVICE tape holds which
    // part of a current version, for the operator's listing. Not the span in
    // progress (sealed, whatever its condition): a different question, and
    // its volume half is `coverage::in_service`.
    (
        "src/cli/report.rs",
        "w.status = 'range'",
        1,
        "report's range holdings by unit",
    ),
    // `slice_holders::other_copies_of_version`: `w.status = 'range'` as a
    // selected column and a sort key (is this holder a range?), not a
    // filter; its volumes are asked through `coverage::in_service` and
    // `coverage::holds_bytes_to_verify`.
    (
        "src/volume/slice_holders.rs",
        "w.status = 'range'",
        2,
        "other_copies_of_version's range column and sort key",
    ),
    // `audit`'s `verify_age_sql` (the per-slice full-readback date): whether the
    // set has a range on an ELIGIBLE volume, so its date is read slice by
    // slice. A copy question (`coverage::eligible`), not the span in progress.
    (
        "src/cli/audit.rs",
        "rw.status = 'range'",
        1,
        "the full-readback date's range on an eligible volume",
    ),
    // `audit`'s `span_in_progress_findings`, its missing-slice half: is the
    // slice `ml` written on a sealed volume, by a completed write or a range
    // (the promotion rule's question, `coverage::index_holder` for the
    // volume). The span itself is `coverage::sealed_range`; this one
    // statement is pinned by `tests/catalog_budget.rs`.
    (
        "src/cli/audit.rs",
        "qw.status = 'range'",
        1,
        "span_in_progress_findings' slice-on-a-sealed-volume test",
    ),
    // `volume::recorded::recorded_ranges` and `keep_together` (moved out of
    // write.rs, A5): the ranges the
    // volume LABELLED here holds (no status asked), and the chain of ranges
    // on ELIGIBLE volumes that make one copy across tapes (item 134, a copy
    // question, `coverage::eligible`). Not the span in progress.
    (
        "src/volume/recorded.rs",
        "w.status = 'range'",
        3,
        "recorded_ranges and keep_together: ranges by label and the copy chain",
    ),
];

/// Every `range` test of a write asked of a volume in `src` (test code
/// dropped): see the section's comment.
fn scan_ranges(file: &str, src: &str) -> Vec<Hit> {
    let prod = production(src);
    let lits = literals(&prod.text);
    let reads_volumes = |toks: &[(usize, Tok<'_>)]| {
        toks.iter().enumerate().any(|(k, (_, t))| {
            matches!(t, Tok::Word(w) if w.eq_ignore_ascii_case("volumes"))
                && k > 0
                && (word_is(toks.get(k - 1), "from") || word_is(toks.get(k - 1), "join"))
        })
    };
    let mut hits = Vec::new();
    for (n, &(line, lit)) in lits.iter().enumerate() {
        let toks = tokens(lit);
        let mut asks_a_volume = reads_volumes(&toks)
            || toks
                .iter()
                .any(|(_, t)| matches!(t, Tok::Quoted(q) if *q == "'sealed'"));
        // A fragment naming no table of its own (a `WHERE` built apart, as
        // `audit`'s `span_where` was) reads the query of the literals just
        // before it, as the scan above reads a bare column.
        if !asks_a_volume && nearest_table(&toks, toks.len()).is_none() {
            for (l, prev) in lits[..n].iter().rev() {
                if line - l > 40 {
                    break;
                }
                if reads_volumes(&tokens(prev)) {
                    asks_a_volume = true;
                    break;
                }
            }
        }
        if !asks_a_volume {
            continue;
        }
        for k in 0..toks.len() {
            if !word_is(toks.get(k), "status") {
                continue;
            }
            let range = matches!(toks.get(k + 1), Some((_, Tok::Punct("=" | "=="))))
                && matches!(toks.get(k + 2), Some((_, Tok::Quoted("'range'"))));
            if !range {
                continue;
            }
            let qualifier =
                (k >= 2 && matches!(toks[k - 1].1, Tok::Punct("."))).then(|| {
                    match &toks[k - 2].1 {
                        Tok::Word(a) => a.to_string(),
                        Tok::Hole(h) => format!("{{{h}}}"),
                        _ => String::new(),
                    }
                });
            let offset = toks[k].0;
            hits.push(Hit {
                file: file.to_string(),
                line: line + lit[..offset].matches('\n').count(),
                predicate: match qualifier {
                    Some(q) => format!("{q}.status = 'range'"),
                    None => "status = 'range'".to_string(),
                },
            });
        }
    }
    hits
}

#[test]
fn no_range_on_a_volume_outside_policy_coverage() {
    let tree = tree();
    let (mut hits, mut files) = (Vec::new(), 0);
    for (path, src) in &tree.files {
        if rel(path) == COVERAGE || tree.test_only.contains(path) {
            continue;
        }
        files += 1;
        hits.extend(scan_ranges(&rel(path), src));
    }
    // Positive control (b): the scan searched the tree, not nothing.
    assert!(files > 150, "scanned only {files} files");

    let mut by_exemption: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    let mut found = Vec::new();
    for hit in &hits {
        match EXEMPT_RANGE
            .iter()
            .find(|(f, p, _, _)| *f == hit.file && *p == hit.predicate)
        {
            Some((f, p, _, _)) => *by_exemption.entry((f, p)).or_default() += 1,
            None => found.push(format!("{}:{}: {}", hit.file, hit.line, hit.predicate)),
        }
    }
    for (f, p, count, why) in EXEMPT_RANGE {
        let seen = by_exemption.get(&(*f, *p)).copied().unwrap_or(0);
        assert_eq!(
            seen, *count,
            "range exemption {f} `{p}` ({why}) expects {count} hit(s), the scan saw {seen}: \
             a new predicate beside it, or a stale exemption"
        );
    }
    assert!(
        found.is_empty(),
        "a `range` row asked of a volume outside policy::coverage (ADR-0012 item 343): \
         ask coverage::sealed_range, has_sealed_range, owed_run or \
         sealed_ranges_adjoining, or add a helper there named for what it means.\n{}",
        found.join("\n")
    );
}

/// Positive control (a) of the range scan: a planted span-in-progress test
/// is seen in each spelling, raw and through a helper's placeholder; what
/// asks no volume, and test code, is not.
#[test]
fn the_range_scan_sees_a_planted_span_in_progress() {
    let planted = r##"
fn a(conn: &Connection) {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM writes w JOIN volumes v ON v.id = w.volume_id
                    WHERE w.stage_set_id = ?1 AND w.status = 'range' AND v.status = 'sealed')", [], f);
    let sql = format!("SELECT 1 FROM writes w JOIN volumes v ON v.id = w.volume_id
                       WHERE w.status = 'range' AND {}", coverage::index_holder("v"));
    let s = format!("SELECT 1 FROM writes WHERE status = 'range' AND volume_id IN
                     (SELECT id FROM volumes WHERE {sealed})");
    let t = "SELECT 1 FROM writes w WHERE w.status == 'range' AND w.volume_id = 'sealed'";
    let span = "FROM writes w CROSS JOIN volumes v ON v.id = w.volume_id";
    let span_where = format!("w.status = 'range' AND {sealed}", sealed = index_holder("v"));
}
#[cfg(test)]
mod tests {
    fn t() { q("SELECT 1 FROM writes w JOIN volumes v WHERE w.status = 'range'"); }
}
"##;
    let got: Vec<String> = scan_ranges("planted.rs", planted)
        .into_iter()
        .map(|h| format!("{}: {}", h.line, h.predicate))
        .collect();
    assert_eq!(
        got,
        [
            "4: w.status = 'range'",
            "6: w.status = 'range'",
            "7: status = 'range'",
            "9: w.status = 'range'",
            // A fragment reads the query of the literal before it.
            "11: w.status = 'range'",
        ]
    );

    let not_spans = r##"
// SELECT 1 FROM writes w JOIN volumes v WHERE w.status = 'range' AND v.status = 'sealed'
fn b(conn: &Connection) {
    conn.query_row("SELECT 1 FROM writes w WHERE w.stage_set_id = ?1 AND w.status = 'range'", [], f);
    conn.query_row("SELECT 1 FROM writes w JOIN volumes v ON v.id = w.volume_id
                    WHERE w.status IN ('completed', 'range')", [], f);
    let s = format!("SELECT 1 FROM writes w WHERE w.status = 'range' AND {}", every_slice("w"));
    conn.query_row("SELECT 1 FROM writes w JOIN volumes v ON v.id = w.volume_id
                    WHERE w.status <> 'range'", [], f);
}
"##;
    assert_eq!(scan_ranges("not.rs", not_spans), Vec::<Hit>::new());
}

// ── The writes side: "this write holds slices" (T2-6) ──
//
// `writes.status IN ('completed','range')` is one intent, "the write's
// slices count". `coverage::holds_slices` (and its bare, negated and
// value spellings) name it; no other file spells the pair of statuses
// together, in either order, so there is no exemption list. What a
// whole-copy `= 'completed'` means is not scanned: each of those is a
// different, deliberate question.

/// The one literal the pair may stay in: RECOVERY.md's sqlite3 query is
/// text for an operator reading a tape without tapectl, pinned byte for byte
/// by `tests/on_tape_golden.rs`; it is documentation, not a predicate tapectl
/// runs, and the helpers' spelling (`'completed','range'`) would move the
/// pinned bytes. (file, hits it must show)
const HOLDS_SLICES_TEXT: (&str, usize) = ("src/volume/layout.rs", 1);

/// Every string literal of `src`'s production text that lists `'completed'`
/// and `'range'` side by side (either order, any whitespace), as
/// `line: text`.
fn scan_holds_slices_literal(src: &str) -> Vec<String> {
    let prod = production(src);
    let mut out = Vec::new();
    for (line, lit) in literals(&prod.text) {
        let toks = tokens(lit);
        for k in 0..toks.len() {
            let (Tok::Quoted(a), Some((_, Tok::Punct(","))), Some((_, Tok::Quoted(b)))) =
                (&toks[k].1, toks.get(k + 1), toks.get(k + 2))
            else {
                continue;
            };
            if matches!(
                (*a, *b),
                ("'completed'", "'range'") | ("'range'", "'completed'")
            ) {
                out.push(format!(
                    "{}: {a}, {b}",
                    line + lit[..toks[k].0].matches('\n').count()
                ));
            }
        }
    }
    out
}

/// Every production line of `src` that spells `"completed"` and `"range"`
/// (double-quoted, the Rust twin of the SQL pair) side by side, as `line: text`.
fn scan_holds_slices_rust(src: &str) -> Vec<String> {
    production(src)
        .text
        .lines()
        .enumerate()
        .filter(|(_, l)| {
            !l.trim_start().starts_with("//")
                && l.contains("\"completed\"")
                && l.contains("\"range\"")
        })
        .map(|(i, l)| format!("{}: {}", i + 1, l.trim()))
        .collect()
}

#[test]
fn no_rust_holds_slices_status_pair_outside_policy_coverage() {
    let tree = tree();
    let (mut found, mut files) = (Vec::new(), 0);
    for (path, src) in &tree.files {
        if rel(path) == COVERAGE || tree.test_only.contains(path) {
            continue;
        }
        files += 1;
        for hit in scan_holds_slices_rust(src) {
            found.push(format!("{}:{hit}", rel(path)));
        }
    }
    assert!(files > 150, "scanned only {files} files");
    assert!(
        found.is_empty(),
        "the \"completed\"/\"range\" pair outside policy::coverage (A1): use \
         coverage::status_holds_slices.\n{}",
        found.join("\n")
    );
}

/// Positive control: the planted Rust twins are seen; comments, test code
/// and one status alone are not.
#[test]
fn the_rust_holds_slices_scan_sees_a_planted_pair() {
    let planted = r##"
fn a(s: &str) -> bool { s == "completed" || s == "range" }
fn b(s: &str) -> bool { s != "range" && s != "completed" }
"##;
    assert_eq!(scan_holds_slices_rust(planted).len(), 2);
    let not_it = r##"
// s == "completed" || s == "range"
fn c(s: &str) -> bool { s == "completed" }
#[cfg(test)]
mod tests {
    fn t(s: &str) -> bool { s == "completed" || s == "range" }
}
"##;
    assert!(scan_holds_slices_rust(not_it).is_empty());
}

#[test]
fn no_holds_slices_status_pair_outside_policy_coverage() {
    let tree = tree();
    let (mut found, mut files) = (Vec::new(), 0);
    for (path, src) in &tree.files {
        if rel(path) == COVERAGE || tree.test_only.contains(path) {
            continue;
        }
        files += 1;
        let hits = scan_holds_slices_literal(src);
        if rel(path) == HOLDS_SLICES_TEXT.0 {
            assert_eq!(
                hits.len(),
                HOLDS_SLICES_TEXT.1,
                "the recovery guide's query text moved: {hits:?}"
            );
            continue;
        }
        for hit in hits {
            found.push(format!("{}:{hit}", rel(path)));
        }
    }
    // Positive control (b): the scan searched the tree, not nothing.
    assert!(files > 150, "scanned only {files} files");
    assert!(
        found.is_empty(),
        "the `completed`/`range` pair outside policy::coverage (T2-6): use \
         coverage::holds_slices, holds_slices_bare, lacks_slices or holds_slices_value.\n{}",
        found.join("\n")
    );
}

/// Positive control (a): the planted pair is seen in each spelling, and
/// test code, comments and one status alone are not.
#[test]
fn the_holds_slices_scan_sees_a_planted_pair() {
    let planted = r##"
fn a(conn: &Connection) {
    conn.query_row("SELECT 1 FROM writes w WHERE w.status IN ('completed', 'range')", [], f);
    conn.query_row("SELECT 1 FROM writes WHERE status IN ('completed','range')", [], f);
    conn.query_row("SELECT 1 FROM writes w WHERE w.status NOT IN ('range' ,
                    'completed')", [], f);
    conn.query_row("SELECT CASE WHEN ?4 IN ('completed', 'range') THEN 1 END", [], f);
}
"##;
    let got = scan_holds_slices_literal(planted);
    assert_eq!(got.len(), 4, "{got:?}");
    assert!(got[0].starts_with("3: "), "{got:?}");

    let not_it = r##"
// w.status IN ('completed', 'range')
fn b(conn: &Connection) {
    conn.query_row("SELECT 1 FROM writes w WHERE w.status = 'completed'", [], f);
    conn.query_row("SELECT 1 FROM writes w WHERE w.status IN ('completed', 'failed')", [], f);
}
#[cfg(test)]
mod tests {
    fn t() { f("w.status IN ('completed', 'range')"); }
}
"##;
    assert_eq!(scan_holds_slices_literal(not_it), Vec::<String>::new());
}
