//! ADR-0012 item 341 (OPS-3): every tool `tests/test_dependencies.rs` names
//! for Layout 3 (`setfacl`, `getfacl`, and the decompressor of each carried
//! compression) is checked by `scripts/first-run.sh` step 2 and installed by
//! its apt line, and `contrib/hosts/home2-prep.sh` installs its package; so
//! step 4's `cargo test` on a host never finds one missing after step 2
//! passed. 1.x never needed `zstd`, and home2 has none.
//!
//! It reads source text: the tool list from `test_dependencies.rs`, step 2's
//! `command -v` loop and apt lines from the script.

use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
        .unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// `(tool, package)` from `LAYOUT3_TOOLS` in `tests/test_dependencies.rs`:
/// its lines read `("name", "--version", "package"),`.
fn layout3_tools() -> Vec<(String, String)> {
    let src = read("tests/test_dependencies.rs");
    let at = src
        .find("const LAYOUT3_TOOLS")
        .expect("LAYOUT3_TOOLS in tests/test_dependencies.rs");
    let body = &src[at..];
    let body = &body[..body.find("];").expect("the end of LAYOUT3_TOOLS")];
    body.lines()
        .filter_map(|l| {
            let l = l.trim();
            let l = l.strip_prefix('(')?.strip_suffix("),")?;
            let parts: Vec<&str> = l.split(',').map(|p| p.trim().trim_matches('"')).collect();
            (parts.len() == 3).then(|| (parts[0].to_string(), parts[2].to_string()))
        })
        .collect()
}

/// Step 2 of first-run.sh: from its header to step 3's.
fn step_2(script: &str) -> &str {
    let at = script
        .find("hdr 2 \"Runtime tools\"")
        .expect("step 2's header in first-run.sh");
    let rest = &script[at..];
    &rest[..rest.find("\nhdr 3 ").expect("step 3's header after step 2")]
}

#[test]
fn step_2_checks_and_installs_every_layout_3_tool() {
    let tools = layout3_tools();
    // Positive control: an empty parse would pass every check below.
    assert!(
        tools.len() >= 5 && tools.iter().any(|(t, _)| t == "zstd"),
        "parsed {tools:?} from LAYOUT3_TOOLS; expected setfacl, getfacl, gzip, xz and zstd"
    );
    let script = read("scripts/first-run.sh");
    let step = step_2(&script);
    let check = step
        .lines()
        .find(|l| l.contains("command -v \"$t\"") && l.starts_with("for t in "))
        .expect("step 2's `for t in …; do command -v` loop");
    let checked: Vec<&str> = check["for t in ".len()..]
        .split(';')
        .next()
        .unwrap()
        .split_whitespace()
        .collect();
    // Each `apt install …` in step 2, up to the end of its command: the one
    // the confirm prompt names and the one it runs.
    let apt: Vec<&str> = step
        .split("apt install")
        .skip(1)
        .map(|rest| &rest[..rest.find([';', '"']).unwrap_or(rest.len())])
        .collect();
    assert!(
        apt.len() >= 2,
        "expected step 2's confirm prompt and its `run sudo apt install`: {apt:?}"
    );
    for (tool, package) in &tools {
        assert!(
            checked.contains(&tool.as_str()),
            "first-run.sh step 2 does not check {tool:?}, which tests/test_dependencies.rs needs: {check}"
        );
        for line in &apt {
            assert!(
                line.split_whitespace().any(|w| w == package),
                "step 2's apt line does not install {package:?} (for {tool}): {line}"
            );
        }
    }
}

#[test]
fn home2_prep_installs_every_layout_3_package() {
    let tools = layout3_tools();
    assert!(tools.len() >= 5, "parsed {tools:?} from LAYOUT3_TOOLS");
    let prep = read("contrib/hosts/home2-prep.sh");
    let pkgs = prep
        .lines()
        .find(|l| l.starts_with("PKGS=("))
        .expect("home2-prep.sh's PKGS=(…) line");
    let pkgs: Vec<&str> = pkgs["PKGS=(".len()..]
        .trim_end_matches(')')
        .split_whitespace()
        .collect();
    for (tool, package) in &tools {
        assert!(
            pkgs.contains(&package.as_str()),
            "home2-prep.sh does not install {package:?} (for {tool}): {pkgs:?}"
        );
    }
}
