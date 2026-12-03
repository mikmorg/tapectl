//! Issue #617: a script that asks whether ANOTHER user may read, write or
//! execute a path must ask bash's builtin `test`, run as that user, never the
//! external `/usr/bin/test` (or `[`) through `sudo -u`. On Ubuntu 26.04 that
//! binary is uutils, whose `-r`, `-w` and `-x` ignore supplementary groups and
//! ACLs: `first-run.sh` refused the tape group's drive for the service user,
//! and every ACL grant it made read back as refused.
//!
//! `first-run.sh` asks through `svc_test`; the harnesses spell the bash form
//! out. This holds the shape in the source; the behaviour under uutils is
//! measured in the u26 container (#617).

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The shell files that may run a command as another user.
fn shell_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in ["scripts", "contrib/systemd"] {
        for e in std::fs::read_dir(repo().join(dir)).unwrap() {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if name.ends_with(".sh") || name.ends_with(".in") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// A line that runs the external `test` or `[` as another user: `as_svc test`,
/// `as_svc [`, or `sudo -u USER [-H] test|[|/usr/bin/test …`, outside a comment.
fn asks_the_external_test(line: &str) -> bool {
    let code = line.trim_start();
    if code.starts_with('#') {
        return false;
    }
    let words: Vec<&str> = code.split_whitespace().collect();
    let is_test = |w: &str| matches!(w, "test" | "[" | "/usr/bin/test" | "/usr/bin/[");
    words.windows(2).any(|w| w[0] == "as_svc" && is_test(w[1]))
        || words
            .windows(4)
            .any(|w| w[0] == "sudo" && w[1] == "-u" && is_test(w[3]))
        || words
            .windows(5)
            .any(|w| w[0] == "sudo" && w[1] == "-u" && w[3] == "-H" && is_test(w[4]))
}

fn offenders(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .enumerate()
        .filter(|(_, l)| asks_the_external_test(l))
        .map(|(i, l)| format!("{}:{}: {}", path.display(), i + 1, l.trim()))
        .collect()
}

#[test]
fn the_matcher_finds_each_shape_it_forbids() {
    // The positive control: a check that only asserts absence cannot tell
    // "found nothing" from "searched nothing".
    for bad in [
        r#"  as_svc test -r "$NST" && as_svc test -w "$NST" || die "x""#,
        r#"as_svc [ -x "$p" ] || setfacl -m "u:$SVC_USER:x" "$p""#,
        r#"sudo -u "$SVC_USER" -H test -x "$TAPECTL" || die "x""#,
        r#"sudo -u tapectl /usr/bin/test -r /dev/nst0"#,
    ] {
        assert!(asks_the_external_test(bad), "missed: {bad}");
    }
    for good in [
        r#"svc_test -r "$NST" && svc_test -w "$NST" || die "x""#,
        r#"sudo -u "$SVC_USER" -H /bin/bash -c 'test -x "$1"' _ "$TAPECTL""#,
        r#"# Never `as_svc test`: through sudo that runs /usr/bin/test"#,
        r#"[ -r "$f" ] && test -w "$f""#,
    ] {
        assert!(!asks_the_external_test(good), "flagged: {good}");
    }
}

#[test]
fn no_script_asks_the_external_test_as_another_user() {
    let files = shell_files();
    assert!(
        files.iter().any(|p| p.ends_with("scripts/first-run.sh")),
        "the scan did not reach scripts/first-run.sh: {files:?}"
    );
    let found: Vec<String> = files.iter().flat_map(|p| offenders(p)).collect();
    assert!(
        found.is_empty(),
        "these run /usr/bin/test as another user; use svc_test (first-run.sh) or \
         `sudo -u USER -H /bin/bash -c 'test …'` (#617):\n{}",
        found.join("\n")
    );
}

#[test]
fn first_run_asks_through_bash_as_the_service_user() {
    let s = std::fs::read_to_string(repo().join("scripts/first-run.sh")).unwrap();
    let def = s
        .lines()
        .find(|l| l.starts_with("svc_test()"))
        .expect("first-run.sh defines svc_test");
    assert!(
        def.contains(r#"sudo -u "$SVC_USER" -H /bin/bash -c 'test "$@"' svc_test "$@""#),
        "svc_test does not run bash's builtin as the service user: {def}"
    );
    // The drive check, the one #617 was found by.
    assert!(
        s.contains(r#"svc_test -r "$NST" && svc_test -w "$NST""#),
        "the drive's access check is not made through svc_test"
    );
}
