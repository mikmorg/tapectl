//! `scripts/first-run.sh` step 13 routes `volume init`'s refusals by phrase
//! (issues #446, #469): two phrases send a tape to `cartridge erase` (a SEALED
//! volume, and a volume of another layout: ADR-0012 item 341, OPS-1), three send the refusals `--force` can override to the overwrite offer, and
//! everything else stops with the refusal's own remedy. The phrases are
//! operator text in `src/volume/write.rs`, so a reworded refusal would silently
//! send a tape down the wrong branch: this test pins both ends.
//!
//! It reads source text, normalising Rust's `\`-newline string continuations,
//! because the refusals are built inside a private decision function.

use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
        .unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// The refusal text as the binary prints it: a `\` at the end of a source
/// line inside a string literal swallows the newline and the next line's
/// leading whitespace.
fn joined_string_continuations(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut lines = src.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(stripped) = line.strip_suffix('\\') {
            out.push_str(stripped);
            if let Some(next) = lines.peek_mut() {
                *next = next.trim_start();
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Each refusal `volume init`/`volume write` can return at the tape contact:
/// the string literals in `write.rs` that begin "refusing to write volume",
/// cut at their closing quote. Test code that merely mentions a phrase (an
/// assertion, a fixture) is not a refusal and is not counted.
fn refusal_literals(joined: &str) -> Vec<String> {
    let opener = "\"refusing to write volume";
    let mut out = Vec::new();
    let mut rest = joined;
    while let Some(at) = rest.find(opener) {
        let body = &rest[at + 1..];
        let mut end = body.len();
        let bytes = body.as_bytes();
        for i in 0..bytes.len() {
            if bytes[i] == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
                end = i;
                break;
            }
        }
        out.push(body[..end].to_string());
        rest = &body[end..];
    }
    out
}

/// (phrase, the step-13 branch it selects)
const ROUTED: &[(&str, &str)] = &[
    ("already carries a SEALED volume", "cartridge erase"),
    // ADR-0012 item 341 (OPS-1): a Layout 2 tape (1.9.2's) in front of a
    // 2.x `volume init`, as on home2's fresh start (docs/handoff.md).
    ("holds a volume of another layout", "cartridge erase"),
    ("identifies a DIFFERENT volume", "the --force offer"),
    ("File 0 is EMPTY", "the --force offer"),
    ("is not provably blank", "the --force offer"),
];

/// The lines of step 13 that route on `volume init`'s output: a `grep` over
/// `$INIT_OUT`. Prose (an `explain` paragraph) may use the same words and
/// must not satisfy the test.
fn routing_lines(script: &str) -> String {
    script
        .lines()
        .filter(|l| l.contains("grep") && l.contains("\"$INIT_OUT\""))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_phrase_step_13_routes_on_is_in_a_volume_init_refusal() {
    let script = routing_lines(&read("scripts/first-run.sh"));
    assert!(
        script.lines().count() >= 4,
        "found {} routing line(s) in step 13; expected the SEALED, --force and device_sg ones",
        script.lines().count()
    );
    let refusals = refusal_literals(&joined_string_continuations(&read("src/volume/write.rs")));
    assert!(
        refusals.len() >= 5,
        "found {} refusal literal(s) in write.rs; expected the SEALED, mismatch, EMPTY and \
         two unreadable-File-0 ones at least, so the extraction is not looking where it should",
        refusals.len()
    );
    for (phrase, branch) in ROUTED {
        assert!(
            script.contains(phrase),
            "first-run.sh no longer routes on {phrase:?} ({branch}): update ROUTED with the script"
        );
        assert!(
            refusals.iter().any(|r| r.contains(phrase)),
            "no refusal in src/volume/write.rs says {phrase:?}, so first-run.sh step 13 can never \
             take {branch} for it: reword the refusal back, or change the script and this test together"
        );
    }
}

/// Each phrase that sends a tape to `cartridge erase` appears in exactly one
/// refusal (the SEALED one, the other-layout one); and the unreadable-File-0
/// refusals, which cite ADR-0003 too, are not routed there (#446).
#[test]
fn only_the_sealed_and_other_layout_refusals_route_to_cartridge_erase() {
    let refusals = refusal_literals(&joined_string_continuations(&read("src/volume/write.rs")));
    let erase: Vec<&str> = ROUTED
        .iter()
        .filter(|(_, b)| *b == "cartridge erase")
        .map(|(p, _)| *p)
        .collect();
    assert_eq!(
        erase.len(),
        2,
        "the SEALED and other-layout phrases: {erase:?}"
    );
    for phrase in &erase {
        assert_eq!(
            refusals.iter().filter(|r| r.contains(phrase)).count(),
            1,
            "the cartridge-erase phrase {phrase:?} must name one refusal only"
        );
    }
    let script = routing_lines(&read("scripts/first-run.sh"));
    assert!(
        !script.contains("ADR-0003"),
        "step 13 routes on \"ADR-0003\" again, which the unreadable-File-0 refusals also cite (#446)"
    );
}

/// ADR-0012 item 341 (OPS-1): the other-layout refusal takes the SAME branch
/// as the SEALED one, the `cartridge erase` offer, not the `--force` offer nor
/// the final `die`: both phrases sit in the one `grep` that opens that branch.
#[test]
fn step_13_offers_cartridge_erase_for_a_volume_of_another_layout() {
    let script = routing_lines(&read("scripts/first-run.sh"));
    let opener: Vec<&str> = script
        .lines()
        .filter(|l| l.contains("elif") && l.contains("already carries a SEALED volume"))
        .collect();
    assert_eq!(
        opener.len(),
        1,
        "expected one `elif grep` opening step 13's cartridge-erase branch: {opener:?}"
    );
    for (phrase, branch) in ROUTED.iter().filter(|(_, b)| *b == "cartridge erase") {
        assert!(
            opener[0].contains(phrase),
            "{phrase:?} does not open step 13's {branch} branch: {}",
            opener[0]
        );
    }
}

/// The overwrite phrases must not appear in the refusals `--force` cannot
/// override, or the script would offer a flag that changes nothing.
#[test]
fn no_force_phrase_appears_in_a_refusal_force_cannot_override() {
    let refusals = refusal_literals(&joined_string_continuations(&read("src/volume/write.rs")));
    let unforceable: Vec<&String> = refusals
        .iter()
        .filter(|r| r.contains("--force cannot override"))
        .collect();
    // Positive control: the SEALED refusal and the unreadable-File-0-on-a-
    // live-cartridge refusal both say it, so an empty search proves nothing.
    assert!(
        unforceable.len() >= 2,
        "found {} refusal(s) saying \"--force cannot override\"; expected at least the SEALED \
         and the live-cartridge ones, so this search is not looking where it should",
        unforceable.len()
    );
    for line in unforceable {
        for (phrase, branch) in ROUTED.iter().filter(|(_, b)| *b == "the --force offer") {
            assert!(
                !line.contains(phrase),
                "a refusal --force cannot override says {phrase:?}, which routes to {branch}: {line}"
            );
        }
    }
}

/// ADR-0012 item 216: with THIS catalog's own sealed volume loaded (its live
/// copy, or one it holds and has not given up), the SEALED refusal offers no
/// erase and says to eject it; step 13 routes that case on the phrase below,
/// before the erase dry run. The phrase is in `SealedHolder::way_on`, appended
/// to the refusal, not in the refusal literal itself: so it is pinned there,
/// in the arms that offer no erase and in none that does.
const EJECT_PHRASE: &str = "Leave it as it is: eject it";

#[test]
fn step_13_routes_this_catalogs_own_sealed_volume_to_eject_on_the_refusals_words() {
    let script = routing_lines(&read("scripts/first-run.sh"));
    assert!(
        script.contains(EJECT_PHRASE),
        "first-run.sh no longer routes on {EJECT_PHRASE:?}: update this test with the script"
    );
    let joined = joined_string_continuations(&read("src/volume/write.rs"));
    let at = joined
        .find("fn way_on(&self)")
        .expect("SealedHolder::way_on, the refusal's way on");
    let body = &joined[at..];
    let body = &body[..body.find("\n}\n").expect("the end of its impl")];
    // Each arm of the match, by the variant that opens it.
    let arms: Vec<&str> = body.split("SealedHolder::").skip(1).collect();
    assert!(
        arms.len() >= 5,
        "found {} arm(s) in way_on; expected LiveCopy, Held, GivenUp, NotHeld and NotAsked, \
         so the split is not looking where it should",
        arms.len()
    );
    let eject: Vec<&&str> = arms.iter().filter(|a| a.contains(EJECT_PHRASE)).collect();
    assert!(
        eject.iter().any(|a| a.starts_with("LiveCopy"))
            && eject.iter().any(|a| a.starts_with("Held")),
        "the live-copy and held arms must say {EJECT_PHRASE:?}: {eject:?}"
    );
    // The positive control of the next check: the erase arms do name it.
    assert!(
        arms.iter().filter(|a| a.contains("{ERASE}")).count() >= 2,
        "the given-up and not-held arms offer the erase: {arms:?}"
    );
    for arm in &arms {
        assert!(
            !(arm.contains(EJECT_PHRASE)
                && (arm.contains("{ERASE}") || arm.contains("cartridge erase"))),
            "an arm that says to eject also offers the erase, so step 13 would refuse a tape \
             init offers to erase: {arm}"
        );
    }
}

/// A `tapectl ...` command line the script prints, with the script's
/// variables filled in, parsed by the CLI.
fn assert_printed_command_parses(line: &str) {
    use clap::Parser;
    let filled = line
        .replace("${OP_CMD}", "tapectl")
        .replace("${NEXT_LABEL}", "L6-0003")
        .replace("${NEXT_PLACE}", "offsite")
        .replace("<unit>", "photos/2019")
        .replace("<collection>", "photos")
        .replace("<LABEL>", "L6-0001")
        .replace("<label>", "L6-0001")
        .replace("<place>", "home");
    for command in filled.split("&&") {
        let argv: Vec<&str> = command.split_whitespace().collect();
        assert_eq!(argv.first(), Some(&"tapectl"), "{command:?} in {line:?}");
        tapectl::cli::Cli::try_parse_from(&argv)
            .unwrap_or_else(|e| panic!("{command:?} is not a command the CLI accepts: {e}"));
    }
}

/// Review 16 CSD-1: when no tape is owed, step 14 does not send the operator
/// to step 13 for new or changed units. Step 13 snapshots and stages EVERY
/// unit, and `stage create` refuses the whole batch for a unit with nothing
/// new (one already copied and released), so that command never reached the
/// write. The branch names what works, and each command it prints parses.
#[test]
fn step_14_names_no_step_13_run_when_no_tape_is_owed() {
    let script = read("scripts/first-run.sh");
    let start = script
        .find("if [ \"${NO_TAPE_OWED:-0}\" = 1 ]; then")
        .expect("step 14 words the no-tape-owed case on its own");
    let branch = &script[start..];
    let branch = &branch[..branch.find("\nelse\n").expect("the branch ends")];
    assert!(
        !branch.contains("--from 13"),
        "no step-13 command where no tape is owed:\n{branch}"
    );
    let commands: Vec<&str> = branch
        .lines()
        // The first is on the assignment's own line.
        .map(|l| l.trim().trim_start_matches("NEXT_HOW=\"").trim())
        .filter(|l| l.starts_with("${OP_CMD} "))
        .map(|l| l.split("   ").next().unwrap().trim_end_matches('"'))
        .collect();
    // Review 16 S6: the line that brings released slices back is here too
    // (a unit released below its copy floor is in this branch's state).
    assert_eq!(commands.len(), 4, "{commands:?}");
    assert!(commands[0].contains("snapshot create") && commands[0].contains("stage create"));
    assert!(commands[1].contains("volume read-slices <unit> --from <label>"));
    assert!(commands[2].contains("volume write ${NEXT_LABEL} --init --full-confirm"));
    assert!(commands[3].contains("collection run <collection> --label ${NEXT_LABEL} --init"));
    for command in commands {
        assert_printed_command_parses(command);
    }
    // A new folder is no unit until the sync registers it, so the sync is
    // named before the run that would otherwise not see it.
    let sync = branch.find("${OP_CMD} collection sync").expect(branch);
    assert!(sync < branch.find("${OP_CMD} collection run").unwrap());
    assert_printed_command_parses("${OP_CMD} collection sync");
    // Positive control: while a copy is owed, step 13 is still named.
    let rest = &script[start + branch.len()..];
    let owed = &rest[..rest.find("\nfi\n").expect("the other branch ends")];
    assert!(owed.contains("--from 13 --label ${NEXT_LABEL}"), "{owed}");
}

/// Review 16 S6: "no tape is owed now" is said only on a count of no unit
/// below its copy floor. With nothing staged owing a copy (`stage list
/// --owing` empty) a unit whose staging was released below its floor still
/// owes one, and only `status` counts it: the script reads that count, and
/// the other wording names `status` and `audit` for the units and their
/// commands. The words the re-entry harness reads (first-run-reentry-mhvtl.sh,
/// E1: every unit at its floor) stay where that count is none.
#[test]
fn step_14_says_no_tape_is_owed_only_when_no_unit_is_below_its_floor() {
    let script = read("scripts/first-run.sh");
    let flag = script.find("NO_TAPE_OWED=1").expect("the flag is set");
    let count = script[flag..]
        .find("tc status --json")
        .map(|at| flag + at)
        .expect("the under-copied count is read from `status --json`");
    assert!(
        script[count..count + 300].contains("[\"units\"][\"under_copied\"]"),
        "by the key `status --json` carries"
    );
    let none = script[count..]
        .find("if [ \"$UNDER14\" = 0 ]; then")
        .map(|at| count + at)
        .expect("the claim is behind the count");
    let other = script[none..]
        .find("\n    else\n")
        .map(|at| none + at)
        .expect("the other wording");
    let end = script[other..]
        .find("\n    fi\n")
        .map(|at| other + at)
        .unwrap();
    assert_eq!(
        script.matches("no tape is owed now").count(),
        1,
        "said in one place"
    );
    assert!(
        script[none..other].contains("no tape is owed now"),
        "and that place is the count of none"
    );
    let below = &script[other..end];
    assert!(below.contains("below their copy floor"), "{below}");
    assert!(
        below.contains("${OP_CMD} status") && below.contains("${OP_CMD} audit"),
        "{below}"
    );
    // The key is one `status --json` has: asked of the binary.
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let tapectl = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_tapectl"))
            .arg("--home")
            .arg(&home)
            .args(args)
            .env("HOME", tmp.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        out.stdout
    };
    tapectl(&["init", "--operator", "op", "--no-escrow"]);
    let status: serde_json::Value =
        serde_json::from_slice(&tapectl(&["status", "--json"])).unwrap();
    assert!(status["units"]["under_copied"].is_array(), "{status}");
}

/// Review 16 S7: while a copy is owed, the write by hand is named first: it
/// works in every state that branch is printed in. Step 13 again is named
/// after it, with the condition under which it reaches the write (it
/// snapshots and stages every unit, and stops at one already copied and
/// released).
#[test]
fn step_14_names_the_write_by_hand_first_while_a_copy_is_owed() {
    let script = read("scripts/first-run.sh");
    let start = script
        .find("if [ \"${NO_TAPE_OWED:-0}\" = 1 ]; then")
        .unwrap();
    let rest = &script[start..];
    let rest = &rest[rest.find("\nelse\n").unwrap()..];
    let owed = &rest[..rest.find("\nfi\n").expect("the branch ends")];
    let how = &owed[owed.find("NEXT_HOW=\"").expect(owed) + "NEXT_HOW=\"".len()..];
    let first = how.lines().next().unwrap().trim();
    assert_eq!(
        first,
        "${OP_CMD} volume write ${NEXT_LABEL} --init --full-confirm --move-to ${NEXT_PLACE}"
    );
    assert_printed_command_parses(first);
    let again = how.find("--from 13 --label ${NEXT_LABEL}").expect(how);
    let condition = how
        .find("only while every unit is still staged or has something new")
        .expect(how);
    assert!(condition < again, "the condition, then the command: {how}");
    // What step 13 does that makes the condition: every unit is passed to
    // `stage create` unless it is already staged with nothing new.
    assert!(script.contains("if ! has_unstaged \"$u\" && staged_already \"$u\"; then"));
    // The heading no longer says "run step 13 again".
    let heading = &script[script.find("The next copy:").expect("the harness's words")..];
    let heading = &heading[..heading.find('\n').unwrap()];
    assert!(!heading.contains("step 13"), "{heading}");
}

/// Review 16 CSD-2: step 13's subset advice names the write by hand. A
/// re-run of the step after `stage create` of a subset can only stage every
/// remaining unit (yes) or stop (no), so "then re-run this step" alone was
/// advice that could not write the subset.
#[test]
fn step_13_subset_advice_names_the_write_by_hand() {
    let script = read("scripts/first-run.sh");
    let at = script.find("To do a subset instead").expect("the advice");
    let advice = &script[at..];
    let advice = &advice[..advice.find('\n').unwrap()];
    let spans: Vec<&str> = advice.split('`').skip(1).step_by(2).collect();
    let write = spans
        .iter()
        .find(|s| s.starts_with("tapectl volume write"))
        .unwrap_or_else(|| panic!("the advice names the write: {advice}"));
    assert!(
        write.contains("--init") && write.contains("--full-confirm"),
        "{write}"
    );
    let stage = advice.find("tapectl stage create <unit>").expect(advice);
    let wrote = advice.find("tapectl volume write").unwrap();
    let rerun = advice.find("--from 13 --label <LABEL>").expect(advice);
    assert!(
        stage < wrote && wrote < rerun,
        "stage, write, then the re-run: {advice}"
    );
    for span in spans.iter().filter(|s| s.starts_with("tapectl ")) {
        assert_printed_command_parses(span);
    }
    // The re-run finds a sealed volume and runs only the post-write block:
    // the state the advice relies on is one step 13 reads.
    assert!(
        read("scripts/lib/volume-state.sh").contains("print(\"sealed\")"),
        "step 13 knows a sealed volume"
    );
}
