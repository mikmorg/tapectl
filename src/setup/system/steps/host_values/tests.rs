use super::super::super::host::{Call, Output};
use super::super::super::service::DirFacts;
use super::testing::{root_dir, World};
use super::*;
use std::path::Path;

const HOME2: &str = r#"
staging-jobs = 2
verify-interval-days = 180
contender-process = ["cargo", "java"]
tar = "/usr/local/bin/tar"
tape-nice = -10
backup-keep = 30
rehearse-work = "/srv/acache/tapectl/rehearsal"
"#;

const DROPIN_DIR: &str = "/etc/systemd/system/tapectl-drive-poll.service.d";
const DROPIN: &str = "/etc/systemd/system/tapectl-drive-poll.service.d/10-paths.conf";

/// Step 3 wrote its part of the defaults file, and the drop-in's folder.
fn after_step_3() -> World {
    let mut world = World::made();
    world.defaults_file("TAPECTL_BACKUP_DIR=/srv/backup\n");
    world.host.with_stat(DROPIN_DIR, root_dir());
    world.root_ok(&["systemctl", "daemon-reload"]);
    world
}

const WORK: &str = "/srv/acache/tapectl/rehearsal";

/// What the service user finds at `dir`, from now on.
fn probes(world: &mut World, dir: &str, found: DirProbe) {
    world.host.script_service(
        &["setup-service", "probe-dir", dir],
        Output::ok(found.to_json()),
    );
}

fn facts(uid: u32, mode: u32) -> DirFacts {
    DirFacts {
        uid,
        gid: uid,
        mode,
        readable: true,
    }
}

fn script_home2(world: &mut World) {
    world.file(HOME2);
    probes(world, WORK, DirProbe::Writable(facts(990, 0o700)));
    world.service_ok(&["config", "set", "staging.jobs", "2"]);
    world.service_ok(&["config", "set", "defaults.verify_interval_days", "180"]);
    world.service_ok(&[
        "config",
        "set",
        "host_check.contender_processes",
        r#"["cargo", "java"]"#,
    ]);
    world.service_ok(&["config", "set", "tar.binary", "/usr/local/bin/tar"]);
}

const HOME2_COMMANDS: [&str; 7] = [
    "config set staging.jobs 2",
    "config set defaults.verify_interval_days 180",
    r#"config set host_check.contender_processes '["cargo", "java"]'"#,
    "config set tar.binary /usr/local/bin/tar",
    "install /etc/default/tapectl",
    "install /etc/systemd/system/tapectl-drive-poll.service.d/10-paths.conf",
    "root systemctl daemon-reload",
];

/// A host with every value set, by [`HOME2`].
fn home2_set() -> World {
    home2_set_reload("no")
}

const NEED_RELOAD: [&str; 5] = [
    "systemctl",
    "show",
    "-p",
    "NeedDaemonReload",
    "tapectl-drive-poll.service",
];

/// [`home2_set`], where systemd says `owed` of a reload.
fn home2_set_reload(owed: &str) -> World {
    let mut world = after_step_3();
    world.host.script_look(
        &NEED_RELOAD,
        Output::ok(format!("NeedDaemonReload={owed}\n")),
    );
    script_home2(&mut world);
    world.mode = Mode::Yes;
    world.run(&HostValues).unwrap();
    let config = world.config();
    config.staging_jobs = 2;
    config.verify_interval_days = 180;
    config.contender_processes = vec!["cargo".into(), "java".into()];
    config.tar_binary = "/usr/local/bin/tar".into();
    world
}

#[test]
fn a_fresh_host_gets_every_value_asked_for_after_one_yes() {
    for (mode, input) in [(Mode::Ask, "y\n"), (Mode::Yes, "")] {
        let mut world = after_step_3();
        script_home2(&mut world);
        world.mode = mode;
        world.input = input.into();
        world.run(&HostValues).unwrap();
        assert_eq!(world.changes(), HOME2_COMMANDS);
        world.every_command_parses();
        let files = world.host.installed();
        assert_eq!(
            files[Path::new("/etc/default/tapectl")].content,
            "TAPECTL_BACKUP_DIR=/srv/backup\n\
             TAPECTL_TAPE_NICE=-10\n\
             TAPECTL_TAPE_IONICE=-c2 -n0\n\
             TAPECTL_BACKUP_KEEP=30\n\
             TAPECTL_REHEARSE_WORK=/srv/acache/tapectl/rehearsal\n"
        );
        let dropin = &files[Path::new(DROPIN)];
        assert_eq!((dropin.mode, dropin.owner.as_str()), (0o644, "root"));
        assert_eq!(
            dropin.content,
            unit_dropin(
                &[
                    "/var/lib/tapectl",
                    "/var/log/tapectl",
                    "/var/lib/tapectl/staging",
                    "/srv/backup"
                ],
                Some(PollPriority {
                    nice: Some(-10),
                    ionice: Some((2, Some(0))),
                })
            )
        );
    }
}

#[test]
fn a_finished_host_is_left_as_it_is() {
    for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
        let mut world = home2_set();
        let before = world.changes().len();
        world.mode = mode;
        assert_eq!(world.done(&HostValues), "the values are as asked");
        assert_eq!(world.changes().len(), before);
    }
}

/// `--answers none` on a finished host names no value, so it moves none.
#[test]
fn a_later_run_that_names_no_value_keeps_the_host_s() {
    let mut world = home2_set();
    world.file("");
    assert_eq!(world.done(&HostValues), "the values are as asked");
}

#[test]
fn a_half_done_host_gets_only_what_is_missing() {
    let mut world = home2_set();
    world.config().tar_binary = "tar".into();
    world.host.remove(Path::new(DROPIN));
    let before = world.changes().len();
    world.run(&HostValues).unwrap();
    assert_eq!(
        world.changes()[before..],
        [
            "config set tar.binary /usr/local/bin/tar",
            "install /etc/systemd/system/tapectl-drive-poll.service.d/10-paths.conf",
            "root systemctl daemon-reload",
        ]
    );
}

/// A run that stopped after the drop-in was in place and before systemd read
/// it: the poll would keep its old priority.
#[test]
fn a_reload_that_was_not_made_is_made() {
    let mut world = home2_set_reload("yes");
    let before = world.changes().len();
    world.mode = Mode::DryRun;
    assert_eq!(world.todo(&HostValues), ["sudo systemctl daemon-reload"]);
    assert_eq!(world.changes().len(), before);
    world.mode = Mode::Ask;
    world.run(&HostValues).unwrap();
    assert_eq!(world.changes()[before..], ["root systemctl daemon-reload"]);
}

/// No flag gives an empty list, so the refusal names a command that does.
#[test]
fn an_empty_list_in_the_answers_file_has_a_way_out_under_yes() {
    let mut world = home2_set();
    let before = world.changes().len();
    world.file("contender-process = []\n");
    let err = world.run(&HostValues).unwrap_err();
    let Some(HostValuesRefusal::ReplacesUnasked {
        flags, commands, ..
    }) = err.refusal()
    else {
        panic!("{err}");
    };
    assert!(flags.is_empty());
    let command = "tapectl-op config set host_check.contender_processes '[]'";
    assert_eq!(commands, &[command]);
    assert!(
        err.to_string()
            .contains(&format!(". Run `{command}` to replace it")),
        "{err}"
    );
    assert_eq!(world.changes().len(), before);
    // `config set` takes it, and the step is then done.
    let edit = crate::config_edit::Edit::Set {
        key: "host_check.contender_processes".into(),
        value: "[]".into(),
    };
    let text = "[host_check]\ncontender_processes = [\"cargo\"]\n";
    let text = crate::config_edit::plan(text, Path::new("config.toml"), &edit)
        .unwrap()
        .new_text;
    let config = crate::config::Config::from_text(&text, Path::new("config.toml")).unwrap();
    world.config().contender_processes = config.host_check().contender_processes;
    assert!(world.config().contender_processes.is_empty());
    assert_eq!(world.done(&HostValues), "the values are as asked");
}

#[test]
fn a_no_changes_nothing_and_says_so() {
    let mut world = after_step_3();
    script_home2(&mut world);
    world.input = "n\n".into();
    world.run(&HostValues).unwrap();
    assert!(world.changes().is_empty());
    let said = world.said();
    assert!(said.contains("Nothing was changed"), "{said}");
    // Root's lines were shown whole, before the question.
    let shown = said
        .find("    sudo install -m 0644 -o root -g root <temporary file> /etc/default/tapectl\n");
    assert!(
        shown.is_some() && shown < said.find("Write these host files?"),
        "{said}"
    );
    assert!(
        said.contains("    sudo systemctl daemon-reload\n"),
        "{said}"
    );
}

#[test]
fn a_dry_run_says_each_value_and_root_line_and_runs_nothing() {
    let mut world = after_step_3();
    script_home2(&mut world);
    world.mode = Mode::DryRun;
    assert_eq!(
        world.todo(&HostValues),
        [
            "set staging.jobs = 2",
            "set defaults.verify_interval_days = 180",
            r#"set host_check.contender_processes = ["cargo", "java"]"#,
            "set tar.binary = /usr/local/bin/tar",
            "set TAPECTL_TAPE_NICE = -10",
            "set TAPECTL_TAPE_IONICE = -c2 -n0",
            "set TAPECTL_BACKUP_KEEP = 30",
            "set TAPECTL_REHEARSE_WORK = /srv/acache/tapectl/rehearsal",
            "sudo install -m 0644 -o root -g root <temporary file> /etc/default/tapectl",
            "sudo install -m 0644 -o root -g root <temporary file> \
             /etc/systemd/system/tapectl-drive-poll.service.d/10-paths.conf",
            "sudo systemctl daemon-reload",
        ]
    );
    assert!(world.changes().is_empty());
}

#[test]
fn a_dry_run_that_could_not_ask_says_the_config_is_not_known() {
    let mut world = World::not_ready();
    world.file(HOME2);
    let lines = world.todo(&HostValues);
    assert!(
        lines[0].contains("not known until step 1 has run"),
        "{lines:?}"
    );
    assert!(lines.contains(&"set staging.jobs = 2".to_string()));
    // The drop-in's folder is not there either.
    assert!(lines.contains(&format!(
        "sudo install -d -m 0755 -o root -g root {DROPIN_DIR}"
    )));
}

#[test]
fn a_missing_drop_in_folder_is_made_first() {
    let mut world = after_step_3();
    world.host.remove(Path::new(DROPIN_DIR));
    world.root_ok(&make_dir(DROPIN_DIR));
    world.mode = Mode::Yes;
    world.run(&HostValues).unwrap();
    assert_eq!(
        world.changes(),
        [
            "install /etc/default/tapectl",
            &format!("root install -d -m 0755 -o root -g root {DROPIN_DIR}"),
            &format!("install {DROPIN}"),
            "root systemctl daemon-reload",
        ]
    );
}

/// The guarantees ledger's G3, #502: a value the host has is named with the
/// new one and asked about; under `--yes` the command line must give it.
#[test]
fn a_value_the_host_has_is_named_and_asked_about_before_it_is_replaced() {
    let other = |world: &mut World| {
        world.file("staging-jobs = 4\nbackup-keep = 7\n");
        world.service_ok(&["config", "set", "staging.jobs", "4"]);
    };
    let mut world = home2_set();
    let before = world.changes().len();
    other(&mut world);
    world.mode = Mode::Ask;
    world.input = "y\n".into();
    world.run(&HostValues).unwrap();
    let said = world.said();
    assert!(said.contains("  staging.jobs: 2 becomes 4\n"), "{said}");
    assert!(
        said.contains("  TAPECTL_BACKUP_KEEP: 30 becomes 7\n"),
        "{said}"
    );
    assert_eq!(said.matches("Change the values named above").count(), 1);
    // The poll's drop-in has the right priority: it is not written again.
    assert_eq!(
        world.changes()[before..],
        ["config set staging.jobs 4", "install /etc/default/tapectl"]
    );

    let mut world = home2_set();
    let before = world.changes().len();
    other(&mut world);
    let err = world.run(&HostValues).unwrap_err();
    let Some(HostValuesRefusal::ReplacesUnasked { changes, flags, .. }) = err.refusal() else {
        panic!("{err}");
    };
    assert_eq!(
        changes,
        &[
            "staging.jobs: 2 becomes 4",
            "TAPECTL_BACKUP_KEEP: 30 becomes 7"
        ]
    );
    assert_eq!(flags, &["--staging-jobs 4", "--backup-keep 7"]);
    assert_eq!(world.changes().len(), before);

    // The way out works.
    world.flags.staging_jobs = Some(4);
    world.flags.backup_keep = Some(7);
    world.run(&HostValues).unwrap();
    assert_eq!(world.changes().len(), before + 2);
}

#[test]
fn turning_the_raise_off_and_on_moves_the_file_and_the_drop_in_together() {
    let mut world = home2_set();
    let before = world.changes().len();
    world.file("");
    world.flags.tape_nice = Some("".into());
    world.run(&HostValues).unwrap();
    let files = [
        "install /etc/default/tapectl",
        "install /etc/systemd/system/tapectl-drive-poll.service.d/10-paths.conf",
        "root systemctl daemon-reload",
    ];
    assert_eq!(world.changes()[before..], files);
    let defaults = &world.host.installed()[Path::new("/etc/default/tapectl")].content;
    // The ionice arguments stay for when it is turned on again.
    assert!(defaults.contains("TAPECTL_TAPE_NICE=\n"), "{defaults}");
    assert!(
        defaults.contains("TAPECTL_TAPE_IONICE=-c2 -n0\n"),
        "{defaults}"
    );
    assert!(world.host.installed()[Path::new(DROPIN)]
        .content
        .contains("Nice=0\n"));

    // The next plain run keeps it off.
    world.flags.tape_nice = None;
    assert_eq!(world.done(&HostValues), "the values are as asked");

    world.flags.tape_nice = Some("-5".into());
    world.run(&HostValues).unwrap();
    assert_eq!(world.changes()[before + 3..], files);
    assert!(world.host.installed()[Path::new(DROPIN)]
        .content
        .contains("Nice=-5\nIOSchedulingClass=best-effort\nIOSchedulingPriority=0\n"));
}

#[test]
fn one_priority_in_another_spelling_is_no_change() {
    let mut world = home2_set();
    world.defaults_file(
        "TAPECTL_BACKUP_DIR=/srv/backup\nTAPECTL_TAPE_NICE=-10\nTAPECTL_TAPE_IONICE=-c 2 -n 0\n\
         TAPECTL_BACKUP_KEEP=30\nTAPECTL_REHEARSE_WORK=/srv/acache/tapectl/rehearsal\n",
    );
    world.flags.tape_ionice = Some("-c2 -n0".into());
    assert_eq!(world.done(&HostValues), "the values are as asked");
}

/// The drop-in names the folders this host has: one step 3 was told not to
/// move is not moved here.
#[test]
fn the_drop_in_keeps_the_folders_the_host_has() {
    let mut world = after_step_3();
    world.flags.backup_dir = Some("/srv/other".into());
    world.mode = Mode::Yes;
    world.run(&HostValues).unwrap();
    let dropin = &world.host.installed()[Path::new(DROPIN)].content;
    assert!(dropin.contains(" /srv/backup\n"), "{dropin}");
    assert!(!dropin.contains("/srv/other"), "{dropin}");
}

#[test]
fn a_config_value_tapectl_refuses_stops_the_step() {
    let mut world = after_step_3();
    world.flags.staging_jobs = Some(3);
    world.mode = Mode::Yes;
    world.host.script_service(
        &["config", "set", "staging.jobs", "3"],
        Output::exited(2, ""),
    );
    let err = world.run(&HostValues).unwrap_err();
    assert!(matches!(err, StepError::CommandFailed { status: 2, .. }));
    assert_eq!(world.changes().len(), 1);
}

#[test]
fn without_a_config_there_is_nothing_to_set_a_value_in() {
    let mut world = World::bare();
    let err = world.run(&HostValues).unwrap_err();
    assert!(matches!(err.refusal(), Some(HostValuesRefusal::NoConfig)));
    assert!(world.changes().is_empty());
}

/// Each key and value is one `config set` takes, and the config then says it.
#[test]
fn config_set_takes_every_key_and_value_as_they_are_given() {
    let mut world = after_step_3();
    script_home2(&mut world);
    world.mode = Mode::Yes;
    world.run(&HostValues).unwrap();
    let mut text = String::from(
        "[staging]\ndirectory = \"/s\"\n[[backends.lto]]\nname = \"lto6\"\n\
         device_tape = \"/dev/tape/by-id/x-nst\"\ngeneration = \"LTO-6\"\n",
    );
    let mut edits: Vec<(String, String)> = world
        .host
        .calls()
        .iter()
        .filter_map(|call| match call {
            Call::Service { args } if args[0] == "config" => {
                Some((args[2].clone(), args[3].clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(edits.len(), 4);
    edits.push((
        "backends.lto[lto6].post_warning_bytes".into(),
        "99008M".into(),
    ));
    edits.push(("defaults.copies_at.home2-rack".into(), "1".into()));
    for (key, value) in edits {
        let edit = crate::config_edit::Edit::Set { key, value };
        text = crate::config_edit::plan(&text, Path::new("config.toml"), &edit)
            .unwrap()
            .new_text;
    }
    let config = crate::config::Config::from_text(&text, Path::new("config.toml")).unwrap();
    assert_eq!(config.staging.jobs, 2);
    assert_eq!(config.defaults.verify_interval_days, 180);
    assert_eq!(config.host_check().contender_processes, ["cargo", "java"]);
    assert_eq!(config.tar.binary, "/usr/local/bin/tar");
    assert_eq!(config.defaults.copies_at["home2-rack"], 1);
}

/// home2's: the folder above is root's, so the service user cannot make it.
#[test]
fn the_rehearsals_folder_is_made_once_where_the_service_user_could_not() {
    let missing = |first: &str| DirProbe::Missing {
        first_missing: first.into(),
    };
    let host = || {
        let mut world = home2_set();
        world.root_ok(&[
            "install", "-d", "-m", "0700", "-o", "tapectl", "-g", "tapectl", WORK,
        ]);
        world.mode = Mode::Ask;
        world
            .host
            .forget_service(&["setup-service", "probe-dir", WORK]);
        probes(&mut world, WORK, missing(WORK));
        world
    };
    let above = "/srv/acache/tapectl";
    let made = ["root install -d -m 0700 -o tapectl -g tapectl /srv/acache/tapectl/rehearsal"];

    let mut world = host();
    probes(&mut world, above, DirProbe::ReadOnly(facts(0, 0o755)));
    assert_eq!(
        world.todo(&HostValues),
        made.map(|line| line.replacen("root", "sudo", 1))
    );
    let before = world.changes().len();
    world.input = "n\n".into();
    world.run(&HostValues).unwrap();
    assert_eq!(world.changes().len(), before, "a no makes nothing");
    world.input = "y\n".into();
    world.run(&HostValues).unwrap();
    assert_eq!(world.changes()[before..], made);

    // It can make its own there, as in the default place.
    let mut world = host();
    probes(&mut world, above, DirProbe::Writable(facts(990, 0o700)));
    assert_eq!(world.done(&HostValues), "the values are as asked");

    // It appeared, or the filesystem above it went, while the person was
    // asked: `install -d` would take the one and make the others.
    for now in [
        DirProbe::ReadOnly(facts(0, 0o700)),
        missing("/srv/acache/tapectl"),
    ] {
        let mut world = host();
        probes(&mut world, WORK, now);
        probes(&mut world, above, DirProbe::ReadOnly(facts(0, 0o755)));
        let before = world.changes().len();
        world.input = "y\n".into();
        world.run(&HostValues).unwrap();
        assert_eq!(world.changes()[before..], [""; 0]);
        assert!(world.said().contains("was not made"), "{}", world.said());
    }

    // Never a folder above it: that one may be another filesystem's.
    let mut world = host();
    world
        .host
        .forget_service(&["setup-service", "probe-dir", WORK]);
    probes(&mut world, WORK, missing(above));
    let note = world.done(&HostValues);
    assert!(note.contains("/srv/acache/tapectl is not there"), "{note}");
}

/// Plan section 16: a folder that is there is never taken, whoever's it is
/// and though it is empty. That the host names it proves nothing: the run
/// that left it alone wrote that name.
#[test]
fn a_rehearsals_folder_that_is_there_is_never_given_to_the_service_user() {
    for mode in [Mode::Yes, Mode::Ask] {
        for (uid, bits) in [(0, 0o700), (0, 0o2700), (0, 0o755), (1000, 0o700)] {
            let mut world = after_step_3();
            world.host.script_look(
                &NEED_RELOAD,
                Output::ok("NeedDaemonReload=no\n".to_string()),
            );
            world.flags.rehearse_work = Some(WORK.into());
            probes(&mut world, WORK, DirProbe::ReadOnly(facts(uid, bits)));
            world.mode = mode;
            let way_out = format!("`sudo chown tapectl:tapectl {WORK}`");
            world.run(&HostValues).unwrap();
            assert!(world.said().contains(&way_out), "{}", world.said());
            // The host names it now, and the next run leaves it all the same.
            let named = world.host.installed()[Path::new("/etc/default/tapectl")]
                .content
                .clone();
            assert!(named.contains(WORK), "{named}");
            let note = world.done(&HostValues);
            assert!(note.contains(&way_out), "{note}");
            world.run(&HostValues).unwrap();
            let changes = world.changes();
            assert!(!changes.iter().any(|c| c.contains(WORK)), "{changes:?}");
        }
    }
}
