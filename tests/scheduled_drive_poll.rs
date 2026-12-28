//! Issue #309 (ADR-0012, 2026-10-07 item 29): the daily drive poll's wrapper,
//! the packaged `tapectl-scheduled-drive-poll.sh`. It reads `tapectl drive
//! poll`'s exit code: 0 a clean reading (success ping), 1 the drive reported a
//! problem (`/fail`: this check exists to go red), 75 a command holds the
//! drive (no ping, not a failure), anything else no reading (`/fail`). Run for
//! real over a stub `tapectl` and a stub `curl`, as `tests/scheduled_audit.rs`
//! does.
//!
//! The unit files are `tests/packaging_units.rs`'s
//! (`the_poll_may_open_sg_nodes_only_and_the_audit_still_none` among them).
//!
//! Ungated: no device, no catalog.

#[path = "common/scheduled.rs"]
mod scheduled;

use std::process::Command;

use tempfile::TempDir;

use scheduled::{calls_with_the_config, recording, repo, sh_stub, WRAPPER_DIR};

struct Run {
    code: i32,
    output: String,
    /// `<path suffix>|<body>` per ping, in order ("" is the success ping).
    pings: Vec<String>,
    calls: Vec<String>,
}

/// Run the wrapper over a `tapectl` whose `drive poll` prints a line and
/// exits `rc`.
fn run(rc: i32) -> Run {
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let calls = dir.path().join("calls");
    sh_stub(
        &bin,
        "tapectl",
        &format!(
            "{}\n[ \"$1 $2\" = \"drive poll\" ] || exit 64\necho \"poll said {rc}\"\nexit {rc}",
            recording(&calls)
        ),
    );
    let pings = dir.path().join("pings");
    sh_stub(
        &bin,
        "curl",
        &format!(
            "for a; do url=$a; done\nbody=$(cat)\necho \"${{url#http://hc.invalid/x}}|$body\" >> {}",
            pings.display()
        ),
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new("bash")
        .arg(format!("{WRAPPER_DIR}/tapectl-scheduled-drive-poll.sh"))
        .current_dir(repo())
        .env("PATH", path)
        .env("TAPECTL_BIN", bin.join("tapectl"))
        .env("TAPECTL_DRIVE_HEALTHCHECK_URL", "http://hc.invalid/x")
        .output()
        .expect("bash must be available");
    let pings = std::fs::read_to_string(&pings)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    Run {
        code: out.status.code().expect("exited"),
        output: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        pings,
        calls: calls_with_the_config(&calls),
    }
}

/// Negative AND positive control, by name: a clean reading pings success,
/// a reported problem pings `/fail` — so the wrapper can pass neither by
/// always alerting nor by never alerting. The poll's output is the body.
#[test]
fn a_reported_problem_fails_and_a_clean_reading_does_not() {
    let clean = run(0);
    assert_eq!(clean.code, 0);
    assert!(
        clean.output.contains("reported nothing"),
        "{}",
        clean.output
    );
    assert_eq!(clean.pings, ["/start|", "|poll said 0"]);
    assert_eq!(clean.calls, ["drive poll"]);

    let raised = run(1);
    assert_eq!(raised.code, 1);
    assert!(
        raised.output.contains("THE DRIVE REPORTED A PROBLEM"),
        "{}",
        raised.output
    );
    assert_eq!(raised.pings, ["/start|", "/fail|poll said 1"]);
    assert_eq!(raised.calls, ["drive poll"]);
}

/// 75: a command holds the drive, nothing was read — logged, no verdict
/// ping either way.
#[test]
fn a_held_drive_is_skipped_without_a_ping() {
    let busy = run(75);
    assert_eq!(busy.code, 75);
    assert!(busy.output.contains("skipped"), "{}", busy.output);
    assert_eq!(busy.pings, ["/start|"]);
}

/// Every other code is no reading: a failure, so a poll that cannot look
/// does not go quiet.
#[test]
fn any_other_code_is_no_reading_and_fails() {
    for rc in [2, 70, 101] {
        let r = run(rc);
        assert_eq!(r.code, rc);
        assert!(
            r.output.contains(&format!("no reading (exit {rc})")),
            "exit {rc}: {}",
            r.output
        );
        assert_eq!(r.pings.len(), 2, "exit {rc}: {:?}", r.pings);
        assert!(r.pings[1].starts_with("/fail|"), "exit {rc}: {:?}", r.pings);
    }
}
