//! `src/db/marks.rs` is the one reader and writer of `pending_marks`
//! (migration 002): what is open, and what a mark means beside its volume's
//! state, is worked out in one place. The scan reads every `src/**/*.rs`'s
//! production text (`tests/common/source_walk.rs`) for the table's name in a
//! string literal, where SQL is; a comment may name it.

#[path = "common/source_walk.rs"]
#[allow(dead_code)]
mod source_walk;
use source_walk::*;

const TABLE: &str = "pending_marks";
const OWNER: &str = "db/marks.rs";

/// The lines of `src`'s production text with the table's name in a string
/// literal.
fn hits(src: &str) -> Vec<usize> {
    let s = src.as_bytes();
    let (mut i, mut found) = (0, Vec::new());
    while i < s.len() {
        match non_code_at(s, i) {
            Some((end, literal)) => {
                if let Some((a, b)) = literal {
                    for (at, _) in src[a..b].match_indices(TABLE) {
                        found.push(1 + src[..a + at].matches('\n').count());
                    }
                }
                i = end;
            }
            None => i += 1,
        }
    }
    found
}

#[test]
fn only_marks_rs_touches_pending_marks() {
    let sources = production_sources();
    let mut elsewhere = Vec::new();
    let mut owners = 0;
    for (file, text) in &sources {
        let found = hits(text);
        if file.trim_start_matches("src/") == OWNER {
            owners = found.len();
        } else {
            elsewhere.extend(found.iter().map(|line| format!("{file}:{line}")));
        }
    }
    assert!(
        elsewhere.is_empty(),
        "read and write the marks through db::marks:\n{}",
        elsewhere.join("\n")
    );
    // The control: the scan reads the owner, and sees its SQL.
    assert!(sources.len() > 100, "the walk read {}", sources.len());
    assert!(owners >= 3, "the scan sees the owner's SQL: {owners}");
}

/// The control on a planted source: a query is seen in each kind of string,
/// a comment and a test module's are not.
#[test]
fn the_scan_sees_a_planted_query() {
    let planted = r##"
// pending_marks in a comment
fn a() { conn.execute("DELETE FROM pending_marks", []); }
fn b() { let sql = r#"SELECT 1
    FROM pending_marks"#; }
#[cfg(test)]
mod tests { fn t() { conn.execute("DELETE FROM pending_marks", []); } }
"##;
    assert_eq!(hits(&production_text(planted)), [3, 5]);
}
