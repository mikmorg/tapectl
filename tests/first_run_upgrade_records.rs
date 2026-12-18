//! #543's low findings in `scripts/first-run.sh` and `docs/install.md`.
//!
//! The upgrade needs a release tag, an installed binary and a catalog, so most
//! of these read the script's text, as `first_run_refusal_phrases.rs` does (the
//! tape lock is run for real in `script_tape_lock.rs`). The rest is the coordinator's run of
//! `scripts/upgrade-mhvtl.sh` (the report of T5.5 names it).

use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
        .unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// The text of upgrade step `n`: from its `uhdr n` line to the next `uhdr`.
fn upgrade_step(script: &str, n: u32) -> String {
    let start = script
        .find(&format!("\nuhdr {n} "))
        .unwrap_or_else(|| panic!("no upgrade step {n}"));
    let rest = &script[start + 1..];
    let end = rest[5..].find("\nuhdr ").map_or(rest.len(), |e| e + 5);
    rest[..end].to_string()
}

#[test]
fn steps_4_and_5_refuse_without_the_records_of_steps_2_and_3() {
    let s = read("scripts/first-run.sh");
    assert!(
        s.contains("\nneed_rollback() {"),
        "need_rollback is not defined"
    );
    for n in [4, 5] {
        assert!(
            upgrade_step(&s, n).contains("need_rollback"),
            "upgrade step {n} does not require step 2's backup and step 3's kept binary"
        );
    }
    // The helper checks both records.
    let f = &s[s.find("\nneed_rollback() {").unwrap()..];
    let f = &f[..f.find("\n}\n").unwrap()];
    assert!(
        f.contains("ustate backup") && f.contains("\"$KEEP\""),
        "{f}"
    );
}

#[test]
fn a_reused_step_2_backup_states_its_age_and_is_not_reused_past_a_bound() {
    let s = read("scripts/first-run.sh");
    let step = upgrade_step(&s, 2);
    assert!(step.contains("TAPECTL_UPGRADE_BACKUP_MAX_AGE"), "{step}");
    assert!(step.contains("stat -c %Y"), "the backup's age is not read");
    assert!(
        step.contains("$U_BACKUP_AGE_TEXT old"),
        "the age is not said"
    );
    assert!(
        step.contains("is not reused, a new one is taken"),
        "a stale backup is still reused"
    );
}

#[test]
fn step_11_says_what_the_backup_service_did() {
    let s = read("scripts/first-run.sh");
    let step = upgrade_step(&s, 11);
    assert!(
        !step.contains("ok \"tapectl-backup.service ran\""),
        "step 11 still reports success whatever the service did"
    );
    assert!(step.contains("-newermt"), "no check for a copy written");
    assert!(
        step.contains("exited 75") && step.contains("wrote NO copy"),
        "exit 75 is not named"
    );
}

#[test]
fn step_7_leaves_the_host_home_pointer_alone_under_home() {
    let s = read("scripts/first-run.sh");
    // home_pointer: under --home only the caller's TAPECTL_HOME_POINTER, never
    // the host's /etc/tapectl/home; without --home the host's is the default.
    let at = s.find("home_pointer() {").expect("home_pointer");
    let body = &s[at..at + s[at..].find("\n}\n").expect("home_pointer's end")];
    let (under_home, otherwise) = body
        .split_once("else")
        .expect("home_pointer has an --home branch and an else");
    assert!(
        under_home.contains("if [ -n \"$HOME_DIR\" ]")
            && under_home.contains("${TAPECTL_HOME_POINTER:-}")
            && !under_home.contains("/etc/tapectl/home"),
        "under --home the pointer falls back to the host's: {body}"
    );
    assert!(
        otherwise.contains("${TAPECTL_HOME_POINTER:-/etc/tapectl/home}"),
        "without --home the host's pointer is the default: {body}"
    );
    // Positive control: the host's path appears in the script at all, so the
    // count below searched something.
    assert!(s.contains("/etc/tapectl/home"));
    // Every place step 7 names the pointer goes through home_pointer.
    assert_eq!(
        s.matches("${TAPECTL_HOME_POINTER:-/etc/tapectl/home}")
            .count(),
        1,
        "a pointer default outside home_pointer"
    );
    // The ops-group block (it writes the pointer) runs only with one.
    let at = s.find("THE OPS GROUP.").expect("the ops-group block");
    let line = s[..at]
        .lines()
        .rev()
        .find(|l| l.starts_with("if [ -n \"$OPS_GROUP\""))
        .expect("the ops-group block's condition");
    assert!(
        line.contains("[ -n \"$(home_pointer)\" ]"),
        "the block that writes the pointer is not guarded by home_pointer: {line}"
    );
    // The stale-pointer removal before init removes only home_pointer's.
    assert!(
        s.contains("_ptr=\"$(home_pointer)\"\n  if [ -n \"$_ptr\" ]"),
        "the stale-pointer removal does not go through home_pointer"
    );
}

#[test]
fn the_rollback_puts_the_old_releases_wrappers_back_too() {
    let s = read("scripts/first-run.sh");
    let step = upgrade_step(&s, 13);
    assert!(
        step.contains("--from 14 --to 14") && step.contains("checkout v%s"),
        "step 13's rollback is the binary alone: {step}"
    );
    let doc = read("docs/install.md");
    let at = doc.find("**Rolling back.**").expect("Rolling back");
    let sec = &doc[at..at + 3500];
    assert!(sec.contains("--from 14 --to 14"), "{sec}");
}

#[test]
fn install_md_agrees_with_tapectl_op_on_volume_init() {
    let wrapper = read("contrib/systemd/tapectl-op.in");
    assert!(
        wrapper.contains("compact-read | init | identify)"),
        "tapectl-op.in no longer lists init as a tape command"
    );
    let doc = read("docs/install.md");
    assert!(doc.contains("`init` and\n`identify`"), "the list");
    assert!(
        !doc.contains("`volume init` is not in the list"),
        "install.md still says volume init is not in tapectl-op's list"
    );
}

// The tape lock's own rules (#543's symlink, #603's directory) are run for real
// in tests/script_tape_lock.rs, against scripts/lib/tape-lock.sh.

/// The text of first-run.sh's (non-upgrade) step `n`: from `hdr n ` to the next `hdr `.
fn first_run_step(script: &str, n: u32) -> String {
    let start = script
        .find(&format!("\nhdr {n} "))
        .unwrap_or_else(|| panic!("no step {n}"));
    let rest = &script[start + 1..];
    let end = rest[5..].find("\nhdr ").map_or(rest.len(), |e| e + 5);
    rest[..end].to_string()
}

/// Round 9 U1 (ADR-0012 item 359): upgrade step 6 re-runs step 14 and says the wrappers
/// are installed, so a declined prompt or a failed installer there must stop the run.
#[test]
fn upgrade_step_6_fails_when_step_14_installed_nothing() {
    let s = read("scripts/first-run.sh");
    let child = &s[s.find("\nupgrade_child() {").unwrap()..];
    let child = &child[..child.find("\n}\n").unwrap()];
    assert!(
        child.contains("FIRST_RUN_UPGRADE_CHILD=1"),
        "upgrade_child does not tell its child it is an upgrade: {child}"
    );
    let step14 = first_run_step(&s, 14);
    let dies = step14
        .lines()
        .filter(|l| l.contains("FIRST_RUN_UPGRADE_CHILD") && l.contains("die "))
        .count();
    assert_eq!(
        dies, 2,
        "step 14 must die under an upgrade on a decline and on a failed install: {step14}"
    );
}

/// Round 9 U3: a kit without the installed binary is stale; under --upgrade step 9
/// regenerates it instead of asking, and step 10's refusal names the answer.
#[test]
fn upgrade_step_9_regenerates_a_kit_without_the_installed_binary() {
    let s = read("scripts/first-run.sh");
    let step9 = first_run_step(&s, 9);
    assert!(
        step9.contains("FIRST_RUN_UPGRADE_CHILD") && step9.contains("tapectl-$_kitv"),
        "step 9 does not look for the installed binary's copy in an existing kit: {step9}"
    );
    assert!(
        upgrade_step(&s, 10).contains("answer y"),
        "step 10's refusal does not name the answer"
    );
}

/// Round 9 U9: the tidy lists a directory as a Heir Kit only when it holds more than
/// COVER.txt, and the mhvtl fixture's old kit then needs a catalog.db.age.
#[test]
fn upgrade_tidy_takes_a_cover_txt_folder_for_a_kit_only_with_the_catalog() {
    let s = read("scripts/first-run.sh");
    let tidy = upgrade_step(&s, 12);
    assert!(
        tidy.contains("catalog.db.age") && tidy.contains("escrow-kit.html"),
        "the tidy lists any COVER.txt folder as a kit: {tidy}"
    );
    let m = read("scripts/upgrade-mhvtl.sh");
    assert!(
        m.contains("old-kit/catalog.db.age"),
        "the mhvtl fixture's old kit has no catalog.db.age"
    );
}
