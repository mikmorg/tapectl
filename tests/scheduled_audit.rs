//! Issue #408: the packaged `tapectl-scheduled-audit.sh` reads `tapectl
//! audit`'s exit code, and only 2 is a violation. Every code the audit's
//! contract does not name (a panic (101), an error exit, a code a later
//! release adds) is "no verdict", never "VIOLATIONS": a wrapper that pages
//! an operator about policy violations when the audit never reached a
//! verdict sends them to the wrong problem.
//!
//! Runs the real script of `packaging/tree/` with `TAPECTL_BIN` pointing at a
//! stub that exits with the code under test, and a `curl` stub on `PATH` that
//! records each healthcheck ping. Every tapectl call it makes must carry the
//! system config. Ungated: no device, no catalog.

#[path = "common/scheduled.rs"]
mod scheduled;

use std::process::Command;

use tempfile::TempDir;

use scheduled::{calls_with_the_config, recording, repo, sh_stub, WRAPPER_DIR};

/// What one run of the wrapper did.
struct Run {
    code: i32,
    output: String,
    /// The healthcheck paths pinged, in order ("" is the success ping).
    pings: Vec<String>,
    /// The same of the second check, `TAPECTL_WARNINGS_HEALTHCHECK_URL`.
    warnings: Vec<String>,
    /// tapectl's commands, each given the system config.
    calls: Vec<String>,
}

/// Run the wrapper over a `tapectl` whose `audit` exits `audit_rc`.
fn run(audit_rc: i32) -> Run {
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let calls = dir.path().join("calls");
    sh_stub(
        &bin,
        "tapectl",
        &format!(
            "{}\n[ \"$1\" = audit ] && exit {audit_rc}\nexit 0",
            recording(&calls)
        ),
    );
    let pings = dir.path().join("pings");
    // The last argument is the URL; record what follows the base.
    sh_stub(
        &bin,
        "curl",
        &format!(
            "for a; do url=$a; done\necho \"${{url#http://hc.invalid/}}\" >> {}",
            pings.display()
        ),
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new("bash")
        .arg(format!("{WRAPPER_DIR}/tapectl-scheduled-audit.sh"))
        .current_dir(repo())
        .env("PATH", path)
        .env("TAPECTL_BIN", bin.join("tapectl"))
        .env("TAPECTL_HEALTHCHECK_URL", "http://hc.invalid/x")
        .env("TAPECTL_WARNINGS_HEALTHCHECK_URL", "http://hc.invalid/w")
        .output()
        .expect("bash must be available");
    let pinged = std::fs::read_to_string(&pings).unwrap_or_default();
    let of = |check: &str| -> Vec<String> {
        pinged
            .lines()
            .filter_map(|l| l.strip_prefix(check))
            .map(str::to_owned)
            .collect()
    };
    Run {
        code: out.status.code().expect("exited"),
        output: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        pings: of("x"),
        warnings: of("w"),
        calls: calls_with_the_config(&calls),
    }
}

/// The owner's ruling of 2026-12-25: a second check is red while the
/// audit is not clean, warnings included, and green again once it is; a
/// run with no verdict leaves it as it was. The first check is as it was.
#[test]
fn the_warnings_check_is_red_until_the_audit_is_clean() {
    for (rc, want) in [
        (0, &[""][..]),
        (1, &["/fail"]),
        (2, &["/fail"]),
        (70, &[]),
        (75, &[]),
        (101, &[]),
    ] {
        let r = run(rc);
        assert_eq!(r.warnings, want, "exit {rc}: {}", r.output);
        assert_eq!(r.code, rc);
    }
}

/// The audit's own contract, unchanged: 0 clean, 1 warnings (both a
/// success ping), 2 violations (a fail ping), 75 catalog busy (no verdict
/// ping). The wrapper exits with the audit's code. Both of its tapectl
/// calls carry the system config.
#[test]
fn the_audits_named_codes_keep_their_meaning() {
    let clean = run(0);
    assert_eq!(clean.code, 0);
    assert!(clean.output.contains("audit: clean"), "{}", clean.output);
    assert_eq!(clean.pings, ["/start", ""]);
    assert_eq!(clean.calls, ["audit", "report verify-status"]);

    let warn = run(1);
    assert_eq!(warn.code, 1);
    assert!(warn.output.contains("warnings only"), "{}", warn.output);
    assert_eq!(warn.pings, ["/start", ""]);

    let violations = run(2);
    assert_eq!(violations.code, 2);
    assert!(
        violations.output.contains("audit: VIOLATIONS"),
        "{}",
        violations.output
    );
    assert_eq!(violations.pings, ["/start", "/fail"]);
    assert_eq!(violations.calls, ["audit", "report verify-status"]);

    let busy = run(75);
    assert_eq!(busy.code, 75);
    assert!(busy.output.contains("catalog busy"), "{}", busy.output);
    assert_eq!(busy.pings, ["/start"]);
}

/// ADR-0012, 2026-10-07 item 19: `tapectl audit` exits 70 (`EX_SOFTWARE`)
/// when it stops on an error — the code it used to share with
/// violations. The wrapper names it as the audit's own error: no verdict,
/// a fail ping, the code passed through, and never "VIOLATIONS".
#[test]
fn exit_70_is_the_audit_s_own_error_not_violations() {
    let r = run(70);
    assert_eq!(r.code, 70);
    assert!(
        r.output
            .contains("audit: no verdict (exit 70) — the audit stopped on an error"),
        "{}",
        r.output
    );
    assert!(!r.output.contains("VIOLATIONS"), "{}", r.output);
    assert_eq!(r.pings, ["/start", "/fail"]);
}

/// Any other code is a run that reached no verdict: never reported as
/// violations, still a failure (a fail ping, the code passed through) so
/// a broken audit does not go quiet.
#[test]
fn any_other_code_is_no_verdict_never_violations() {
    for rc in [3, 70, 101, 127] {
        let r = run(rc);
        assert_eq!(r.code, rc);
        assert!(
            !r.output.contains("VIOLATIONS"),
            "exit {rc} reported as violations: {}",
            r.output
        );
        assert!(
            r.output.contains(&format!("audit: no verdict (exit {rc})")),
            "exit {rc}: {}",
            r.output
        );
        assert_eq!(r.pings, ["/start", "/fail"], "exit {rc}");
    }
}
