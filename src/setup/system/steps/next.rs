//! Step 13 of 13, `next`: next.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: prints the first tape's commands for this host, and "copy the private
//! > keys off this machine"
//! >
//! > Done when: never
//! >
//! > Was: 14
//!
//! Setup writes no production tape, so this step only prints (the ledger's
//! G27). While the catalog holds no volume it prints the first two copies'
//! commands, each one write with `--full-confirm` and `--move-to`, then the
//! Heir Kit's. On any other host it prints what `status` names next and no
//! first-tape command; "no tape is owed" is said only when `status` was read
//! and counts nothing to write. Every command printed is one the program
//! accepts (`printed_commands_parse`).

use super::check::Operator;
use super::timers::{by_hand, survey, TimerState};
use super::{rehearsal, Cx, Step, StepError, StepState};
use crate::setup::label_prefix;
use crate::setup::system::answers::recorded_answers;
use crate::setup::system::host::display_line;
use crate::setup::system::places::{OPS_GROUP, SERVICE_USER};
use crate::setup::system::ServiceSide;

/// `tapectl setup --system` as it has to be typed on this host: a host that
/// recorded an answers file refuses a run that does not name one.
pub(in crate::setup::system) fn setup_again(cx: &Cx) -> String {
    let answers = match &cx.answers.answers_file {
        Some(file) => Some(file.to_string()),
        None => cx
            .host
            .read(&cx.places.defaults_file())
            .and_then(|text| recorded_answers(&text))
            .map(|_| "none".to_string()),
    };
    let mut argv = vec!["tapectl".to_string(), "setup".into(), "--system".into()];
    if let Some(answers) = answers {
        argv.extend(["--answers".to_string(), answers]);
    }
    display_line(&argv)
}

/// `tapectl-op ARGS`, quoted as a shell needs it. A `<PLACEHOLDER>` is left
/// as it is.
fn op(args: &[&str]) -> String {
    let words: Vec<String> = args
        .iter()
        .map(|word| match word.starts_with('<') && word.ends_with('>') {
            true => word.to_string(),
            false => display_line(&[word.to_string()]),
        })
        .collect();
    format!("    tapectl-op {}", words.join(" "))
}

/// Whether the archive is known to have no escrow key (`--no-escrow`). It has
/// no Heir Kit either: `key escrow-kit` refuses there.
fn no_escrow_key(cx: &Cx) -> bool {
    let archive = cx.state.archive.as_ref();
    archive.is_some_and(|archive| !archive.escrow_key)
}

/// The commands of the first two copies.
fn first_tape(cx: &Cx) -> Result<Vec<String>, StepError> {
    let config = cx.state.config.facts();
    let drives = config.map(|c| c.drives.as_slice()).unwrap_or_default();
    let Some(device) = rehearsal::drive(cx)? else {
        return Ok(vec![format!(
            "The first tape: no drive is configured yet. Connect it, then run `{}`",
            setup_again(cx)
        )]);
    };
    let drive = drives.iter().find(|d| d.device == device.as_str());
    let prefix = label_prefix(drive.map_or("LTO-6", |d| d.generation.as_str()));
    let labels = [format!("{prefix}-0001"), format!("{prefix}-0002")];

    let mut lines = Vec::new();
    let collection = match config.and_then(|c| c.collections.first()) {
        Some(collection) => collection.name.clone(),
        None => {
            lines.push(
                "No collection is set up. Name the folder whose subfolders are your units:"
                    .to_string(),
            );
            lines.push(format!(
                "    {} --collection <NAME> --collection-root <FOLDER>",
                setup_again(cx)
            ));
            "<NAME>".to_string()
        }
    };

    // The order the answers gave them in, not the catalog's: the first is
    // where the person keeps copy 1. Only a shelf: a tape is not carried to
    // a warehouse.
    let shelves: Vec<&str> = cx
        .state
        .archive
        .iter()
        .flat_map(|archive| &archive.locations)
        .filter(|place| place.kind == "shelf")
        .map(|place| place.name.as_str())
        .collect();
    let mut places: Vec<&str> = cx
        .answers
        .locations
        .value
        .iter()
        .map(|place| place.name.as_str())
        .filter(|name| shelves.contains(name))
        .collect();
    for shelf in &shelves {
        if !places.contains(shelf) {
            places.push(shelf);
        }
    }
    let first = places.first().copied().unwrap_or("<FIRST-PLACE>");
    let second = places.get(1).copied().unwrap_or("<SECOND-PLACE>");
    for missing in [first, second] {
        if missing.starts_with('<') {
            lines.push(format!(
                "The two copies belong in two places. Add {missing} first:"
            ));
            lines.push(op(&["location", "add", missing]));
        }
    }

    // With one drive no command needs it named.
    let named = |args: &[&str]| {
        let mut args = args.to_vec();
        if drives.len() > 1 {
            args.extend(["--device", device.as_str()]);
        }
        op(&args)
    };
    lines.push("The first tape, in tmux. See how the units pack into tapes:".to_string());
    lines.push(named(&["collection", "plan"]));
    lines.push(format!("Copy 1: load a blank cartridge in {device}, then:"));
    lines.push(named(&[
        "collection",
        "run",
        &collection,
        "--label",
        &labels[0],
        "--init",
        "--full-confirm",
        "--move-to",
        first,
    ]));
    lines.push("Copy 2: load the next blank cartridge, then:".to_string());
    lines.push(named(&[
        "volume",
        "write",
        &labels[1],
        "--init",
        "--full-confirm",
        "--move-to",
        second,
    ]));
    lines.push(
        "Each reads its whole tape back, which is that tape's first full verify. A collection \
         larger than one cartridge goes on to the next, and `status` names each."
            .to_string(),
    );
    if no_escrow_key(cx) {
        return Ok(lines);
    }
    lines.push("Then the Heir Kit again, so that it lists the new tapes:".to_string());
    lines.push(op(&[
        "key",
        "escrow-kit",
        cx.answers.kit_out.value.as_str(),
        "--age-dir",
        &cx.places.lib_dir().to_string_lossy(),
    ]));
    Ok(lines)
}

/// What a host that has tapes does next: `status`'s own words.
fn next_of_status(cx: &mut Cx) -> Result<Vec<String>, StepError> {
    let out = cx.host.service(&["--json", "status"])?;
    let screen: serde_json::Value = serde_json::from_str(&out.stdout).unwrap_or_default();
    let units = &screen["units"];
    let count = |value: &serde_json::Value| match value {
        serde_json::Value::Array(all) => Some(all.len() as u64),
        value => value.as_u64(),
    };
    // `None`: not said, which is not none.
    let owed = [
        &units["pending"],
        &units["staged"],
        &units["under_copied"],
        // With one of the rest "none" would be a guess. Units whose floor is
        // not known, folders that are no unit yet, writes not finished.
        &units["policy_unresolvable"],
        &units["unsynced_folders"],
        // Units whose source could not be read: they may have changed.
        &units["not_scanned"],
        &screen["interrupted"],
    ]
    .into_iter()
    .try_fold(0, |sum, value| Some(sum + count(value)?));
    let (true, Some(owed), Some(next)) = (out.success(), owed, screen["next"].as_array()) else {
        return Ok(vec![format!(
            "What is owed could not be read (`status` exited {}). Ask it again:",
            out.status
        )]
        .into_iter()
        .chain([op(&["status"])])
        .collect());
    };
    let mut lines = Vec::new();
    if owed == 0 {
        lines.push("No tape is owed: every unit has the copies its policy asks for.".to_string());
    }
    let again = setup_again(cx);
    let next: Vec<String> = next
        .iter()
        .filter_map(|command| command.as_str())
        .map(|command| {
            let command = command
                .replace("tapectl ", "tapectl-op ")
                .replace("tapectl-op rehearse", "tapectl rehearse")
                .replace("tapectl-op setup", "tapectl setup");
            match command.strip_prefix("tapectl setup") {
                Some(rest) => {
                    let rest = rest.strip_prefix(" --system").unwrap_or(rest);
                    format!("    {again}{rest}")
                }
                None => format!("    {command}"),
            }
        })
        .collect();
    if !next.is_empty() {
        lines.push("What `status` names next:".to_string());
        lines.extend(next);
    }
    Ok(lines)
}

/// What setup leaves undone, one line each.
fn owed(cx: &mut Cx) -> Result<Vec<String>, StepError> {
    let mut lines = Vec::new();
    let again = setup_again(cx);
    if cx.state.upgrade_pending.is_some() {
        lines.push(format!("the upgrade is not finished: `{again}`"));
    }
    if cx.state.escrow_not_confirmed {
        lines.push(format!(
            "the escrow secret is not confirmed as written down: `{again}` asks for it"
        ));
    }
    if cx.state.rehearsal.is_none() {
        lines.push(match rehearsal::drive(cx)? {
            Some(device) => format!(
                "this build has no green rehearsal on this host. Before the first production \
                 tape, load a test cartridge and run `{}`",
                rehearsal::by_hand(&device)
            ),
            None => "this build has no green rehearsal on this host, and there is no drive for \
                     one yet"
                .to_string(),
        });
    }
    if no_escrow_key(cx) {
        lines.push(format!(
            "this archive has no escrow key: an heir can open nothing. Every tape written before \
             there is one stays closed to it. `tapectl-op key generate --escrow` makes one, \
             `tapectl-op key import --escrow FILE.pub` takes one you have. Then `{again}` makes \
             the Heir Kit"
        ));
    } else if cx.state.heir_kit.is_none()
        // The state knows the default folder only.
        && cx.answers.kit_out.value.as_path() == cx.places.heir_kit_dir()
    {
        lines.push(format!("there is no Heir Kit: `{again}` makes it"));
    }
    // A look that fails is step 10's to report, and it has.
    if let Ok(Some(timers)) = survey(cx) {
        let off = timers.all(TimerState::Off);
        if !off.is_empty() && cx.state.upgrade_pending.is_none() {
            lines.push(format!(
                "{} not enabled: `{}`",
                off.join(", "),
                by_hand(&off)
            ));
        }
    }
    Ok(lines)
}

/// The copy of the private keys, which nothing scheduled makes.
fn keys_off_this_machine(cx: &Cx) -> Vec<String> {
    const FOLDER: &str = "/media/usb/tapectl";
    let mut lines = vec![
        "Copy the private keys off this machine, to a medium you keep as safe as the escrow \
         paper: neither the daily backup nor the Heir Kit has them. Again after each new key."
            .to_string(),
        format!(
            "The service user writes them. Use an ext4 or xfs medium, mounted with `sudo mount` \
             at a folder every account can enter (here /media/usb), and give {SERVICE_USER} a \
             folder on it:"
        ),
        format!("    sudo install -d -m 0700 -o {SERVICE_USER} -g {SERVICE_USER} {FOLDER}"),
        op(&[
            "db",
            "backup",
            &format!("{FOLDER}/tapectl.db"),
            "--include-keys",
        ]),
        format!(
            "    sudo cp {} {FOLDER}/",
            cx.places.config_file().display()
        ),
    ];
    if !no_escrow_key(cx) {
        lines.push(format!(
            "And keep a copy of the Heir Kit off it: {}",
            cx.answers.kit_out.value
        ));
    }
    lines
}

/// Step 13, `next`.
pub struct Next;

impl Step for Next {
    fn name(&self) -> &'static str {
        "next"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        let what = "print the commands for the next tape, and what is still owed";
        Ok(StepState::Todo(vec![match cx.service_side {
            ServiceSide::Ready => what.to_string(),
            _ => format!("{what}: neither is known until step 1 has run"),
        }]))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        let operator = Operator::of(cx)?;
        let mut lines = Vec::new();
        match operator {
            Operator::Now => {}
            Operator::NewLogin(_) => lines.push(format!(
                "Log out and in again first: this login does not have the group {OPS_GROUP} yet."
            )),
            Operator::NotAMember => lines.push(format!(
                "The commands below are for {}, the operator's login.",
                cx.answers.operator_login.value
            )),
        }
        let volumes = cx.state.archive.as_ref().map_or(0, |a| a.volumes);
        let owed = owed(cx)?;
        if !owed.is_empty() {
            lines.push("Still owed:".to_string());
            lines.extend(owed.iter().map(|line| format!("  - {line}")));
        }
        lines.extend(match volumes {
            0 => first_tape(cx)?,
            _ => next_of_status(cx)?,
        });
        lines.extend(keys_off_this_machine(cx));
        lines.push("Where things stand, and the next command, at any time:".to_string());
        lines.push(op(&["status"]));
        for line in lines {
            cx.say(&format!("  {line}"));
        }
        Ok(())
    }
}

/// Each `tapectl` and `tapectl-op` command `text` prints is one the program
/// accepts; the commands, as they were checked. The two this build's command
/// line may not have yet (`setup --system`, `rehearse`) are passed over until
/// it has them.
#[cfg(test)]
pub(in crate::setup::system) fn printed_commands_parse(text: &str) -> Vec<String> {
    use crate::cli::remedy_commands::{assert_parses, named_commands};
    use clap::CommandFactory;
    let cli = crate::cli::Cli::command();
    let has_rehearse = cli.find_subcommand("rehearse").is_some();
    let has_system = cli.find_subcommand("setup").is_some_and(|setup| {
        setup
            .get_arguments()
            .any(|a| a.get_long() == Some("system"))
    });
    let named = named_commands(&text.replace("tapectl-op ", "tapectl "), &[]);
    for command in &named {
        // `status` puts a remark after two spaces; it is joined by now.
        let command = command.split(" (").next().unwrap();
        if (command.starts_with("tapectl rehearse") && !has_rehearse)
            || (command.starts_with("tapectl setup --system") && !has_system)
        {
            continue;
        }
        assert_parses(command);
    }
    named
}

#[cfg(test)]
mod tests {
    use super::super::check::bench::{set_up, Bench, DEVICE};
    use super::super::timers::script_timers;
    use super::*;
    use crate::setup::system::host::Output;
    use crate::setup::system::state::{
        ArchiveState, CollectionFacts, ConfigFacts, ConfigState, DriveFacts, HeirKitFacts,
        RehearsalRecord,
    };

    fn config(state: &mut ArchiveState) -> &mut ConfigFacts {
        match &mut state.config {
            ConfigState::Loaded(facts) => facts,
            other => panic!("{other:?}"),
        }
    }

    /// Everything is done; no tape is written.
    fn bench() -> Bench {
        let mut bench = Bench::new();
        script_timers(&mut bench.host, [TimerState::On; 3]);
        let state = &mut bench.state;
        config(state).collections = vec![CollectionFacts {
            name: "photos".into(),
            root: "/srv/photos".into(),
            tenant: "op".into(),
            unit_depth: 1,
            no_dotfiles: false,
        }];
        state.rehearsal = Some(RehearsalRecord {
            at: "2026-12-28T01:02:03Z".into(),
            serial: "TEST01".into(),
            version: "tapectl 2.6.0".into(),
            host: "home2".into(),
        });
        state.heir_kit = Some(HeirKitFacts {
            dir: "/var/cache/tapectl/heir-kit".into(),
            version: "2.6.0".into(),
        });
        bench
    }

    /// The commands printed, each checked against the command line.
    fn commands(bench: &mut Bench) -> Vec<String> {
        bench.run(&Next).unwrap();
        printed_commands_parse(&bench.said())
    }

    #[test]
    fn the_first_tapes_commands_are_this_hosts() {
        let mut bench = bench();
        assert_eq!(
            commands(&mut bench),
            [
                "tapectl collection plan",
                "tapectl collection run photos --label L6-0001 --init --full-confirm --move-to home",
                "tapectl volume write L6-0002 --init --full-confirm --move-to offsite",
                "tapectl key escrow-kit /var/cache/tapectl/heir-kit --age-dir /usr/lib/tapectl",
                "tapectl db backup /media/usb/tapectl/tapectl.db --include-keys",
                "tapectl status",
            ]
        );
        let said = bench.said();
        // The service user writes the keys, so the folder is its own.
        let folder = "    sudo install -d -m 0700 -o tapectl -g tapectl /media/usb/tapectl\n";
        let backup = said.find("tapectl-op db backup").unwrap();
        assert!(said.find(folder).unwrap() < backup, "{said}");
        assert!(said.contains("    sudo cp /etc/tapectl/config.toml /media/usb/tapectl/\n"));
        assert!(said.contains(&format!("load a blank cartridge in {DEVICE}")));
        assert!(said.contains("tapectl-op collection run"), "{said}");
        assert!(!said.contains("Still owed"), "{said}");
        assert!(!said.contains("Log out"), "{said}");
        assert!(bench.lines().is_empty(), "it only prints");
    }

    /// The places come in the answers' order, and two drives are told apart.
    #[test]
    fn two_drives_and_places_of_this_hosts_own_are_named() {
        let mut bench = bench();
        config(&mut bench.state).drives.push(DriveFacts {
            name: "lto5".into(),
            device: "/dev/tape/by-id/scsi-HU5-nst".into(),
            generation: "LTO-5".into(),
            post_warning_bytes: None,
        });
        bench.flags.device = Some("/dev/tape/by-id/scsi-HU5-nst".into());
        bench.flags.location = vec!["offsite".into(), "home".into()];
        let commands = commands(&mut bench);
        assert_eq!(
            commands[..3],
            [
                "tapectl collection plan --device /dev/tape/by-id/scsi-HU5-nst",
                "tapectl collection run photos --label L5-0001 --init --full-confirm --move-to \
                 offsite --device /dev/tape/by-id/scsi-HU5-nst",
                "tapectl volume write L5-0002 --init --full-confirm --move-to home --device \
                 /dev/tape/by-id/scsi-HU5-nst",
            ]
        );
    }

    #[test]
    fn a_host_with_no_collection_and_one_place_is_told_what_comes_first() {
        let mut bench = bench();
        config(&mut bench.state).collections.clear();
        bench.state.archive.as_mut().unwrap().locations.truncate(1);
        let commands = commands(&mut bench);
        assert_eq!(
            commands[..4],
            [
                "tapectl setup --system --collection placeholder --collection-root placeholder",
                "tapectl location add placeholder",
                "tapectl collection plan",
                "tapectl collection run placeholder --label L6-0001 --init --full-confirm \
                 --move-to home",
            ]
        );
    }

    #[test]
    fn what_is_still_owed_is_named_with_its_command() {
        let mut bench = Bench::new();
        script_timers(
            &mut bench.host,
            [TimerState::On, TimerState::Off, TimerState::On],
        );
        bench.facts.groups = vec!["op".into()];
        bench.state.escrow_not_confirmed = true;
        commands(&mut bench);
        let said = bench.said();
        for part in [
            "Log out and in again first",
            "Still owed:",
            "escrow secret is not confirmed",
            "no green rehearsal",
            "there is no Heir Kit",
            "`sudo systemctl enable --now tapectl-backup.timer`",
        ] {
            assert!(said.contains(part), "{part} in {said}");
        }
    }

    /// `key escrow-kit` refuses there, and setup makes no kit.
    #[test]
    fn an_archive_with_no_escrow_key_is_told_of_the_key_and_of_no_kit() {
        let mut bench = bench();
        bench.state.heir_kit = None;
        bench.state.archive.as_mut().unwrap().escrow_key = false;
        let commands = commands(&mut bench);
        assert!(
            commands.contains(&"tapectl key generate --escrow".to_string()),
            "{commands:?}"
        );
        assert!(
            !commands.iter().any(|c| c.contains("escrow-kit")),
            "{commands:?}"
        );
        let said = bench.said();
        assert!(said.contains("has no escrow key"), "{said}");
        assert!(!said.contains("there is no Heir Kit"), "{said}");
        assert!(!said.contains("copy of the Heir Kit"), "{said}");
    }

    #[test]
    fn a_host_with_no_drive_gets_no_tape_command() {
        let mut bench = bench();
        config(&mut bench.state).drives.clear();
        commands(&mut bench);
        let said = bench.said();
        assert!(said.contains("no drive is configured yet"), "{said}");
        assert!(!said.contains("collection run"), "{said}");
    }

    fn with_tapes(status: Output) -> Bench {
        let mut bench = bench();
        bench.state.archive.as_mut().unwrap().volumes = 2;
        bench.host.script_service(&["--json", "status"], status);
        bench
    }

    fn screen(under_copied: &[&str], pending: u64, next: &[&str]) -> Output {
        Output::ok(
            serde_json::json!({
                "units": {
                    "pending": pending,
                    "staged": [],
                    "under_copied": under_copied,
                    "policy_unresolvable": [],
                    "unsynced_folders": 0,
                    "not_scanned": [],
                },
                "interrupted": [],
                "next": next,
            })
            .to_string(),
        )
    }

    /// The ledger's X7.
    #[test]
    fn a_host_with_tapes_gets_statuss_next_step_and_no_first_tape() {
        let mut b = with_tapes(screen(
            &["photos-2024"],
            0,
            &[
                "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <LOCATION>",
                "tapectl volume verify L6-0001  (2 more due)",
            ],
        ));
        let first = commands(&mut b);
        assert_eq!(
            first[..2],
            [
                "tapectl volume write placeholder --init --full-confirm --move-to placeholder",
                "tapectl volume verify L6-0001 (2 more due)",
            ]
        );
        let said = b.said();
        assert!(said.contains("tapectl-op volume write"), "{said}");
        assert!(!said.contains("No tape is owed"), "{said}");
        assert!(!said.contains("0001 --init"), "{said}");

        let mut b = with_tapes(screen(&[], 0, &[]));
        commands(&mut b);
        assert!(b.said().contains("No tape is owed"));
        // A unit never archived is owed one as well.
        let mut b = with_tapes(screen(&[], 1, &["tapectl snapshot create a"]));
        commands(&mut b);
        assert!(!b.said().contains("No tape is owed"));
    }

    #[test]
    fn no_tape_is_owed_is_not_said_over_what_status_could_not_count() {
        for (key, value) in [
            ("/units/policy_unresolvable", serde_json::json!(["a"])),
            ("/units/unsynced_folders", serde_json::json!(2)),
            ("/units/not_scanned", serde_json::json!(["b"])),
            ("/interrupted", serde_json::json!(["L6-0003"])),
        ] {
            let mut doc: serde_json::Value =
                serde_json::from_str(&screen(&[], 0, &[]).stdout).unwrap();
            *doc.pointer_mut(key).unwrap() = value;
            let mut b = with_tapes(Output::ok(doc.to_string()));
            commands(&mut b);
            let said = b.said();
            assert!(!said.contains("No tape is owed"), "{key}: {said}");
            assert!(!said.contains("could not be read"), "{key}: {said}");
        }
    }

    #[test]
    fn a_status_that_cannot_be_read_is_never_no_tape_is_owed() {
        for status in [
            Output::exited(75, r#"{"units":null,"next":null}"#),
            Output::exited(2, ""),
            Output::ok(r#"{"units":null,"next":null,"note":"needs the service user"}"#),
        ] {
            let mut b = with_tapes(status);
            commands(&mut b);
            let said = b.said();
            assert!(said.contains("could not be read"), "{said}");
            assert!(!said.contains("No tape is owed"), "{said}");
        }
    }

    /// Ledger row 22: a run that would be refused is not what is printed.
    #[test]
    fn a_later_run_is_spelled_with_the_answers_word_this_host_needs() {
        let mut bench = bench();
        assert_eq!(bench.with(|cx| setup_again(cx)), "tapectl setup --system");
        let file = bench.with(|cx| cx.places.defaults_file());
        bench
            .host
            .with_file(&file, "TAPECTL_SETUP_ANSWERS=/etc/tapectl/a.toml\n");
        assert_eq!(
            bench.with(|cx| setup_again(cx)),
            "tapectl setup --system --answers none"
        );
        let again = bench.with(|cx| {
            cx.answers.answers_file = Some(
                crate::setup::system::values::CheckedPath::new("--answers", "/etc/tapectl/a.toml")
                    .unwrap(),
            );
            setup_again(cx)
        });
        assert_eq!(
            again,
            "tapectl setup --system --answers /etc/tapectl/a.toml"
        );
    }

    #[test]
    fn its_state_prints_nothing_and_looks_at_nothing() {
        let mut bench = Bench::new().dry();
        assert!(matches!(bench.state_of(&Next), StepState::Todo(_)));
        bench.side = ServiceSide::NoAccount;
        bench.state = set_up();
        let StepState::Todo(lines) = bench.state_of(&Next) else {
            panic!("never done")
        };
        assert!(lines[0].contains("not known until") || lines[0].contains("neither is known"));
        assert!(bench.host.calls().is_empty());
    }
}
