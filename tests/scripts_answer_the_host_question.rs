//! ADR-0012 item 346 (Q6) and item 347 (Q24): `volume resume` asks the
//! quiet-host pre-flight as `volume write` does, and a session with no terminal
//! declines it unless `--yes` answers it. The scripts run both commands with no
//! terminal (the mhvtl gate, the package's scenario, the acceptance
//! harnesses) on hosts that nearly always have a
//! finding, so every such invocation passes `--yes`, as the writes always have
//! (the gate's own note above `step_vol_write`).
//!
//! A source scan: a line that is not a comment, in which a tapectl invoker
//! (`TCTL`, `tctl`, or `"$OP"`, the installed `tapectl-op`), after any global flags, runs
//! `volume write` or `volume resume`. Prose and `PLAN:` echoes name no invoker
//! and are not counted. The positive control is the count of what it found,
//! and the named invocations the item 346 change made decline.

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn scripts(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let p = e.unwrap().path();
        if p.is_dir() {
            scripts(&p, out);
        } else if p.extension().is_some_and(|x| x == "sh") {
            out.push(p);
        }
    }
}

/// One invocation: the script (relative to the repo), its line number, the
/// subcommand (`write` or `resume`), and whether the line passes `--yes`.
struct Invocation {
    script: String,
    line: usize,
    verb: String,
    yes: bool,
    text: String,
}

fn invocations() -> Vec<Invocation> {
    const INVOKERS: [&str; 3] = ["TCTL", "tctl", "\"$OP\""];
    let mut files = Vec::new();
    scripts(&repo().join("scripts"), &mut files);
    files.sort();
    let mut found = Vec::new();
    for f in files {
        let rel = f
            .strip_prefix(repo())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let body = std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        for (n, line) in body.lines().enumerate() {
            let s = line.trim();
            if s.starts_with('#') {
                continue;
            }
            let t: Vec<&str> = s.split_whitespace().collect();
            for i in 0..t.len().saturating_sub(1) {
                if t[i] != "volume" || !matches!(t[i + 1], "write" | "resume") {
                    continue;
                }
                let mut j = i;
                while j > 0 && t[j - 1].starts_with("--") {
                    j -= 1;
                }
                if j == 0 || !INVOKERS.contains(&t[j - 1]) {
                    continue;
                }
                found.push(Invocation {
                    script: rel.clone(),
                    line: n + 1,
                    verb: t[i + 1].to_string(),
                    yes: t.iter().any(|x| x.trim_end_matches(';') == "--yes"),
                    text: s.to_string(),
                });
            }
        }
    }
    found
}

#[test]
fn every_scripted_volume_write_and_resume_answers_the_host_question_with_yes() {
    let found = invocations();

    // Positive control: the scan sees the invocations it is meant to hold,
    // the gate's resumes item 346 made decline among them.
    let resumes = |script: &str| {
        found
            .iter()
            .filter(|i| i.script == script && i.verb == "resume")
            .count()
    };
    assert_eq!(
        resumes("scripts/mhvtl-verify-gate.sh"),
        4,
        "the gate's four resume legs"
    );
    // The package's scenario writes through the installed wrapper, once.
    assert_eq!(
        found
            .iter()
            .filter(|i| i.script == "scripts/package-mhvtl.sh" && i.verb == "write")
            .count(),
        1,
        "the scenario's second copy"
    );
    assert!(
        found.iter().filter(|i| i.verb == "write").count() >= 20,
        "the scan found too few `volume write` invocations to mean anything: {}",
        found.len()
    );

    let missing: Vec<String> = found
        .iter()
        .filter(|i| !i.yes)
        .map(|i| format!("{}:{}: {}", i.script, i.line, i.text))
        .collect();
    assert!(
        missing.is_empty(),
        "these run `volume write`/`volume resume` with no --yes, so with no terminal \
         they decline the quiet-host question on any host with a finding:\n{}",
        missing.join("\n")
    );
}
