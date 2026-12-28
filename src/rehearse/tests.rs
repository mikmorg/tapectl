//! The two halves without a tape, a sudo or the suite: a stub stands in for
//! the suite and for `sg_read_attr`, and [`FakeHost`] for the machine. The
//! signals are in `tests/rehearse.rs`, on real processes.

use std::collections::VecDeque;

use super::*;
use crate::setup::system::host::{Account, FakeHost, FileStat, Output};

use stub::executable;

#[cfg(test)]
mod stub {
    use super::*;

    /// Put the script `text` at `path`, 0755. A child process writes it: a file
    /// this process has open for writing while another test starts a program
    /// cannot be run ("Text file busy"). `tests/common/stub.rs` does the same for
    /// the suites; the source scans follow no `mod` out of `src/`.
    pub(super) fn executable(path: &Path, text: &str) {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
        drop(stdin);
        assert!(child.wait().unwrap().success());
    }
}

const SERIAL: &str = "TESTSERIAL1";
const DEVICE: &str = "/dev/tape/by-id/scsi-TEST-nst";

// ── The service user's half ──────────────────────────────────────────────

/// A folder with a catalog, a stub for each tool and a stub suite.
struct World {
    tmp: tempfile::TempDir,
    side: Side,
}

/// A program that prints `version` for `--version` and else nothing.
fn says_its_version(version: &str) -> String {
    format!("#!/bin/sh\n[ \"$1\" != --version ] || echo '{version}'\n")
}

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let at = |name: &str| tmp.path().join(name);
        for dir in ["home", "tools", "suite", "work", "run"] {
            make_private_dir(&at(dir)).unwrap();
        }
        drop(crate::db::open(&at("home/tapectl.db")).unwrap());
        for tool in TOOLS {
            executable(&at("tools").join(tool.name), "#!/bin/sh\nexit 0\n");
        }
        executable(&at("tools/tar"), &says_its_version("tar (GNU tar) 1.35"));
        executable(&at("tools/age"), &says_its_version("v1.3.2"));
        std::fs::remove_file(at("tools/bash")).unwrap();
        std::os::unix::fs::symlink("/bin/bash", at("tools/bash")).unwrap();
        std::fs::write(at("program"), "this build").unwrap();
        let side = Side {
            db_file: at("home/tapectl.db"),
            state_dir: at("home"),
            tar: "tar".to_string(),
            program: at("program"),
            version: "tapectl 2.6.0".to_string(),
            host: "testhost".to_string(),
            path_var: format!("{}:/usr/bin:/bin", at("tools").display()).into(),
            lib_dir: at("lib"),
            suite_dir: at("suite"),
            tape_lock: TapeLock::Host(at("run")),
            sg_node: |_| Some(PathBuf::from("/nonexistent/sg")),
            group: SuiteGroup::default(),
        };
        let world = World { tmp, side };
        world.chip(0, &format!("  Medium serial number: {SERIAL}     \n"));
        world.suite("exit 0");
        world
    }

    fn at(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// `sg_read_attr` prints `text` and exits `status`.
    fn chip(&self, status: i32, text: &str) {
        std::fs::write(self.at("chip"), text).unwrap();
        executable(
            &self.at("tools/sg_read_attr"),
            &format!(
                "#!/bin/sh\ncat '{}'\nexit {status}\n",
                self.at("chip").display()
            ),
        );
    }

    /// The suite notes that it ran, its arguments and its environment, and
    /// then does `body`.
    fn suite(&self, body: &str) {
        let ran = self.at("ran");
        std::fs::write(
            self.at("suite").join(SUITE_FILE),
            format!(
                "printf '%s\\n' \"$@\" > '{0}'\nenv > '{0}.env'\n{body}\n",
                ran.display()
            ),
        )
        .unwrap();
    }

    fn run(&self) -> Result<Outcome, RehearseError> {
        self.side.run(DEVICE, SERIAL, &self.at("work"), None)
    }

    fn suite_ran(&self) -> bool {
        self.at("ran").exists()
    }

    fn left_in_work(&self) -> usize {
        std::fs::read_dir(self.at("work")).unwrap().count()
    }

    fn sql(&self, sql: &str) {
        crate::db::open(&self.side.db_file)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    /// The run is refused, and nothing was started, made or recorded.
    fn refused(&self) -> RehearseError {
        let refusal = self.run().unwrap_err();
        assert!(!self.suite_ran(), "the suite ran: {refusal}");
        assert_eq!(self.left_in_work(), 0);
        assert!(!self.at("home/rehearsals").exists());
        refusal
    }
}

#[test]
fn a_green_run_is_recorded_for_this_build_and_leaves_nothing() {
    let world = World::new();
    let outcome = world.run().unwrap();
    assert_eq!((outcome.status, &outcome.kept), (0, &None));
    assert_eq!(world.left_in_work(), 0);

    let args = std::fs::read_to_string(world.at("ran")).unwrap();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        [
            "--scenario",
            "first-year",
            "--device",
            DEVICE,
            "--erase",
            "short",
            "--single-cartridge",
            "--i-will-lose-the-cartridge",
            SERIAL
        ]
    );

    // What `setup-service state` reads finds the record, given the same
    // program and host.
    let state = crate::setup::system::state::collect(
        &TapectlPaths::new(world.at("home")),
        &crate::setup::system::state::Surroundings {
            program: world.at("program"),
            version: "2.6.0".into(),
            host: "testhost".into(),
            path_var: OsString::new(),
            heir_kit_dir: world.at("none"),
            upgrade_pending: world.at("none"),
            old_pointer: world.at("none"),
        },
    );
    let record = state.rehearsal.expect("the record is found");
    assert_eq!(record.serial, SERIAL);
    assert_eq!(record.version, "tapectl 2.6.0");
    let sha = sha256_of_file(&world.at("program")).unwrap();
    assert_eq!(
        outcome.record,
        Some(world.at("home/rehearsals").join(&sha[..16]))
    );
}

#[test]
fn the_suite_is_given_the_programs_checked_and_nothing_of_this_process() {
    let world = World::new();
    let mut side = world.side.clone();
    side.tar = world.at("tools/gtar").display().to_string();
    executable(
        &world.at("tools/gtar"),
        "#!/bin/sh\n[ \"$1\" != --version ] || exec echo 'tar (GNU tar) 1.35'\n\
         echo the named tar\n",
    );
    world.suite("tar > \"$(dirname \"$TAPECTL_BIN\")/tar-said\"");
    side.run(DEVICE, SERIAL, &world.at("work"), None).unwrap();
    assert_eq!(
        std::fs::read_to_string(world.at("tar-said")).unwrap(),
        "the named tar\n"
    );

    let env = std::fs::read_to_string(world.at("ran.env")).unwrap();
    let value = |key: &str| {
        env.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("no {key} in {env}"))
            .to_string()
    };
    let work = world.at("work").display().to_string();
    for key in ["HOME", "TMPDIR", "TAPECTL_LIFECYCLE_OUT"] {
        assert!(
            value(key).starts_with(&work),
            "{key} is under the work folder"
        );
    }
    assert_eq!(
        value("TAPECTL_BIN"),
        world.at("program").display().to_string()
    );
    let path = value("PATH");
    let dirs: Vec<&str> = path.split(':').collect();
    assert_eq!(dirs[1], world.at("lib").display().to_string());
    assert!(dirs.contains(&"/usr/sbin"));
    let ours: Vec<&str> = env.lines().filter(|l| l.starts_with("TAPECTL_")).collect();
    assert_eq!(ours.len(), 2, "no other TAPECTL_ variable: {ours:?}");
    assert!(!env.contains("CARGO"), "the environment is not inherited");
}

#[test]
fn a_home_of_ones_own_brings_its_own_tape_lock() {
    let world = World::new();
    let mut side = world.side.clone();
    side.tape_lock = TapeLock::Own;
    world.suite("[ -d \"$(dirname \"$TAPECTL_TAPE_LOCK\")\" ]");
    assert_eq!(
        side.run(DEVICE, SERIAL, &world.at("work"), None)
            .unwrap()
            .status,
        0
    );
}

#[test]
fn a_red_run_keeps_its_folder_its_status_and_writes_no_record() {
    for status in [1, 2, 7] {
        let world = World::new();
        world.suite(&format!("exit {status}"));
        let outcome = world.run().unwrap();
        assert_eq!(outcome.status, status);
        let kept = outcome.kept.expect("the folder is kept");
        assert!(kept.starts_with(world.at("work")) && kept.join("suite").is_dir());
        assert_eq!(kept.metadata().unwrap().mode() & 0o777, 0o700);
        assert_eq!(outcome.record, None);
        assert!(!world.at("home/rehearsals").exists());
    }
}

#[test]
fn a_program_replaced_during_the_run_has_no_record() {
    let world = World::new();
    world.suite("echo another build > \"$TAPECTL_BIN\"");
    assert!(matches!(world.run(), Err(RehearseError::NoRecord { .. })));
    assert!(!world.at("home/rehearsals").exists());
}

#[test]
fn an_interrupted_suite_is_ended_whole_and_is_never_green() {
    let world = World::new();
    // The shell ends well on the signal and leaves a child that lasts.
    let child = world.at("child");
    world.suite(&format!(
        "trap 'exit 0' TERM; (trap '' HUP; sleep 600) & echo $! > '{0}.new'; mv '{0}.new' '{0}'; wait",
        child.display()
    ));
    let checked = world.side.check(None).unwrap();
    let run = RunFolder::make(&world.at("work")).unwrap();
    let status = world
        .side
        .run_suite(&checked, DEVICE, SERIAL, &run, &|| child.exists())
        .unwrap();
    assert_ne!(status, 0, "an interrupted run is not green");
    let pid = std::fs::read_to_string(&child).unwrap();
    let alive = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
        .is_ok_and(|stat| !stat.contains(") Z "));
    assert!(!alive, "the suite's child is gone too");
}

#[test]
fn a_second_signal_kills_a_suite_that_will_not_stop() {
    let world = World::new();
    let started = world.at("started");
    world.suite(&format!(
        "trap '' TERM INT HUP; echo > '{}'; while :; do sleep 1; done",
        started.display()
    ));
    let checked = world.side.check(None).unwrap();
    let run = RunFolder::make(&world.at("work")).unwrap();
    std::thread::scope(|scope| {
        let suite = scope.spawn(|| {
            world
                .side
                .run_suite(&checked, DEVICE, SERIAL, &run, &|| started.exists())
        });
        while !started.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        world.side.group.kill_and_wait();
        assert!(!world.side.group.alive());
        // Killed, or collected by the hook before this thread could.
        assert!(!matches!(suite.join().unwrap(), Ok(0)));
    });
}

#[test]
fn a_chip_that_does_not_answer_or_names_another_cartridge_is_refused() {
    let world = World::new();
    world.chip(2, "Read attribute command: Device not ready\n");
    match world.refused() {
        RehearseError::DriveNotReady { said } => assert!(said.contains("Device not ready")),
        other => panic!("{other:?}"),
    }
    world.chip(5, "Illegal request\n");
    match world.refused() {
        RehearseError::ChipUnreadable { said } => assert!(said.contains("exited 5"), "{said}"),
        other => panic!("{other:?}"),
    }
    world.chip(0, "  Load count: 3\n");
    assert!(matches!(
        world.refused(),
        RehearseError::ChipUnreadable { .. }
    ));
    world.chip(0, "  Medium serial number: OTHER1\n");
    assert!(matches!(
        world.refused(),
        RehearseError::AnotherCartridge { chip, typed } if chip == "OTHER1" && typed == SERIAL
    ));
}

#[test]
fn a_unit_attention_is_read_once_more() {
    let read = |answers: Vec<(i32, &str)>| {
        let mut answers: VecDeque<_> = answers.into();
        let chip = judge_chip(|| {
            let (status, text) = answers.pop_front().expect("no third read");
            Ok(ChipRead {
                status,
                text: text.to_string(),
            })
        });
        assert!(answers.is_empty());
        chip
    };
    let good = "  Medium serial number: S1\n";
    let serial = Chip::Serial {
        serial: "S1".into(),
    };
    assert_eq!(read(vec![(6, "Unit attention"), (0, good)]), serial);
    assert_eq!(read(vec![(99, "unit attention, reset"), (0, good)]), serial);
    assert_eq!(read(vec![(0, good)]), serial);
    assert!(matches!(
        read(vec![(6, "Unit attention"), (2, "Not ready")]),
        Chip::NotReady { .. }
    ));
    assert!(matches!(
        read(vec![(6, "Unit attention"), (6, "Unit attention")]),
        Chip::Unreadable { .. }
    ));
}

#[test]
fn a_cartridge_the_catalog_knows_is_refused_however_it_knows_it() {
    let cartridge = |barcode: &str, serial: &str, operator: &str| {
        format!(
            "INSERT INTO cartridges
                 (barcode, media_type, nominal_capacity, status, serial_number, operator_serial)
             VALUES ('{barcode}', 'LTO-6', 1, 'retired_permanent', {serial}, {operator});"
        )
    };
    let reading = |contact: &str, hook: &str| {
        format!(
            "INSERT INTO mam_journal
                 (contact_id, device_sg, trigger, hook, serial_as_read, ok, tool_argv,
                  tapectl_version)
             VALUES ({contact}, '/dev/sg1', 'x', '{hook}', '{SERIAL}', 1, '[]', '2.6.0');"
        )
    };
    let known = [
        ("its barcode", cartridge(SERIAL, "NULL", "NULL")),
        ("its chip", cartridge("A1", &format!("'{SERIAL}'"), "NULL")),
        (
            "the operator's word",
            cartridge("A1", "NULL", "' testserial1 '"),
        ),
        (
            "a cleaning cartridge",
            format!(
                "INSERT INTO cleaning_cartridges (serial, rated_uses) VALUES ('{SERIAL}', 50);"
            ),
        ),
        (
            "its history",
            format!(
                "INSERT INTO events (entity_type, entity_id, entity_label, action, old_value)
                 VALUES ('cartridge', 1, 'A2', 'updated', '{SERIAL}');"
            ),
        ),
        ("a write's reading", reading("NULL", "volume_init")),
        (
            "a contact with a registered cartridge",
            cartridge("A1", "NULL", "NULL")
                + "INSERT INTO cartridge_contacts (id, cartridge_id, operation, device)
                       VALUES (1, 1, 'volume verify', '/dev/nst0');"
                + &reading("1", "loaded_medium_serial"),
        ),
    ];
    for (how, sql) in known {
        let world = World::new();
        world.sql(&sql);
        assert!(
            matches!(world.refused(), RehearseError::KnownCartridge { .. }),
            "{how}"
        );
    }

    // The drive poll reads whatever is loaded, so a test cartridge that was
    // in the drive for one is not one of the archive's.
    let world = World::new();
    world.sql(
        &("INSERT INTO cartridge_contacts (id, operation, device)
               VALUES (1, 'drive poll', '/dev/nst0');"
            .to_string()
            + &reading("1", "drive_poll")
            + &cartridge("A1", "'ANOTHER'", "NULL")),
    );
    assert_eq!(world.run().unwrap().status, 0);
}

/// A column that records a cartridge's serial or barcode is either asked or
/// named here with the reason it is not: a new one fails until it is.
#[test]
fn every_column_that_names_a_cartridge_is_asked() {
    let conn = crate::db::open_memory().unwrap();
    let columns: Vec<(String, String)> = conn
        .prepare(
            "SELECT m.name, c.name FROM sqlite_master m JOIN pragma_table_info(m.name) c
             WHERE m.type = 'table'
               AND (c.name LIKE '%serial%' OR c.name LIKE '%barcode%')
             ORDER BY 1, 2",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(columns.len() >= 5, "positive control: {columns:?}");
    // A drive's own serial.
    let exempt = [("drives", "serial")];
    for (table, column) in columns {
        let asked = KNOWN_BY
            .iter()
            .any(|k| k.table == table && k.query.contains(&column));
        assert!(
            asked || exempt.contains(&(table.as_str(), column.as_str())),
            "{table}.{column} records a serial and is not asked"
        );
    }
}

#[test]
fn a_catalog_that_cannot_be_read_refuses_every_cartridge() {
    let refused = |world: &World| match world.refused() {
        RehearseError::CatalogUnreadable { why, .. } => why,
        other => panic!("{other:?}"),
    };
    let world = World::new();
    std::fs::remove_file(&world.side.db_file).unwrap();
    refused(&world);
    assert!(!world.at("home/locks").exists(), "nothing is made for it");

    let world = World::new();
    std::fs::write(&world.side.db_file, "no database at all, but some bytes").unwrap();
    refused(&world);

    let world = World::new();
    world.sql("PRAGMA user_version = 9999");
    assert!(refused(&world).contains("newer"));

    let world = World::new();
    world.sql("PRAGMA application_id = 7");
    refused(&world);

    // Rows only in a write-ahead log that a read-only open passes over.
    let world = World::new();
    let mut wal = world.side.db_file.clone().into_os_string();
    wal.push("-wal");
    std::fs::write(&wal, "rows").unwrap();
    assert!(refused(&world).contains("last rows"));

    // A table that should be there and is not.
    let world = World::new();
    world.sql("DROP TABLE cleaning_cartridges");
    refused(&world);
}

#[test]
fn a_catalog_is_read_and_not_changed() {
    let world = World::new();
    let before = std::fs::read(&world.side.db_file).unwrap();
    let names = || {
        let mut names: Vec<_> = std::fs::read_dir(world.at("home"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let files = names();
    assert_eq!(known_in_catalog(&world.side.db_file, SERIAL).unwrap(), None);
    assert_eq!(std::fs::read(&world.side.db_file).unwrap(), before);
    assert_eq!(names(), files);
}

#[test]
fn a_drive_another_command_has_is_refused() {
    let world = World::new();
    let lock = crate::staging::lock::drive_lock_path(&world.side.db_file, DEVICE);
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let file = std::fs::File::create(&lock).unwrap();
    let held = Flock::lock(file, FlockArg::LockExclusive).unwrap();
    assert!(matches!(world.refused(), RehearseError::DriveBusy { .. }));
    assert!(matches!(
        world.side.look(DEVICE),
        Err(RehearseError::DriveBusy { .. })
    ));
    drop(held);
    assert_eq!(world.run().unwrap().status, 0);
}

#[test]
fn the_check_names_what_is_missing_before_anything_else() {
    // Another folder on the PATH may have the tool on the host that runs
    // this: names no host has stand for the missing ones.
    let world = World::new();
    let mut side = world.side.clone();
    side.tar = "no-such-tar".to_string();
    match side.check(None).unwrap_err() {
        RehearseError::ToolsMissing { missing } => {
            assert_eq!(missing.len(), 1);
            assert_eq!(missing[0].tool, "no-such-tar");
        }
        other => panic!("{other:?}"),
    }
    let suite = TOOLS.iter().filter(|tool| tool.suite);
    let tools: Vec<&str> = suite.map(|tool| tool.name).collect();
    assert!(tools.contains(&"python3") && tools.contains(&"mtx"));

    assert!(matches!(
        world.side.check(Some(&world.at("nowhere"))),
        Err(RehearseError::NoSuite { .. })
    ));
    std::fs::remove_dir(world.at("run")).unwrap();
    assert!(matches!(
        world.refused(),
        RehearseError::NoLockFolder { .. }
    ));
}

/// The record a rehearsal of this very process writes is the one that
/// `setup-service state` and `status` look for: the host's name and the
/// program's hash are spelled alike. (`status` in the real program:
/// `tests/setup_system_whole_run.rs`.)
#[test]
fn the_record_of_this_program_is_found_by_state_and_by_status() {
    use crate::setup::system::service::surroundings;
    use crate::setup::system::state::{read_rehearsal, ArchiveState};
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    make_private_dir(&home).unwrap();
    let paths = crate::config::TapectlPaths::new(home.clone());
    let places = SystemPlaces::under(tmp.path());
    let side = Side::of_process(&paths, &places, TapeLock::Host(places.run_dir())).unwrap();
    let hash = side.program_hash().unwrap();
    // As `setup-service state` does, then as `status` does.
    let state = || {
        let printed = crate::setup::system::service::state(&paths, &surroundings(&places));
        ArchiveState::from_json(&printed).unwrap().rehearsal
    };
    let status = || read_rehearsal(&home, &surroundings(&SystemPlaces::host()));
    assert_eq!((state(), status()), (None, None));
    side.record("TEST01", &hash).unwrap();
    let found = state().expect("state finds it");
    assert_eq!(found.serial, "TEST01");
    assert!(!found.host.is_empty());
    assert_eq!(status(), Some(found));
}

/// Found by the suite they would be found on an erased cartridge.
#[test]
fn a_tar_or_an_age_too_old_is_refused_by_the_check() {
    let world = World::new();
    let age = world.at("tools/age");
    executable(&age, &says_its_version("v1.2.1"));
    match world.refused() {
        RehearseError::AgeUnfit { found } => {
            assert!(found.contains("1.2.1"), "{found}");
            assert!(found.contains(age.to_str().unwrap()), "{found}");
        }
        other => panic!("{other:?}"),
    }
    executable(&age, &says_its_version("(devel)"));
    assert!(matches!(world.refused(), RehearseError::AgeUnfit { .. }));
    executable(&age, &says_its_version("v1.3.0"));
    world.side.check(None).unwrap();

    for version in ["tar (GNU tar) 1.34", "bsdtar 3.7.2 - libarchive 3.7.2"] {
        executable(&world.at("tools/tar"), &says_its_version(version));
        match world.refused() {
            RehearseError::TarUnfit { why } => assert!(why.contains("floor"), "{why}"),
            other => panic!("{other:?}"),
        }
    }
}

/// A tarball that was unpacked and not installed has its `age` in
/// `usr/lib/tapectl`, above the suite. It is taken before an older one of the
/// `PATH`, and nothing else of that folder is.
#[test]
fn an_unpacked_suite_brings_its_own_age() {
    let world = World::new();
    executable(&world.at("tools/age"), &says_its_version("v1.2.1"));
    std::fs::create_dir_all(world.at("unpacked/rehearsal")).unwrap();
    executable(&world.at("unpacked/age"), &says_its_version("v1.3.2"));
    executable(&world.at("unpacked/mt"), "#!/bin/sh\necho not this one\n");
    let suite = world.at("unpacked/rehearsal");
    let said = world.at("said");
    std::fs::write(
        suite.join(SUITE_FILE),
        format!("{{ age --version; mt; }} > '{}'\n", said.display()),
    )
    .unwrap();
    let outcome = world
        .side
        .run(DEVICE, SERIAL, &world.at("work"), Some(&suite))
        .unwrap();
    assert_eq!(outcome.status, 0);
    assert_eq!(std::fs::read_to_string(&said).unwrap(), "v1.3.2\n");

    // An installed package's comes before both.
    std::fs::create_dir(world.at("lib")).unwrap();
    executable(&world.at("lib/age"), &says_its_version("v1.4.0"));
    world
        .side
        .run(DEVICE, SERIAL, &world.at("work"), Some(&suite))
        .unwrap();
    assert_eq!(std::fs::read_to_string(&said).unwrap(), "v1.4.0\n");
}

#[test]
fn a_work_folder_is_made_only_beside_what_is_there() {
    let world = World::new();
    let made = world.at("cache");
    assert_eq!(
        world.side.run(DEVICE, SERIAL, &made, None).unwrap().status,
        0
    );
    assert_eq!(made.metadata().unwrap().mode() & 0o777, 0o700);
    assert!(matches!(
        world
            .side
            .run(DEVICE, SERIAL, &world.at("unmounted/cache"), None),
        Err(RehearseError::WorkFolder { .. })
    ));
}

/// home2's own case: the folder is named in `/etc/default/tapectl`, is not
/// there, and belongs in a folder of root's. The check says so, before the
/// timer is stopped and a serial is typed, with the command that makes it.
#[test]
fn a_work_folder_that_cannot_be_used_is_refused_by_the_check() {
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: root may write anywhere");
        return;
    }
    let world = World::new();
    let roots = world.at("roots");
    std::fs::create_dir(&roots).unwrap();
    std::fs::create_dir(roots.join("shared")).unwrap();
    for dir in [roots.join("shared"), roots.clone()] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let check = |work: PathBuf| {
        let action = ServiceAction::Check { work, suite: None };
        serve(&world.side, &action, &mut Vec::new())
    };
    let why = |work: PathBuf| match check(work).unwrap_err() {
        RehearseError::WorkFolder { why, .. } => why,
        other => panic!("{other:?}"),
    };

    let work = roots.join("rehearsal");
    match check(work.clone()).unwrap_err() {
        RehearseError::WorkFolderNotMade { dir, line } => {
            assert_eq!(dir, work);
            assert!(line.starts_with("sudo install -d -m 0700 -o "), "{line}");
            assert!(line.ends_with(&format!(" {}", work.display())), "{line}");
        }
        other => panic!("{other:?}"),
    }
    // One that is there may be others': no command would take it from them.
    assert!(why(roots.join("shared")).contains("may not write"));
    assert!(why(world.at("unmounted/rehearsal")).contains("mounted?"));
    assert!(why(world.at("chip")).contains("not a folder"));

    // One to make, and one that is there; nothing is made by the check.
    assert_eq!(check(world.at("cache")).unwrap(), 0);
    assert_eq!(check(world.at("work")).unwrap(), 0);
    assert!(!world.at("cache").exists());

    // `run` asks it too, before the drive: the chip here would refuse.
    world.chip(2, "Device not ready\n");
    assert!(matches!(
        world.side.run(DEVICE, SERIAL, &work, None),
        Err(RehearseError::WorkFolderNotMade { .. })
    ));
    // In a home of one's own it comes before the question.
    let mut named = request(Mode::Ask, None);
    named.work = Some(CheckedPath::new("--work", work.to_str().unwrap()).unwrap());
    let mut none = Lines(VecDeque::new());
    assert!(matches!(
        alone(&world.side, &named, &work, &mut none, &Transcript::new()),
        Err(RehearseError::WorkFolderNotMade { .. })
    ));
}

#[test]
fn only_a_finished_rehearsals_own_folder_is_tidied() {
    let world = World::new();
    let work = world.at("work");
    let run = |name: &str| {
        std::fs::create_dir(work.join(name)).unwrap();
        std::fs::write(work.join(name).join("REPORT.md"), "12345").unwrap();
        name.to_string()
    };
    let first = run("rehearsal-20260101-000000000-10");
    let second = run("rehearsal-20260102-000000000-11");
    let newest = run("rehearsal-20260103-000000000-12");
    let other = run("photos");
    std::os::unix::fs::symlink(
        work.join("photos"),
        work.join("rehearsal-20250101-000000000-1"),
    )
    .unwrap();
    // One that runs now, however old its name.
    let running = run("rehearsal-20240101-000000000-9");
    let file = std::fs::File::create(work.join(&running).join(RUN_LOCK)).unwrap();
    let _held = Flock::lock(file, FlockArg::LockExclusive).unwrap();

    let names = |runs: Vec<OldRun>| runs.into_iter().map(|r| r.name).collect::<Vec<_>>();
    let old = world.side.old_runs(&work);
    assert_eq!(old[0].bytes, 5);
    assert_eq!(names(old), [first.clone(), second.clone()]);

    let up = "../home".to_string();
    for bad in [&newest, &other, &running, &up] {
        assert!(matches!(
            world.side.tidy(&work, &[first.clone(), bad.clone()]),
            Err(RehearseError::NotARunFolder { .. })
        ));
    }
    assert!(work.join(&first).exists(), "nothing was removed");
    world.side.tidy(&work, &[first.clone(), second]).unwrap();
    assert!(!work.join(&first).exists());
    assert!(work.join(&newest).exists() && work.join("photos/REPORT.md").exists());
    assert!(world.side.old_runs(&world.at("nowhere")).is_empty());
}

// ── The operator's half ──────────────────────────────────────────────────

struct Lines(VecDeque<&'static str>);

impl Answers for Lines {
    fn line(&mut self) -> Result<String, TapectlError> {
        match self.0.pop_front() {
            // A signal at the question.
            Some("^C") => Err(TapectlError::Interrupted("at a question".into())),
            Some(line) => Ok(line.to_string()),
            None => panic!("a question the test did not expect"),
        }
    }
}

const TIMER: &str = "tapectl-drive-poll.timer";
const POLL: &str = "tapectl-drive-poll.service";
const WORK: &str = "/var/cache/tapectl/rehearsal";

fn args(action: ServiceAction) -> Vec<String> {
    service_args(&action)
}

fn strs(words: &[String]) -> Vec<&str> {
    words.iter().map(String::as_str).collect()
}

fn look_args() -> Vec<String> {
    args(ServiceAction::Look {
        device: DEVICE.into(),
    })
}

fn run_args() -> Vec<String> {
    args(ServiceAction::Run {
        device: DEVICE.into(),
        serial: SERIAL.into(),
        work: WORK.into(),
        suite: None,
    })
}

/// What the machine answers.
struct Machine {
    timer: &'static str,
    /// The timer when it is asked again, after a start that failed.
    timer_after: &'static str,
    /// The poll's service, asked before the stop and after it.
    poll: [&'static str; 2],
    chip: String,
    check: i32,
    stop: i32,
    start: i32,
}

impl Default for Machine {
    fn default() -> Machine {
        Machine {
            timer: "active",
            timer_after: "inactive",
            poll: ["inactive", "inactive"],
            chip: format!("{{\"is\":\"serial\",\"serial\":\"{SERIAL}\"}}\n"),
            check: 0,
            stop: 0,
            start: 0,
        }
    }
}

impl Machine {
    /// A host that is set up and answers so.
    fn host(&self) -> FakeHost {
        let mut host = FakeHost::new(SystemPlaces::host());
        host.with_user(Account {
            name: "tapectl".into(),
            uid: 900,
            gid: 900,
            home: "/var/lib/tapectl".into(),
            shell: "/usr/sbin/nologin".into(),
        });
        host.with_stat("/usr/bin/tapectl", FileStat::file(0, 0, 0o755));
        host.with_stat("/etc/tapectl", FileStat::dir(900, 901, 0o2750));
        let says = |state: &str| {
            let status = if state == "active" { 0 } else { 3 };
            Output::exited(status, format!("{state}\n"))
        };
        host.script_look(&["systemctl", "is-active", TIMER], says(self.timer));
        host.script_look(&["systemctl", "is-active", TIMER], says(self.timer_after));
        for state in self.poll {
            host.script_look(&["systemctl", "is-active", POLL], says(state));
        }
        host.script_service(
            &strs(&args(ServiceAction::Check {
                work: WORK.into(),
                suite: None,
            })),
            Output::exited(self.check, ""),
        );
        host.script_service(&strs(&look_args()), Output::ok(self.chip.clone()));
        host.script_service(
            &strs(&args(ServiceAction::Old { work: WORK.into() })),
            Output::ok("[]\n"),
        );
        host.script_root(&["systemctl", "stop", TIMER], Output::exited(self.stop, ""));
        host.script_root(
            &["systemctl", "start", TIMER],
            Output::exited(self.start, ""),
        );
        host
    }
}

fn ready(timer: &'static str) -> FakeHost {
    Machine {
        timer,
        ..Machine::default()
    }
    .host()
}

fn ready_with_chip(answer: &str) -> FakeHost {
    Machine {
        chip: answer.to_string(),
        ..Machine::default()
    }
    .host()
}

fn request(mode: Mode, serial: Option<&str>) -> Request {
    Request {
        mode,
        device: CheckedPath::new("--device", DEVICE).unwrap(),
        serial: serial.map(|s| Word::new("--serial", s).unwrap()),
        work: None,
        suite: None,
    }
}

fn operated(
    host: &mut FakeHost,
    request: &Request,
    typed: &[&'static str],
) -> (Result<i32, RehearseError>, Transcript) {
    let transcript = Transcript::new();
    let mut lines = Lines(typed.iter().copied().collect());
    let ended = operate(host, request, &mut lines, &transcript);
    assert!(lines.0.is_empty(), "not every answer was asked for");
    (ended, transcript)
}

const SVC: &str = "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml \
                   setup-service rehearse";

/// The lines of a run that stopped the timer, `middle` between the stop and
/// the start.
fn stopped_and_started(middle: &[String]) -> Vec<String> {
    let mut lines = vec![
        format!("systemctl is-active {TIMER}"),
        format!("{SVC} check --work {WORK}"),
        format!("systemctl is-active {POLL}"),
        format!("sudo systemctl stop {TIMER}"),
        format!("systemctl is-active {POLL}"),
    ];
    lines.extend(middle.iter().cloned());
    lines.push(format!("sudo systemctl start {TIMER}"));
    lines
}

fn look_line() -> String {
    format!("{SVC} look --device {DEVICE}")
}

fn run_line() -> String {
    format!("{SVC} run --device {DEVICE} --serial {SERIAL} --work {WORK}")
}

#[test]
fn a_green_run_stops_the_timer_and_starts_it_again() {
    let mut host = ready("active");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["", "", SERIAL]);
    // Enter is yes to the timer, and is no serial.
    assert_eq!(ended.unwrap(), 0);
    let mut lines = stopped_and_started(&[look_line(), run_line()]);
    lines.push(format!("{SVC} old --work {WORK}"));
    assert_eq!(host.lines(), lines);
}

#[test]
fn a_red_run_keeps_the_suites_status_and_starts_the_timer() {
    let mut host = ready("active");
    host.script_service_terminal(&strs(&run_args()), 1);
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y", SERIAL]);
    assert_eq!(ended.unwrap(), 1);
    assert!(host
        .lines()
        .contains(&format!("sudo systemctl start {TIMER}")));
}

#[test]
fn a_timer_that_was_not_running_is_neither_stopped_nor_started() {
    for state in ["inactive", "failed", "unknown", ""] {
        let mut host = ready(state);
        let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &[SERIAL]);
        assert_eq!(ended.unwrap(), 0);
        assert_eq!(
            host.lines(),
            [
                format!("systemctl is-active {TIMER}"),
                format!("{SVC} check --work {WORK}"),
                format!("systemctl is-active {POLL}"),
                look_line(),
                run_line(),
                format!("{SVC} old --work {WORK}"),
            ]
        );
    }
}

#[test]
fn every_refusal_after_the_stop_starts_the_timer() {
    // The drive is not ready: no serial is asked for.
    let mut host = ready_with_chip("{\"is\":\"not-ready\",\"said\":\"Not ready\"}");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y"]);
    assert!(matches!(ended, Err(RehearseError::DriveNotReady { said }) if said == "Not ready"));
    assert_eq!(host.lines(), stopped_and_started(&[look_line()]));

    // Another serial typed.
    let mut host = ready("active");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y", "OTHER"]);
    assert!(matches!(ended, Err(RehearseError::AnotherCartridge { .. })));
    assert_eq!(host.lines(), stopped_and_started(&[look_line()]));

    // A serial that is no word.
    let mut host = ready("active");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y", "--all"]);
    assert!(matches!(ended, Err(RehearseError::Value(_))));
    assert_eq!(host.lines(), stopped_and_started(&[look_line()]));

    // A signal at the question.
    let mut host = ready("active");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y", "^C"]);
    assert!(matches!(
        ended,
        Err(RehearseError::Stopped(TapectlError::Interrupted(_)))
    ));
    assert_eq!(host.lines(), stopped_and_started(&[look_line()]));

    // An answer of another version.
    let mut host = ready_with_chip("half an answer");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y"]);
    assert!(matches!(ended, Err(RehearseError::NotTheAnswer { .. })));
    assert_eq!(host.lines(), stopped_and_started(&[look_line()]));
}

#[test]
fn a_poll_that_is_running_is_waited_for_and_its_timer_left_alone() {
    let mut host = Machine {
        poll: ["activating", "activating"],
        ..Machine::default()
    }
    .host();
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &[]);
    assert!(
        matches!(ended, Err(RehearseError::PollRunning { state, .. }) if state == "activating")
    );
    assert_eq!(
        host.lines(),
        [
            format!("systemctl is-active {TIMER}"),
            format!("{SVC} check --work {WORK}"),
            format!("systemctl is-active {POLL}"),
        ]
    );

    // One the timer fired just before it was stopped.
    let mut host = Machine {
        poll: ["inactive", "activating"],
        ..Machine::default()
    }
    .host();
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y"]);
    assert!(matches!(ended, Err(RehearseError::PollRunning { .. })));
    assert_eq!(host.lines(), stopped_and_started(&[]));
}

#[test]
fn a_host_that_lacks_something_is_refused_before_the_timer() {
    let mut host = Machine {
        check: 2,
        ..Machine::default()
    }
    .host();
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &[]);
    assert!(matches!(
        ended,
        Err(RehearseError::ServiceRefused { status: 2, .. })
    ));
    assert_eq!(host.lines().len(), 2);

    let mut host = FakeHost::new(SystemPlaces::host());
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &[]);
    assert!(matches!(
        ended,
        Err(RehearseError::ServiceSideNotReady {
            side: ServiceSide::NoAccount
        })
    ));
    assert!(host.calls().is_empty());
}

#[test]
fn a_no_changes_nothing() {
    let mut host = ready("active");
    let (ended, transcript) = operated(&mut host, &request(Mode::Ask, None), &["n"]);
    assert!(matches!(ended, Err(RehearseError::Declined)));
    assert_eq!(host.lines().len(), 3, "{:?}", host.lines());
    let shown = transcript.text();
    assert!(shown.contains(&format!("    sudo systemctl stop {TIMER}\n")));
    assert!(shown.contains(&format!("    sudo systemctl start {TIMER}\n")));
}

#[test]
fn yes_never_says_which_cartridge() {
    let mut host = ready("active");
    host.set_non_interactive(true);
    let (ended, _) = operated(&mut host, &request(Mode::Yes, None), &[]);
    assert!(matches!(ended, Err(RehearseError::SerialNotNamed)));
    assert!(host.calls().is_empty(), "nothing was even looked at");

    let (ended, _) = operated(&mut host, &request(Mode::Yes, Some(SERIAL)), &[]);
    assert_eq!(ended.unwrap(), 0);
    let mut lines = stopped_and_started(&[look_line(), run_line()]);
    lines.push(format!("{SVC} old --work {WORK}"));
    let lines: Vec<String> = lines
        .iter()
        .map(|l| l.replacen("sudo ", "sudo -n ", 1))
        .collect();
    assert_eq!(host.lines(), lines);

    // The serial of another cartridge than the one loaded.
    let mut host = ready("active");
    let (ended, _) = operated(&mut host, &request(Mode::Yes, Some("OTHER")), &[]);
    assert!(matches!(ended, Err(RehearseError::AnotherCartridge { .. })));
    assert_eq!(host.lines(), stopped_and_started(&[look_line()]));
}

#[test]
fn a_serial_flag_does_not_stand_for_the_typed_one() {
    let mut host = ready("inactive");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, Some(SERIAL)), &[SERIAL]);
    assert_eq!(ended.unwrap(), 0);
    let mut host = ready("inactive");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, Some("OTHER")), &[SERIAL]);
    assert!(matches!(ended, Err(RehearseError::Stopped(_))));
    assert!(!host.lines().contains(&run_line()));
}

#[test]
fn a_chip_that_is_silent_now_still_has_its_serial_typed() {
    let mut host = ready_with_chip("{\"is\":\"unreadable\",\"said\":\"exited 99: x\"}");
    let (ended, transcript) = operated(&mut host, &request(Mode::Ask, None), &["y", SERIAL]);
    // `run` reads it again, and is the one that refuses.
    assert_eq!(ended.unwrap(), 0);
    assert!(transcript.text().contains("exited 99"));
    assert!(host.lines().contains(&run_line()));
}

#[test]
fn a_dry_run_prints_the_lines_in_order_and_runs_none() {
    let mut host = ready("active");
    let (ended, transcript) = operated(&mut host, &request(Mode::DryRun, None), &[]);
    assert_eq!(ended.unwrap(), 0);
    assert_eq!(host.lines(), [format!("systemctl is-active {TIMER}")]);
    let shown: Vec<String> = transcript.lines().split_off(1);
    assert_eq!(
        shown,
        [
            format!("    {SVC} check --work {WORK}"),
            format!("    sudo systemctl stop {TIMER}"),
            format!("    {}", look_line()),
            format!("    {}", run_line().replace(SERIAL, "SERIAL-AS-TYPED")),
            format!("    sudo systemctl start {TIMER}"),
        ]
    );
}

#[test]
fn a_timer_that_does_not_start_is_the_last_word() {
    let mut host = Machine {
        start: 1,
        ..Machine::default()
    }
    .host();
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y", SERIAL]);
    let refusal = ended.unwrap_err();
    assert!(matches!(refusal, RehearseError::TimerNotStarted { .. }));
    let words = refusal.to_string();
    assert!(words.contains("green"), "{words}");
    assert!(
        words.ends_with(&format!("sudo systemctl start {TIMER}")),
        "{words}"
    );

    // A stop that failed may have stopped it.
    let mut host = Machine {
        stop: 1,
        ..Machine::default()
    }
    .host();
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y"]);
    assert!(matches!(ended, Err(RehearseError::TimerNotStopped { .. })));
    assert_eq!(
        host.lines().last().unwrap(),
        &format!("sudo systemctl start {TIMER}")
    );
}

/// A sudo that refuses both lines: the timer was never touched, and the word
/// of it is not that it is stopped.
#[test]
fn a_timer_that_was_never_stopped_is_not_called_stopped() {
    let refusing = |timer_after: &'static str| {
        Machine {
            stop: 1,
            start: 1,
            timer_after,
            ..Machine::default()
        }
        .host()
    };
    let mut host = refusing("active");
    let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y"]);
    assert!(
        matches!(ended, Err(RehearseError::TimerNotStopped { status: 1, .. })),
        "{ended:?}"
    );
    let lines = host.lines();
    assert_eq!(
        lines[lines.len() - 3..],
        [
            format!("sudo systemctl stop {TIMER}"),
            format!("sudo systemctl start {TIMER}"),
            format!("systemctl is-active {TIMER}"),
        ]
    );
    // Anything but a plain "active" is still owed.
    for state in ["inactive", "failed", "deactivating", ""] {
        let mut host = refusing(state);
        let (ended, _) = operated(&mut host, &request(Mode::Ask, None), &["y"]);
        assert!(
            matches!(ended, Err(RehearseError::TimerNotStarted { .. })),
            "{state}: {ended:?}"
        );
    }
}

#[test]
fn a_panic_with_the_timer_stopped_starts_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let started = Arc::new(AtomicUsize::new(0));
    // Owed; not owed; and owed, with no panic: the caller says so then.
    for (is_owed, panics, times) in [(true, true, 1), (false, true, 1), (true, false, 1)] {
        let owed = TimerOwed::default();
        *owed.lock() = is_owed;
        let count = started.clone();
        let lost = StartWhenLost {
            owed: owed.clone(),
            start: Some(Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                true
            })),
        };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _lost = lost;
            let _held = owed.lock();
            assert!(!panics, "stdout is on a full disk");
        }));
        assert_eq!(panicked.is_err(), panics);
        assert_eq!(started.load(Ordering::SeqCst), times);
    }
}

#[test]
fn a_start_that_failed_is_still_owed() {
    let owed = TimerOwed::default();
    assert!(owed.settle(|| panic!("nothing is owed")));
    *owed.lock() = true;
    // The start a second Ctrl-C took down with it, then the hook's.
    assert!(!owed.settle(|| false));
    assert!(*owed.lock());
    assert!(owed.settle(|| true));
    assert!(!*owed.lock());
}

/// The operator's half writes the service half's command line by hand; this
/// holds it to what that half's parser reads.
#[test]
fn both_halves_speak_one_command_line() {
    use clap::Parser;

    #[derive(Parser)]
    struct Line {
        #[command(subcommand)]
        command: crate::cli::rehearse::ServiceCommand,
    }
    let suite = Some(PathBuf::from("/srv/suite"));
    let run = |suite: Option<PathBuf>| ServiceAction::Run {
        device: DEVICE.into(),
        serial: SERIAL.into(),
        work: WORK.into(),
        suite,
    };
    for action in [
        ServiceAction::Check {
            work: WORK.into(),
            suite: None,
        },
        ServiceAction::Check {
            work: WORK.into(),
            suite: suite.clone(),
        },
        ServiceAction::Look {
            device: DEVICE.into(),
        },
        run(None),
        run(suite),
        ServiceAction::Old { work: WORK.into() },
        ServiceAction::Tidy {
            work: WORK.into(),
            names: vec!["rehearsal-1-1-1".into(), "rehearsal-2-2-2".into()],
        },
    ] {
        let words = service_args(&action);
        assert_eq!(words[..2], ["setup-service", "rehearse"]);
        // The second word stands for the program's name.
        let line = Line::try_parse_from(&words[1..]).unwrap_or_else(|e| panic!("{words:?}: {e}"));
        assert_eq!(line.command.action(), action);
    }
}

#[test]
fn the_work_folder_is_the_flags_the_defaults_files_or_the_packages() {
    let mut host = ready("inactive");
    assert_eq!(
        system_work(&host, &request(Mode::Ask, None))
            .unwrap()
            .as_str(),
        WORK
    );
    host.with_file(
        "/etc/default/tapectl",
        "TAPECTL_REHEARSE_WORK=/srv/acache/tapectl/rehearsal\n",
    );
    assert_eq!(
        system_work(&host, &request(Mode::Ask, None))
            .unwrap()
            .as_str(),
        "/srv/acache/tapectl/rehearsal"
    );
    let mut asked = request(Mode::Ask, None);
    asked.work = Some(CheckedPath::new("--work", "/srv/other").unwrap());
    assert_eq!(system_work(&host, &asked).unwrap().as_str(), "/srv/other");
    host.with_file("/etc/default/tapectl", "TAPECTL_REHEARSE_WORK=../x\n");
    assert!(matches!(
        system_work(&host, &request(Mode::Ask, None)),
        Err(RehearseError::Value(_))
    ));
}

#[test]
fn old_folders_go_only_on_the_typed_word() {
    let old = "[{\"name\":\"rehearsal-20260101-1-1\",\"bytes\":2048}]";
    let tidy = args(ServiceAction::Tidy {
        work: WORK.into(),
        names: vec!["rehearsal-20260101-1-1".into()],
    });
    let ended = |mode: Mode, typed: &[&'static str]| {
        let mut host = FakeHost::new(SystemPlaces::host());
        host.script_service(
            &strs(&args(ServiceAction::Old { work: WORK.into() })),
            Output::ok(old),
        );
        host.script_service(&strs(&tidy), Output::ok(""));
        let transcript = Transcript::new();
        let mut lines = Lines(typed.iter().copied().collect());
        let mut person = Person {
            answers: &mut lines,
            transcript: &transcript,
        };
        offer_tidy(
            &mut ThroughHost(&mut host),
            mode,
            Path::new(WORK),
            &mut person,
        );
        assert!(transcript
            .text()
            .contains("rehearsal-20260101-1-1  2.0 KiB"));
        host.lines().len() == 2
    };
    assert!(ended(Mode::Ask, &["remove"]));
    for typed in ["", "y", "yes", "REMOVE", "^C"] {
        assert!(!ended(Mode::Ask, &[typed]), "{typed}");
    }
    assert!(!ended(Mode::Yes, &[]));
}

#[test]
fn a_home_of_ones_own_runs_the_same_checks_with_no_sudo() {
    let world = World::new();
    let work = world.at("cache/tapectl/rehearsal");
    let go = |request: &Request, typed: &[&'static str]| {
        let mut lines = Lines(typed.iter().copied().collect());
        alone(&world.side, request, &work, &mut lines, &Transcript::new())
    };
    assert!(matches!(
        go(&request(Mode::Yes, None), &[]),
        Err(RehearseError::SerialNotNamed)
    ));
    assert_eq!(go(&request(Mode::DryRun, None), &[]).unwrap(), 0);
    assert!(!work.exists() && !world.suite_ran());
    assert!(matches!(
        go(&request(Mode::Ask, None), &["OTHER"]),
        Err(RehearseError::AnotherCartridge { .. })
    ));
    assert!(!world.suite_ran());
    assert_eq!(go(&request(Mode::Ask, None), &[SERIAL]).unwrap(), 0);
    assert!(world.suite_ran());
    assert!(world.at("home/rehearsals").is_dir());
}

#[test]
fn a_typed_line_is_read_and_a_signal_ends_the_wait() {
    let (read, mut write) = std::io::pipe().unwrap();
    let mut typed = Typed(std::fs::File::from(std::os::fd::OwnedFd::from(read)));
    write.write_all(b"one \ntwo\n").unwrap();
    assert_eq!(typed.line().unwrap(), "one");
    assert_eq!(typed.line().unwrap(), "two");
    // Nothing more is typed: without the check this would wait for ever.
    crate::signal::interrupt_this_thread(true);
    let stopped = typed.line();
    crate::signal::interrupt_this_thread(false);
    assert!(matches!(stopped, Err(TapectlError::Interrupted(_))));
    drop(write);
    assert!(matches!(typed.line(), Err(TapectlError::Other(_))));
}
