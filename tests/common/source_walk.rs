// The Rust source walk the source scans share (ADR-0012 item 344): a
// file's code apart from its comments and literals, its test modules
// dropped (`#[cfg(test)] mod x { … }` cut by brace matching, and every file
// a `#[cfg(test)] mod x;` declares), and the crate's `src/` tree. Moved
// unchanged out of `tests/coverage_owns_volume_status.rs`; included by
// `#[path]` in each tests/ scan (`coverage_owns_volume_status`,
// `tape_map_owns_its_reads`, `sg_boundary`, `runtime_text`), not through
// `tests/common/mod.rs`, and by `include!` into the library's
// `#[cfg(test)] source_walk` module (lib.rs) for the in-crate scans (issue
// #654): one cut for every production-text scan. Plain `//` comments and no
// inner attribute, so `include!` takes it; each includer allows dead code.
// Its own tests are `source_walk_tests.rs` beside it, run once, in the lib
// (declared there by `#[path]`, so `cargo fmt` reaches them).
//
// An inline `#[cfg(test)]` on a function or a statement is NOT test code
// for this walk (its body stays scanned): a scan that reads it errs strict.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

// ── The Rust source walk: comments, literals, test modules ──

/// The start of a raw string literal at `i` (`r"`, `r#"`, `br"`, …):
/// the index after its opening quote, and its number of `#`.
pub(crate) fn raw_string_start(s: &[u8], i: usize) -> Option<(usize, usize)> {
    if i > 0 && (s[i - 1].is_ascii_alphanumeric() || s[i - 1] == b'_') {
        return None;
    }
    let mut j = i;
    if s.get(j) == Some(&b'b') {
        j += 1;
    }
    if s.get(j) != Some(&b'r') {
        return None;
    }
    j += 1;
    let mut hashes = 0;
    while s.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    (s.get(j) == Some(&b'"')).then_some((j + 1, hashes))
}

/// What starts at `i`, when it is not code: a comment, a string literal or
/// a char literal. `Some((end, Some(content)))` for a string literal,
/// `Some((end, None))` for a comment or char literal, `None` for code (a
/// lifetime's quote included).
pub(crate) fn non_code_at(s: &[u8], i: usize) -> Option<(usize, Option<(usize, usize)>)> {
    let n = s.len();
    if s[i..].starts_with(b"//") {
        let end = s[i..].iter().position(|&b| b == b'\n').map_or(n, |p| i + p);
        return Some((end, None));
    }
    if s[i..].starts_with(b"/*") {
        let (mut j, mut depth) = (i + 2, 1);
        while j < n && depth > 0 {
            if s[j..].starts_with(b"/*") {
                depth += 1;
                j += 2;
            } else if s[j..].starts_with(b"*/") {
                depth -= 1;
                j += 2;
            } else {
                j += 1;
            }
        }
        return Some((j, None));
    }
    if let Some((start, hashes)) = raw_string_start(s, i) {
        let mut j = start;
        while j < n {
            if s[j] == b'"' && s[j + 1..].iter().take_while(|&&b| b == b'#').count() >= hashes {
                return Some((j + 1 + hashes, Some((start, j))));
            }
            j += 1;
        }
        return Some((n, Some((start, n))));
    }
    if s[i] == b'"' {
        let mut j = i + 1;
        while j < n && s[j] != b'"' {
            j += if s[j] == b'\\' { 2 } else { 1 };
        }
        return Some(((j + 1).min(n), Some((i + 1, j.min(n)))));
    }
    if s[i] == b'\'' {
        if s.get(i + 1) == Some(&b'\\') {
            let mut j = i + 3;
            while j < n && s[j] != b'\'' {
                j += 1;
            }
            return Some(((j + 1).min(n), None));
        }
        let lead = *s.get(i + 1)?;
        let len = match lead {
            0x00..=0x7f => 1,
            0xf0..=0xff => 4,
            0xe0..=0xef => 3,
            _ => 2,
        };
        if s.get(i + 1 + len) == Some(&b'\'') {
            return Some((i + 2 + len, None));
        }
    }
    None
}

pub(crate) fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(crate) fn skip_ws(s: &[u8], mut j: usize) -> usize {
    while j < s.len() && s[j].is_ascii_whitespace() {
        j += 1;
    }
    j
}

pub(crate) fn ident_at(s: &[u8], j: usize) -> Option<(&str, usize)> {
    let end = j + s[j..].iter().take_while(|&&b| is_ident(b)).count();
    (end > j).then(|| (std::str::from_utf8(&s[j..end]).unwrap(), end))
}

/// A source file with its test code dropped.
pub(crate) struct Production {
    /// The text, test modules blanked to their newlines (line numbers hold).
    pub(crate) text: String,
    /// `mod x;` declarations: `(name, #[path], under #[cfg(test)])`.
    pub(crate) mods: Vec<(String, Option<String>, bool)>,
}

/// At `i`, a `cfg` attribute that holds only under `test`: `#[cfg(test)]`,
/// or `#[cfg(all(..))]` with `test` among its arguments. Returns the index
/// after its `]`. One that holds without `test` (`not(test)`,
/// `any(test, ..)`) is not one.
pub(crate) fn test_cfg_at(s: &[u8], i: usize) -> Option<usize> {
    if !s[i..].starts_with(b"#[cfg(") {
        return None;
    }
    let open = i + "#[cfg".len();
    let (mut j, mut depth) = (open, 0);
    while j < s.len() {
        if let Some((end, _)) = non_code_at(s, j) {
            j = end;
            continue;
        }
        match s[j] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }
    if s.get(j + 1) != Some(&b']') {
        return None;
    }
    let predicate: String = std::str::from_utf8(&s[open + 1..j])
        .ok()?
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let test_only = predicate == "test"
        || predicate
            .strip_prefix("all(")
            .and_then(|rest| rest.strip_suffix(')'))
            .is_some_and(|args| {
                // `all`'s arguments, split at its own commas only.
                let (mut depth, mut from, mut found) = (0, 0, false);
                for (k, c) in args.char_indices().chain([(args.len(), ',')]) {
                    match c {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        ',' if depth == 0 => {
                            found |= &args[from..k] == "test";
                            from = k + 1;
                        }
                        _ => {}
                    }
                }
                found
            });
    test_only.then_some(j + 2)
}

/// After a test-only `cfg` (or at any `mod`): the attributes, visibility and
/// `mod name` that follow, if they do. Returns the name, a `#[path]`, and
/// the index of the `{` or `;` after the name.
pub(crate) fn mod_decl_at(s: &[u8], mut j: usize) -> Option<(String, Option<String>, usize)> {
    let mut path = None;
    loop {
        j = skip_ws(s, j);
        if s[j..].starts_with(b"#[") {
            let end = j + s[j..].iter().position(|&b| b == b']')?;
            let attr = std::str::from_utf8(&s[j + 2..end]).ok()?;
            if let Some(rest) = attr.trim().strip_prefix("path") {
                let rest = rest.trim().strip_prefix('=')?.trim();
                path = Some(rest.trim_matches('"').to_string());
            }
            j = end + 1;
            continue;
        }
        break;
    }
    if s[j..].starts_with(b"pub") && !is_ident(*s.get(j + 3)?) {
        j = skip_ws(s, j + 3);
        if s[j] == b'(' {
            j += s[j..].iter().position(|&b| b == b')')? + 1;
        }
        j = skip_ws(s, j);
    }
    if !(s[j..].starts_with(b"mod") && s.get(j + 3).is_some_and(|b| b.is_ascii_whitespace())) {
        return None;
    }
    let (name, end) = ident_at(s, skip_ws(s, j + 3))?;
    let k = skip_ws(s, end);
    matches!(s.get(k), Some(b'{') | Some(b';')).then(|| (name.to_string(), path, k))
}

/// `src`'s production text, the one cut every production-text source scan
/// shares (issue #654): EVERY `#[cfg(test)]` module with a body dropped
/// (and every module behind another test-only `cfg`, [`test_cfg_at`]),
/// whatever its name (`tests`, `density_tests`, `shared_place_log`) or
/// visibility (`mod`, `pub(crate) mod`), wherever it stands (mid-file
/// included, so the production after it is kept), braces matched past
/// comments and literals. Dropped modules are blanked to their newlines, so
/// line numbers hold.
pub(crate) fn production_text(src: &str) -> String {
    production(src).text
}

pub(crate) fn production(src: &str) -> Production {
    let s = src.as_bytes();
    let mut text = String::with_capacity(src.len());
    let mut mods = Vec::new();
    let (mut i, mut kept) = (0, 0);
    while i < s.len() {
        if let Some((end, _)) = non_code_at(s, i) {
            i = end;
            continue;
        }
        let at_word = i == 0 || !is_ident(s[i - 1]);
        if let Some(after) = test_cfg_at(s, i) {
            if let Some((name, path, k)) = mod_decl_at(s, after) {
                if s[k] == b';' {
                    mods.push((name, path, true));
                    i = k + 1;
                    continue;
                }
                // A test module with a body: cut it out, braces matched.
                let (mut j, mut depth) = (k + 1, 1);
                while j < s.len() && depth > 0 {
                    if let Some((end, _)) = non_code_at(s, j) {
                        j = end;
                        continue;
                    }
                    match s[j] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                text.push_str(&src[kept..i]);
                text.push_str(&"\n".repeat(src[i..j].matches('\n').count()));
                kept = j;
                i = j;
                continue;
            }
        } else if at_word && (s[i..].starts_with(b"mod ") || s[i..].starts_with(b"#[path")) {
            if let Some((name, path, k)) = mod_decl_at(s, i) {
                if s[k] == b';' {
                    mods.push((name, path, false));
                    i = k + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    text.push_str(&src[kept..]);
    Production { text, mods }
}

// ── The tree ──

pub(crate) fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub(crate) fn rel(p: &Path) -> String {
    p.strip_prefix(crate_root())
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// The file a `mod name;` in `parent` loads; a `#[path]` with `..` in it
/// is resolved by name, so a file outside `src/` does not start with it.
pub(crate) fn child_file(parent: &Path, name: &str, path: Option<&str>) -> PathBuf {
    let dir = parent.parent().unwrap();
    if let Some(path) = path {
        let mut file = PathBuf::new();
        for part in dir.join(path).components() {
            match part {
                std::path::Component::ParentDir => {
                    file.pop();
                }
                other => file.push(other),
            }
        }
        return file;
    }
    let stem = parent.file_stem().unwrap().to_str().unwrap();
    let base = if ["mod", "lib", "main"].contains(&stem) {
        dir.to_path_buf()
    } else {
        dir.join(stem)
    };
    let flat = base.join(format!("{name}.rs"));
    if flat.exists() {
        flat
    } else {
        base.join(name).join("mod.rs")
    }
}

pub(crate) struct Tree {
    /// Every `src/**/*.rs`, with its source.
    pub(crate) files: BTreeMap<PathBuf, String>,
    /// The files only `#[cfg(test)]` reaches.
    pub(crate) test_only: BTreeSet<PathBuf>,
}

pub(crate) fn tree() -> Tree {
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(crate_root().join("src")) {
        let entry = entry.unwrap();
        if entry.file_type().is_file() && entry.path().extension().is_some_and(|e| e == "rs") {
            let src = std::fs::read_to_string(entry.path()).unwrap();
            files.insert(entry.path().to_path_buf(), src);
        }
    }
    let mut test_only = BTreeSet::new();
    let mut work: Vec<PathBuf> = Vec::new();
    let src_dir = crate_root().join("src");
    for (path, src) in &files {
        for (name, p, cfg_test) in production(src).mods {
            let file = child_file(path, &name, p.as_deref());
            // A test module kept outside `src/` (lib.rs's
            // `source_walk_tests`) is no file of this tree.
            if cfg_test && file.starts_with(&src_dir) {
                work.push(file);
            }
        }
    }
    while let Some(f) = work.pop() {
        assert!(
            files.contains_key(&f),
            "a #[cfg(test)] module's file not found: {f:?}"
        );
        if !test_only.insert(f.clone()) {
            continue;
        }
        // Everything a test-only file declares is test-only too.
        for (name, p, _) in production(&files[&f]).mods {
            work.push(child_file(&f, &name, p.as_deref()));
        }
    }
    Tree { files, test_only }
}

/// Every `src/**/*.rs` file production reaches (the [`Tree::test_only`]
/// files skipped), as `(path relative to src/, production text)`, sorted by
/// path.
pub(crate) fn production_sources() -> Vec<(String, String)> {
    let tree = tree();
    let src = crate_root().join("src");
    tree.files
        .iter()
        .filter(|(path, _)| !tree.test_only.contains(*path))
        .map(|(path, text)| {
            let rel = path.strip_prefix(&src).unwrap().to_string_lossy();
            (rel.replace('\\', "/"), production_text(text))
        })
        .collect()
}
