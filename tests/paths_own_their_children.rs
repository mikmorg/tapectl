//! `config::TapectlPaths` owns where an archive's files are (2.6.0,
//! ADR-0012 item 372; `docs/design/v2.6-install-plan.md` section 6, point
//! 2): no production code outside `src/config.rs` joins `config.toml`,
//! `logs`, `tmp` or `staging` onto a folder. A config with `[paths]` puts
//! the config and the logs somewhere other than the state folder, so a join
//! that is right for a single-folder home names a file that is not there, or
//! makes one where nothing looks for it. Ask `config_file`, `logs_dir`,
//! `work_dir` or `default_staging_dir()` instead.
//!
//! The scan reads every production source (`tests/common/source_walk.rs`
//! drops test code and comments) and looks for a call of `join` or `push`
//! whose whole argument is one of those names, or a path under one
//! (`"logs/x"`), whatever it is called on: a source scan cannot tell which
//! folder a variable holds. A hit with a reason to stay is named in
//! [`EXEMPT`] at its exact count, so a stale entry fails too.
//!
//! `locks` is not here: it is always beside the catalog, found from the
//! catalog's own path by `staging::lock` (plan 3.1).

use std::collections::BTreeMap;

#[path = "common/source_walk.rs"]
#[allow(dead_code)]
mod source_walk;
use source_walk::*;

/// The names only [`OWNER`] joins.
const OWNED: &[&str] = &["config.toml", "logs", "tmp", "staging"];

/// The one file that may, relative to `src/`.
const OWNER: &str = "config.rs";

/// `(file, name, count, why)`: each hit outside the owner with a reason to
/// stay, at its exact count. None today.
const EXEMPT: &[(&str, &str, usize, &str)] = &[];

/// Each owned name joined onto a path in `text` (production text), with the
/// line of the call.
fn joins(text: &str) -> Vec<(usize, &'static str)> {
    let s = text.as_bytes();
    let mut hits = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if let Some((end, _)) = non_code_at(s, i) {
            i = end;
            continue;
        }
        let Some((word, end)) = ident_at(s, i) else {
            i += 1;
            continue;
        };
        let open = skip_ws(s, end);
        if (word == "join" || word == "push") && s.get(open) == Some(&b'(') {
            let arg = skip_ws(s, open + 1);
            if arg < s.len() {
                if let Some((after, Some((a, b)))) = non_code_at(s, arg) {
                    let mut close = skip_ws(s, after);
                    if s.get(close) == Some(&b',') {
                        close = skip_ws(s, close + 1);
                    }
                    let first = text[a..b].split('/').next().unwrap_or_default();
                    if let (Some(name), Some(b')')) =
                        (OWNED.iter().find(|n| **n == first), s.get(close))
                    {
                        hits.push((text[..i].matches('\n').count() + 1, *name));
                    }
                }
            }
        }
        i = end;
    }
    hits
}

#[test]
fn only_config_rs_joins_an_archive_s_own_names() {
    let mut found: BTreeMap<(String, &str), Vec<usize>> = BTreeMap::new();
    let mut in_owner = Vec::new();
    for (file, text) in production_sources() {
        for (line, name) in joins(&text) {
            if file == OWNER {
                in_owner.push(name);
            } else {
                found.entry((file.clone(), name)).or_default().push(line);
            }
        }
    }
    // Positive control on the tree itself: the owner's own joins are seen,
    // each name at least once.
    for name in OWNED {
        assert!(
            in_owner.contains(name),
            "the scan no longer sees {OWNER} join {name:?}: it would miss one anywhere"
        );
    }
    let mut wrong = Vec::new();
    for ((file, name), lines) in &found {
        let allowed = EXEMPT
            .iter()
            .find(|(f, n, ..)| f == file && n == name)
            .map_or(0, |(_, _, count, _)| *count);
        if lines.len() != allowed {
            wrong.push(format!(
                "src/{file}: joins {name:?} at lines {lines:?} ({allowed} exempted)"
            ));
        }
    }
    for (file, name, ..) in EXEMPT {
        if !found.contains_key(&(file.to_string(), *name)) {
            wrong.push(format!("stale exemption: src/{file}, {name:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "ask TapectlPaths (config_file, logs_dir, work_dir, default_staging_dir()) where an \
         archive's files are; a [paths] table moves them:\n{}",
        wrong.join("\n")
    );
}

/// The scan's own control: planted lines it must catch, and lines it must
/// leave alone.
#[test]
fn the_scan_catches_a_planted_join() {
    let planted = r##"
fn f(paths: &TapectlPaths) {
    let a = paths.home.join("tmp");
    let b = home
        .join(
            "logs",
        );
    let c = db.parent().unwrap().join(r"config.toml");
    p.push("staging");
    let d = home.join("logs/today.log");
}
#[cfg(test)]
mod tests {
    fn t() { home.join("tmp"); }
}
"##;
    let text = production_text(planted);
    assert_eq!(
        joins(&text),
        [
            (3, "tmp"),
            (5, "logs"),
            (8, "config.toml"),
            (9, "staging"),
            (10, "logs"),
        ]
    );
    let clean = r##"
fn f() {
    // home.join("tmp")
    let a = "home.join(\"logs\")";
    let b = home.join("locks");
    let c = home.join("tmpfiles");
    let d = names.join("tmp" + x);
    let e = rejoin("tmp");
    let f = paths.work_dir.join(name);
}
"##;
    assert_eq!(joins(&production_text(clean)), []);
}
