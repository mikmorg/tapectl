//! Review 15 UX2-3/UX2-9 (ADR-0012 item 212: "all of it is pretty-printed"):
//! a command's JSON reaches stdout through `render::print_json`, the one
//! emitter, so no document comes out compact and no site renders it its own
//! way. This scan holds it: in production code (test modules and test-only
//! files dropped, `common/source_walk.rs`), no `print!`/`println!` call
//! outside `src/render.rs` mentions `serde_json`.
//!
//! What it cannot see: a JSON document built as a string elsewhere and then
//! printed by a plain `println!("{text}")`. The positive control below
//! proves the scan finds the shape it looks for.

#[path = "common/source_walk.rs"]
#[allow(dead_code)]
mod source_walk;
use source_walk::*;

/// Each `print!`/`println!` call in `text` whose argument list mentions
/// `serde_json`, as `(line, the call's first line)`.
fn json_prints(text: &str) -> Vec<(usize, String)> {
    let mut hits = Vec::new();
    let bytes = text.as_bytes();
    let mut at = 0;
    while let Some(found) = text[at..].find("print") {
        let start = at + found;
        at = start + 5;
        // A macro call: `print!(` or `println!(`, not part of a longer name.
        if start > 0 && is_ident(bytes[start - 1]) {
            continue;
        }
        let rest = &text[start..];
        let open = if rest.starts_with("println!(") {
            start + "println!(".len()
        } else if rest.starts_with("print!(") {
            start + "print!(".len()
        } else {
            continue;
        };
        // The argument list, parentheses matched.
        let mut depth = 1;
        let mut end = open;
        while end < bytes.len() && depth > 0 {
            match bytes[end] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            end += 1;
        }
        if text[open..end].contains("serde_json") {
            let line = text[..start].matches('\n').count() + 1;
            let first = text[start..]
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            hits.push((line, first));
        }
    }
    hits
}

#[test]
fn every_json_document_is_printed_by_render_print_json() {
    let mut found = Vec::new();
    let mut scanned = 0;
    for (path, text) in production_sources() {
        if path == "render.rs" {
            continue;
        }
        scanned += 1;
        for (line, call) in json_prints(&text) {
            found.push(format!("src/{path}:{line}: {call}"));
        }
    }
    assert!(scanned > 100, "the walk found only {scanned} files");
    assert!(
        found.is_empty(),
        "JSON printed outside render::print_json (use crate::render::print_json):\n{}",
        found.join("\n")
    );
}

/// The scan finds what it looks for: the compact form, the pretty form
/// across lines, and not a plain print or a longer name.
#[test]
fn the_scan_finds_a_json_print() {
    let sample = r#"
fn a() {
    println!("{}", serde_json::json!({"k": 1}));
    println!(
        "{}",
        serde_json::to_string_pretty(&v).unwrap()
    );
    println!("{text}");
    eprintln!("{}", serde_json::json!({}));
    my_print!("{}", serde_json::json!({}));
}
"#;
    let hits = json_prints(sample);
    let lines: Vec<usize> = hits.iter().map(|(l, _)| *l).collect();
    assert_eq!(lines, vec![3, 4], "{hits:?}");
}
