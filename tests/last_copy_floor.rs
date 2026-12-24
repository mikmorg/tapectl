//! The last-copy floor has no exception (ADR-0008 Tier 3; the owner's ruling
//! of 2026-12-23, amending ADR-0012 item 365 Q24): no command gives up a
//! volume that holds the only copy of a version, and no flag, typed word or
//! consent reaches past that. `volume rewrite`, removed in 2.5.0, was the one
//! command that could.
//!
//! The scan reads every production `src/**/*.rs` function (the shared walk,
//! `tests/common/source_walk.rs`) for a write that gives a volume up:
//!
//! - `restate_status(…)` on `StatusTable::Volumes` to `"retired"` or
//!   `"erased"`, or to a status the source does not spell;
//! - `record_cartridge_erased(…)`, which records volumes erased;
//! - an `UPDATE volumes` in SQL that sets `status` to `'retired'`,
//!   `'erased'` or a parameter.
//!
//! The function must read the floor inside its transaction first
//! (`refuse_if_the_floor_moved`), or be named in [`EXEMPT`] with its reason.
//! What the four commands do on a single-copy volume, `--yes` and `--force`
//! given, is `cli::test_support`'s
//! `every_command_that_gives_a_volume_up_refuses_the_only_copy`.

use std::collections::BTreeSet;

#[path = "common/source_walk.rs"]
#[allow(dead_code)]
mod source_walk;
use source_walk::*;

/// `(file, function, why)`: a function that writes one without the floor.
/// Each must still be a hit, so a stale one fails.
const EXEMPT: &[(&str, &str, &str)] = &[
    (
        "destructive/cartridge.rs",
        "record_cartridge_erased",
        "it only writes; every call of it is a hit of its own",
    ),
    (
        "volume/erase.rs",
        "record",
        "`cartridge erase`'s record, after the erase: the erase refuses a volume that is not \
         given up already (`coverage::is_given_up`), so nothing is given up here",
    ),
    (
        "volume/binding.rs",
        "mount_and_record",
        "ADR-0010: the volume's tape is this cartridge, by the chip, and its File 0 is being \
         written over; the row records what is gone",
    ),
    (
        "destructive/volume.rs",
        "apply_unretire",
        "`volume unretire`: from `retired` back to the status it had",
    ),
    (
        "destructive/cartridge.rs",
        "apply_unretire",
        "`cartridge unretire`: from `retired` back to the status it had",
    ),
];

/// The functions that give a volume up behind the floor.
const GUARDED: &[(&str, &str)] = &[
    ("destructive/cartridge.rs", "apply_mark_erased"),
    ("destructive/cartridge.rs", "apply_retire"),
    ("destructive/compact.rs", "apply_finish"),
    ("destructive/volume.rs", "apply_retire"),
];

/// `src` with its comments and literals blanked, byte for byte.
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
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    String::from_utf8(out).expect("code outside literals and comments is ASCII")
}

/// The index just past the bracket that closes the one at `open`.
fn close_of(code: &str, open: usize) -> usize {
    let mut depth = 0;
    for (i, b) in code.bytes().enumerate().skip(open) {
        match b {
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    code.len()
}

/// Every function of `code` with a body: its name and the body's range.
fn functions(code: &str) -> Vec<(String, std::ops::Range<usize>)> {
    let s = code.as_bytes();
    let mut out = Vec::new();
    for (i, _) in code.match_indices("fn ") {
        if i > 0 && is_ident(s[i - 1]) {
            continue;
        }
        let Some((name, mut j)) = ident_at(s, skip_ws(s, i + 3)) else {
            continue;
        };
        // To the body's brace, over the parameters and the return type.
        while j < s.len() && s[j] != b'{' && s[j] != b';' {
            j = if s[j] == b'(' || s[j] == b'[' {
                close_of(code, j)
            } else {
                j + 1
            };
        }
        if s.get(j) == Some(&b'{') {
            out.push((name.to_string(), j..close_of(code, j)));
        }
    }
    out
}

/// The arguments of the call whose `(` is at `open`, as written in `src`.
fn arguments<'a>(src: &'a str, code: &str, open: usize) -> Vec<&'a str> {
    let end = close_of(code, open) - 1;
    let (mut out, mut from, mut i) = (Vec::new(), open + 1, open + 1);
    while i < end {
        match code.as_bytes()[i] {
            b'(' | b'{' | b'[' => {
                i = close_of(code, i);
                continue;
            }
            b',' => {
                out.push(src[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(src[from..end].trim());
    out.retain(|a| !a.is_empty());
    out
}

/// Whether the SQL literal `sql` sets a volume's status to one that gives it
/// up, or to one it does not spell.
fn sql_gives_up(sql: &str) -> bool {
    let sql = sql.replace("\\\n", " ");
    let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(set) = sql.split("UPDATE volumes SET ").nth(1) else {
        return false;
    };
    let set = set.split(" WHERE ").next().unwrap();
    set.split(',').any(|column| {
        column
            .trim()
            .strip_prefix("status")
            .and_then(|rest| rest.trim_start().strip_prefix('='))
            .is_some_and(|to| {
                let to = to.trim();
                to == "'retired'" || to == "'erased'" || !to.starts_with('\'')
            })
    })
}

/// `(function, floored)` of each function of `src` that gives a volume up:
/// `floored` when the floor is read before the first such write in it.
fn scan(src: &str) -> Vec<(String, bool)> {
    let code = code_only(src);
    let mut out = Vec::new();
    for (name, body) in functions(&code) {
        let mut first: Option<usize> = None;
        let mut hit = |at: usize| first = Some(first.map_or(at, |f: usize| f.min(at)));
        for call in ["restate_status(", "record_cartridge_erased("] {
            for (i, _) in code[body.clone()].match_indices(call) {
                let at = body.start + i;
                if call.starts_with("restate") {
                    let args = arguments(src, &code, at + call.len() - 1);
                    if !args[2].contains("StatusTable::Volumes") {
                        continue;
                    }
                    let to = args[4];
                    if to.starts_with('"') && to != "\"retired\"" && to != "\"erased\"" {
                        continue;
                    }
                }
                hit(at);
            }
        }
        let s = src.as_bytes();
        let mut i = body.start;
        while i < body.end {
            match non_code_at(s, i) {
                Some((end, literal)) => {
                    if literal.is_some_and(|(a, b)| sql_gives_up(&src[a..b])) {
                        hit(i);
                    }
                    i = end;
                }
                None => i += 1,
            }
        }
        if let Some(at) = first {
            let floored = code[body.start..at].contains("refuse_if_the_floor_moved(");
            out.push((name, floored));
        }
    }
    out
}

#[test]
fn nothing_gives_a_volume_up_without_reading_the_last_copy_floor() {
    let (mut guarded, mut exempt, mut bare) = (BTreeSet::new(), BTreeSet::new(), Vec::new());
    for (file, src) in production_sources() {
        for (name, floored) in scan(&src) {
            if EXEMPT.iter().any(|(f, n, _)| *f == file && *n == name) {
                exempt.insert((file.clone(), name));
            } else if floored {
                guarded.insert((file.clone(), name));
            } else {
                bare.push(format!("{file}: fn {name}"));
            }
        }
    }
    assert!(
        bare.is_empty(),
        "these give a volume up without `refuse_if_the_floor_moved` before the write \
         (ADR-0008 Tier 3 has no exception):\n{}",
        bare.join("\n")
    );
    let names = |set: &BTreeSet<(String, String)>| -> Vec<(String, String)> {
        set.iter().cloned().collect()
    };
    let expected = |list: Vec<(&str, &str)>| -> Vec<(String, String)> {
        let set: BTreeSet<_> = list
            .into_iter()
            .map(|(f, n)| (f.to_string(), n.to_string()))
            .collect();
        set.into_iter().collect()
    };
    // The positive control: the scan finds each command it is about, and
    // every exemption still names a write.
    assert_eq!(names(&guarded), expected(GUARDED.to_vec()));
    assert_eq!(
        names(&exempt),
        expected(EXEMPT.iter().map(|(f, n, _)| (*f, *n)).collect())
    );
}

/// The floor's two functions take nothing that could waive them, and no
/// consent for an only copy is left.
#[test]
fn the_floor_takes_no_consent() {
    let sources = production_sources();
    let text = |file: &str| -> &str {
        &sources
            .iter()
            .find(|(f, _)| f == file)
            .unwrap_or_else(|| panic!("positive control: {file} was read"))
            .1
    };
    for (file, name, parameters) in [
        ("destructive/impacts.rs", "fn refuse_last_eligible_copy", 4),
        ("destructive/commit.rs", "fn refuse_if_the_floor_moved", 3),
    ] {
        let src = text(file);
        let code = code_only(src);
        let open = code.find(name).expect(name) + name.len();
        let args = arguments(src, &code, open);
        assert_eq!(args.len(), parameters, "{name}: {args:?}");
        assert!(args.iter().all(|a| !a.contains("bool")), "{name}: {args:?}");
    }
    for (file, src) in &sources {
        let code = code_only(src);
        for gone in ["confirm_only_copy", "only_copy_on_staging"] {
            assert!(
                !code.contains(gone),
                "{file} asks consent for an only copy: {gone}"
            );
        }
    }
}

/// The scan sees each shape of the write, and tells the floored from the
/// bare.
#[test]
fn the_scan_finds_each_way_to_give_a_volume_up() {
    let src = r#"
fn by_the_helper() {
    restate_status(tx, act, (StatusTable::Volumes, id, &format!("volume")), was, "retired", x)?;
}
fn floor_after(tx: &T) -> Result<()> {
    restate_status(tx, act, (StatusTable::Volumes, id, "v"), was, "erased", x)?;
    refuse_if_the_floor_moved(tx, act, &[(id, l)])
}
fn by_sql() {
    tx.execute("UPDATE volumes SET mounted = 0, status = 'retired'
                 WHERE id = ?1", [id]);
}
fn by_a_parameter() {
    tx.execute("UPDATE volumes SET status = ?1 WHERE id = ?2", [to, id]);
}
fn by_the_cartridge() {
    record_cartridge_erased(tx, by, c, &volumes, "available", None)?;
}
fn floored() {
    refuse_if_the_floor_moved(tx, act, &[(id, l)])?;
    restate_status(tx, act, (StatusTable::Volumes, id, "v"), was, "retired", x)?;
}
// restate_status(tx, act, (StatusTable::Volumes, id, "v"), was, "retired", x)
fn innocent() {
    restate_status(tx, act, (StatusTable::Cartridges, id, "c"), was, "available", x)?;
    restate_status(tx, act, (StatusTable::Volumes, id, "v"), "retired", "sealed", x)?;
    tx.execute("UPDATE volumes SET status = 'sealed' WHERE status = 'retired'", []);
    tx.execute("UPDATE volumes SET location_id = ?1 WHERE id = ?2", []);
}
"#;
    let found: Vec<(String, bool)> = scan(src);
    let expected = [
        ("by_the_helper", false),
        ("floor_after", false),
        ("by_sql", false),
        ("by_a_parameter", false),
        ("by_the_cartridge", false),
        ("floored", true),
    ]
    .map(|(n, f)| (n.to_string(), f));
    assert_eq!(found, expected);
}
