//! RESTORE.sh, the heir's script: the Stage 6 fixes of T6.1's reads (#574 to
//! #578), each a case that failed before its fix. The harness is the one
//! `tests/heir_restore.rs` uses (`tests/common/heir/mod.rs`).

#[path = "common/heir/mod.rs"]
mod heir;

use std::sync::OnceLock;

use heir::faults;
use heir::{Heir, Shape, Tape, Who};

fn two() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| Tape::build(&Shape::two()))
}

fn key(h: &Heir, who: Who) -> String {
    h.key(who).to_string_lossy().into_owned()
}

/// #575: the Heir Kit's sheet prescribes `--to ./out`; a relative destination
/// must not make the per-file check fail every file.
#[test]
fn a_relative_to_and_work_restore_complete_with_an_empty_failure_list() {
    let t = two();
    let h = Heir::of(t);
    let cwd = h.dest("cwd");
    let mut c = h.command(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        "./out",
        "--work",
        "./wk",
    ]);
    c.current_dir(&cwd);
    let o = c.output().unwrap();
    let (code, stdout, stderr) = (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    );
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    assert!(stdout.contains("RESTORE COMPLETE"), "{stdout}");
    assert!(!cwd.join("out/.tapectl-damaged-files.txt").exists());
    assert!(
        !cwd.join("out").read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tapectl-work")),
        "work directory left in --to"
    );
}

/// ADR-0012 items 303 and 306 (#594 C-1): the unit's root is a member, and
/// RESTORE.sh's own tar (`--keep-old-files`, as tapectl's) gives an empty
/// `--to` its recorded mode and mtime, measured with GNU tar 1.35. With the
/// real tar and a real staging, so it is the stream's `././` member that is
/// read. The per-file check and the damaged-file list know nothing of it.
#[test]
fn an_empty_to_gets_the_unit_roots_recorded_mode_and_mtime() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("root-metadata");
    let before = std::fs::metadata(&dest).unwrap();
    assert_ne!(
        before.permissions().mode() & 0o7777,
        heir::ROOT_MODE,
        "positive control: the empty --to is not already the recorded root"
    );
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    let after = std::fs::metadata(&dest).unwrap();
    assert_eq!(after.permissions().mode() & 0o7777, heir::ROOT_MODE);
    assert_eq!(after.mtime(), heir::ROOT_MTIME_SECS);
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
}

/// D1 (#561, ADR-0012 item 271): the restore keeps the unit root's recorded
/// mtime (item 303) without writing outside `--to`: with TMPDIR a directory it
/// cannot write, the root still gets its recorded mtime to the nanosecond, and
/// with a writable TMPDIR nothing at all is created there during the restore
/// (inotify sees every file made there, however briefly).
#[test]
fn the_roots_mtime_is_kept_and_nothing_is_written_to_tmpdir() {
    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let t = two();
    let mode = |p: &std::path::Path, m: u32| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
    };
    // A TMPDIR the script cannot write.
    let h = Heir::of(t);
    let tmp = h.root.path().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    mode(&tmp, 0o555);
    assert!(
        std::fs::File::create(tmp.join("probe")).is_err(),
        "positive control: TMPDIR is not writable (not root)"
    );
    let dest = h.dest("ro-tmp");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    mode(&tmp, 0o755);
    assert_eq!(o.code, 0, "{}", o.all());
    let m = std::fs::metadata(&dest).unwrap();
    assert_eq!(
        (m.mtime(), m.mtime_nsec()),
        (heir::ROOT_MTIME_SECS, 0),
        "{}",
        o.all()
    );
    // A writable TMPDIR: nothing is made in it.
    let h = Heir::of(t);
    let tmp = h.root.path().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let ino = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    ino.add_watch(&tmp, AddWatchFlags::IN_CREATE | AddWatchFlags::IN_MOVED_TO)
        .unwrap();
    let dest = h.dest("rw-tmp");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let m = std::fs::metadata(&dest).unwrap();
    assert_eq!((m.mtime(), m.mtime_nsec()), (heir::ROOT_MTIME_SECS, 0));
    let made: Vec<String> = match ino.read_events() {
        Ok(evs) => evs.iter().map(|e| format!("{:?}", e.name)).collect(),
        Err(nix::errno::Errno::EAGAIN) => Vec::new(),
        Err(e) => panic!("inotify: {e}"),
    };
    assert_eq!(
        made,
        Vec::<String>::new(),
        "made in TMPDIR during a restore"
    );
}

/// #611 D-6 (ADR-0012 item 313): where a file held open cannot be removed (an
/// NFS client renames it `.nfsXXXX` in its directory until it is closed), the
/// work directory is still removed: the reference file that keeps the root's
/// mtime is let go, the directory removed, and a NOTE says the time is not
/// kept. A stand-in `rm` acts as that client: while the script holds fd 8 (the
/// reference file, which `rm` inherits), removing the work directory leaves
/// the held file as `.nfs0001` and fails; once fd 8 is closed it is the real
/// `rm`. Without the stand-in the root keeps its time to the nanosecond.
#[test]
fn the_work_directory_is_removed_where_a_file_held_open_cannot_be() {
    use std::os::unix::fs::MetadataExt;
    let t = two();
    let h = Heir::of(t);
    let fault = faults::work_dir_held_open();
    h.inject(&fault);
    let dest = h.dest("nfs");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    h.assert_fired(&fault, "rm meets the held file");
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{all}");
    let left: Vec<String> = std::fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".tapectl-work"))
        .collect();
    assert!(left.is_empty(), "{left:?}: {all}");
    assert!(
        !all.contains("could not remove the work directory"),
        "{all}"
    );
    assert!(
        o.stderr.contains(&format!(
            "NOTE: the work directory's removal changed the modification time of {}, and it is not set back: ",
            dest.display()
        )),
        "{}",
        o.stderr
    );
    // The positive control: the stand-in did act (the time is not kept).
    assert_ne!(
        std::fs::metadata(&dest).unwrap().mtime(),
        heir::ROOT_MTIME_SECS,
        "{all}"
    );
    // Without it, the time is kept, to the nanosecond, and no NOTE says otherwise.
    let h = Heir::of(t);
    let dest = h.dest("local");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let m = std::fs::metadata(&dest).unwrap();
    assert_eq!((m.mtime(), m.mtime_nsec()), (heir::ROOT_MTIME_SECS, 0));
    assert!(!o.stderr.contains("modification time"), "{}", o.stderr);
}

/// #611 G4 (ADR-0012 item 313): where the work directory cannot be removed
/// at all (a stand-in `rm` that removes nothing of it, as an immutable file
/// or a file system gone read-only gives), the WARNING says so and no NOTE
/// says its removal changed the root's time: nothing was removed, and the
/// time is the recorded one.
#[test]
fn a_work_directory_that_cannot_be_removed_gives_the_warning_and_no_note_on_the_time() {
    use std::os::unix::fs::MetadataExt;
    let t = two();
    let h = Heir::of(t);
    let fault = faults::work_dir_unremovable();
    h.inject(&fault);
    let dest = h.dest("stuck");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    h.assert_fired(&fault, "rm refuses the work directory");
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{all}");
    assert!(
        o.stderr
            .contains("WARNING: could not remove the work directory"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("modification time"), "{}", o.stderr);
    // The positive control: the stand-in removed nothing.
    let left: Vec<String> = std::fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".tapectl-work"))
        .collect();
    assert_eq!(left.len(), 1, "{all}");
    let m = std::fs::metadata(&dest).unwrap();
    assert_eq!((m.mtime(), m.mtime_nsec()), (heir::ROOT_MTIME_SECS, 0));
}

// ---- helpers ----

fn unit_files<'a>(t: &'a Tape, name: &str) -> &'a [(String, Vec<u8>)] {
    &t.units.iter().find(|u| u.name == name).unwrap().files
}

fn damaged_list(dest: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt"))
        .unwrap_or_default()
        .lines()
        .skip(1)
        .map(str::to_string)
        .collect()
}

fn dstr(p: &std::path::Path) -> &str {
    p.to_str().unwrap()
}

/// The damaged-file list of unit `name` of `t`, naming `paths`.
fn write_list(t: &Tape, name: &str, dest: &std::path::Path, paths: &[&str]) {
    let mut s = format!(
        "#tapectl-damaged-files\t1\tunit={name}\tuuid={}\tversion=1\n",
        t.unit_uuids[name]
    );
    for p in paths {
        s.push_str(p);
        s.push('\n');
    }
    std::fs::write(dest.join(".tapectl-damaged-files.txt"), s).unwrap();
}

// ---- #574 ----

/// #574, first branch: a later run with `--no-file-check` into a destination
/// that holds a damaged-file list, every folder present. It feeds the files
/// the list names, never says that every file passes, and says it checked
/// nothing.
#[test]
fn a_continuation_with_no_file_check_feeds_the_listed_files_and_claims_no_pass() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let kb = key(&h, Who::TenantB);
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 0, "{}", o.all());
    let victim = "notes.txt";
    let want = &unit_files(t, heir::UNIT_B)
        .iter()
        .find(|(p, _)| p == victim)
        .unwrap()
        .1;
    std::fs::remove_file(dest.join(victim)).unwrap();
    write_list(t, heir::UNIT_B, &dest, &[victim]);
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dstr(&dest),
        "--no-file-check",
    ]);
    let all = o.all();
    assert!(!all.contains("is here and passes"), "{all}");
    assert!(
        o.stderr.contains("--no-file-check: the restored files"),
        "{all}"
    );
    // Nothing is checked, so nothing leaves the list: the run is incomplete.
    assert_eq!(o.code, 1, "{all}");
    assert_eq!(damaged_list(&dest), vec![victim.to_string()], "{all}");
    assert_eq!(
        std::fs::read(dest.join(victim)).ok().as_ref(),
        Some(want),
        "the listed file is fed again: {all}"
    );
}

/// #574, second branch: a folder is missing too, so the run restores
/// something already; the listed file must still be fed.
#[test]
fn a_continuation_with_no_file_check_feeds_the_listed_files_when_a_folder_is_missing() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let kb = key(&h, Who::TenantB);
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 0, "{}", o.all());
    let victim = "notes.txt";
    let want = &unit_files(t, heir::UNIT_B)
        .iter()
        .find(|(p, _)| p == victim)
        .unwrap()
        .1;
    std::fs::remove_file(dest.join(victim)).unwrap();
    std::fs::remove_dir_all(dest.join("inner")).unwrap();
    write_list(t, heir::UNIT_B, &dest, &[victim]);
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dstr(&dest),
        "--no-file-check",
    ]);
    let all = o.all();
    assert!(!all.contains("is here and passes"), "{all}");
    assert_eq!(o.code, 1, "{all}");
    assert_eq!(damaged_list(&dest), vec![victim.to_string()], "{all}");
    assert!(dest.join("inner").is_dir(), "the folder is restored: {all}");
    assert_eq!(
        std::fs::read(dest.join(victim)).ok().as_ref(),
        Some(want),
        "the listed file is fed again: {all}"
    );
}

/// #574: a continuation from a tape that does not hold the listed files keeps
/// them on the list and does not say COMPLETE.
#[test]
fn a_continuation_with_no_file_check_keeps_what_it_could_not_restore() {
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let args = ["--restore", "--key", &ka, "--all", "--to", dstr(&dest)];
    let o = h.run(&args);
    assert_eq!(o.code, 1, "{}", o.all());
    let before = damaged_list(&dest);
    assert!(!before.is_empty());
    let mut again = args.to_vec();
    again.push("--no-file-check");
    let o = h.run(&again);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(!all.contains("RESTORE COMPLETE"), "{all}");
    assert!(!all.contains("is here and passes"), "{all}");
    // Nothing is checked, so no path leaves the list.
    let after = damaged_list(&dest);
    assert!(
        before.iter().all(|p| after.contains(p)),
        "{before:?} -> {after:?}\n{all}"
    );
}

/// #574 (round 2): the reader's three runs. Run 1 lists the hard-linked name
/// whose first name is in slice 1; run 2 under `--no-file-check` must not
/// take it off the list (tar cannot make it); run 3, the repair WITH the
/// check, on the tape holding slice 1, makes it and is the only verdict.
#[test]
fn a_no_file_check_run_never_takes_a_path_off_the_list_and_the_repair_then_completes() {
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let args = ["--restore", "--key", &ka, "--all", "--to", dstr(&dest)];
    let o = h.run(&args);
    assert_eq!(o.code, 1, "{}", o.all());
    let small = "alpha-unit-small.txt".to_string();
    assert!(damaged_list(&dest).contains(&small), "run 1");
    let mut again = args.to_vec();
    again.push("--no-file-check");
    let o = h.run(&again);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(damaged_list(&dest).contains(&small), "run 2: {all}");
    assert!(
        !all.contains("The per-file check below decides"),
        "no check runs under the flag: {all}"
    );
    // The positive control: tar did end non-zero, and the flag's line says so.
    assert!(all.contains("tar ended with status"), "{all}");
    assert!(all.contains("--no-file-check: no check runs"), "{all}");
    // Run 3: the repair, with the check, on the tape that holds slice 1.
    let h1 = Heir::of(&t[0]);
    let list = dest.join(".tapectl-damaged-files.txt");
    let o = h1.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dstr(&dest),
        "--paths-from",
        dstr(&list),
    ]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(dest.join(&small).is_file(), "{all}");
    assert!(!list.exists(), "{all}");
}

/// #574 (round 2): a FRESH `--no-file-check` restore from a tape lacking
/// slice 1 lists the hard-linked name whose first name is in slice 1.
#[test]
fn a_fresh_no_file_check_restore_lists_a_hard_link_whose_first_name_was_not_read() {
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--all",
        "--to",
        dstr(&dest),
        "--no-file-check",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        damaged_list(&dest).contains(&"alpha-unit-small.txt".to_string()),
        "{}",
        o.all()
    );
}

fn span2() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::one("none");
        shape.span = Some(heir::Span {
            min_copies: 1,
            warns: vec![Some(0), None],
        });
        Tape::build_series(&shape)
    })
}

// ---- #576 ----

/// #576: a refused cartridge at the prompt does not cost the run the tape it
/// started on. Start on the tape of slices 2 to 8, refuse at slice 1's prompt
/// (a blank cartridge), reload the start tape, and answer `done` (or ENTER
/// first): what that tape holds is restored.
#[test]
fn a_refused_cartridge_does_not_cost_the_run_its_home_tape() {
    let t = span2();
    // What the start tape alone gives, with `done` at once.
    let base = Heir::of_series(&[&t[1], &t[0]]);
    let want_dest = base.dest("out");
    let ka = key(&base, Who::TenantA);
    let o = base.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&want_dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let want_tree = heir::tree(&want_dest);
    let want_list = damaged_list(&want_dest);
    assert!(!want_tree.is_empty() && !want_list.is_empty());
    for enter_first in [false, true] {
        let h = Heir::of_series(&[&t[1], &t[0]]);
        h.shelve_blank("BLANK");
        let dest = h.dest("out");
        let o = h.run_prompted(
            &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
            |k, _| match (k, enter_first) {
                (1, _) => {
                    h.load("BLANK");
                    Some(String::new())
                }
                (2, false) => {
                    h.load("HEIR02");
                    Some("done".into())
                }
                (2, true) => {
                    h.load("HEIR02");
                    Some(String::new())
                }
                (3, true) => Some("done".into()),
                _ => panic!("asked {k} times"),
            },
        );
        let all = o.all();
        assert_eq!(o.code, 1, "enter_first={enter_first}: {all}");
        assert_eq!(
            heir::tree(&dest),
            want_tree,
            "enter_first={enter_first}: {all}"
        );
        assert_eq!(damaged_list(&dest), want_list, "enter_first={enter_first}");
        assert!(
            !all.contains("NOT ON THIS CARTRIDGE: slices 2"),
            "enter_first={enter_first}: {all}"
        );
    }
}

// ---- #577 ----

/// #577: a later run into the same `--to` from another copy, units whose
/// names hold a `/`: the damaged-file list under `TO/tv/a/s01` is found.
#[test]
fn a_later_run_finds_the_list_of_a_unit_with_a_hierarchical_name() {
    let mut shape = Shape::two();
    shape.units = vec![
        ("tv/a/s01".into(), heir::TENANT_A, false),
        ("tv/a/s02".into(), heir::TENANT_A, false),
    ];
    shape.copies = 2;
    let t = Tape::build_series(&shape);
    let h1 = Heir::of(&t[0]);
    let ka = key(&h1, Who::TenantA);
    // Slice 1 of each unit is bad on the first copy.
    let all_slices = t[0].slice_positions();
    let second = t[0].units[0].slices;
    h1.flip(all_slices[0], 500);
    h1.flip(all_slices[second], 500);
    let dest = h1.dest("out");
    let o = h1.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(dest.join("tv/a/s01/.tapectl-damaged-files.txt").is_file());
    let h2 = Heir::of(&t[1]);
    let o = h2.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&dest)]);
    let all = o.all();
    assert!(!all.contains("is not empty"), "{all}");
    assert_eq!(o.code, 0, "{all}");
    assert!(all.contains("RESTORE COMPLETE"), "{all}");
    for name in ["tv/a/s01", "tv/a/s02"] {
        for (p, bytes) in unit_files(&t[0], name) {
            assert_eq!(
                &std::fs::read(dest.join(name).join(p)).unwrap(),
                bytes,
                "{name}/{p}"
            );
        }
    }
}

// ---- #596 heir-C1 ----

/// #596 heir-C1: the refusal of a non-empty `--to` that holds no damaged-file
/// list walks the tree. Bash's `**` glob built the whole list of a tree in
/// memory (9 s on a tree of 1,000,000 entries on this host); `find` stops at
/// the first list and needs 0.4 s for none. A `find` that logs is put in the
/// PATH: the walk is its job, and the list at any depth is still found.
#[test]
fn the_walk_under_a_non_empty_to_is_find_and_still_finds_a_list_at_any_depth() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("find").expect("find");
    h.put_tool(
        "find",
        &format!(
            "#!/bin/bash\necho \"$*\" >>\"$FAKE_TAPE/find.log\"\nexec {} \"$@\"\n",
            real.display()
        ),
    );
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    std::fs::create_dir_all(dest.join("some/deep/dir")).unwrap();
    std::fs::write(dest.join("some/deep/dir/file"), "x").unwrap();
    let o = h.run(&["--restore", "--key", &ka, "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("is not empty, and no damaged-file list is in it. Restore into"),
        "{}",
        o.all()
    );
    let log = std::fs::read_to_string(h.root.path().join("state/find.log"))
        .unwrap_or_else(|_| panic!("the walk was not find: {}", o.all()));
    assert!(log.contains(".tapectl-damaged-files.txt"), "{log}");
    // A list three levels down is found: the refusal of the destination is
    // past, and it is the unit's own directory that is judged (its words
    // differ).
    write_list(t, heir::UNIT_A, &dest.join("some/deep/dir"), &[]);
    let o = h.run(&["--restore", "--key", &ka, "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("holds no damaged-file list"),
        "{}",
        o.all()
    );
}

// ---- #578 ----

/// #578: `rage` linked as `age` says `No matching keys found` for an envelope
/// the key is not for. That is "not for this key", never damage.
#[test]
fn rages_words_for_a_foreign_envelope_are_not_damage() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::heir_age_binary();
    h.put_tool(
        "age",
        &format!(
            "#!/bin/bash\nerr=$(mktemp)\n{real} \"$@\" 2>\"$err\"\nrc=$?\nsed 's/no identity matched any of the file.s recipients/Error: No matching keys found/' \"$err\" >&2\nrm -f \"$err\"\nexit $rc\n",
            real = real.display()
        ),
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--unit",
        heir::UNIT_A,
        "--to",
        dstr(&dest),
    ]);
    let all = o.all();
    assert!(!all.contains("DAMAGED"), "{all}");
    assert_eq!(o.code, 0, "{all}");
    // The stand-in really speaks rage's words.
    let o = h.run(&["--list", "--key", &key(&h, Who::TenantA)]);
    assert!(!o.all().contains("DAMAGED"), "{}", o.all());
}

// ---- the prompt flow after "done" (#576, round 2) ----

/// A refused cartridge stays in the drive and the heir answers `done`: what
/// the start tape holds is said to be on a tape that is not in the drive,
/// never "this tape's plan does not hold it" and never sent to --where.
#[test]
fn done_with_the_refused_cartridge_still_in_the_drive_names_the_start_tape() {
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    h.shelve_blank("BLANK");
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| match k {
            1 => {
                h.load("BLANK");
                Some(String::new())
            }
            2 => Some("done".into()),
            _ => panic!("asked {k} times"),
        },
    );
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(all.contains("NOT IN THE DRIVE: slices 2-8 of 8"), "{all}");
    assert!(all.contains("HEIR02"), "{all}");
    assert!(
        all.contains("load HEIR02") || all.contains("Load HEIR02"),
        "{all}"
    );
    assert!(
        all.contains("NOT ON THIS CARTRIDGE: slices 1 of 8"),
        "{all}"
    );
    for bad in [
        "slice 2: this tape's plan does not hold it",
        "No tape the index names holds slice(s) 2",
        "slices 1-8",
    ] {
        assert!(!all.contains(bad), "{bad}: {all}");
    }
}

/// The prompt tells the heir to eject the cartridge first; the heir loads
/// something else (or nothing) and types `done` without pressing ENTER. No
/// probe ran, yet the start tape's slices are not read from the drive and
/// called damaged or unreadable.
#[test]
fn done_after_the_start_tape_was_ejected_is_not_damage() {
    let t = span2();
    for empty in [false, true] {
        let h = Heir::of_series(&[&t[1], &t[0]]);
        h.shelve_blank("BLANK");
        let dest = h.dest("out");
        let ka = key(&h, Who::TenantA);
        let o = h.run_prompted(
            &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
            |k, _| match k {
                1 => {
                    if empty {
                        h.empty_bay();
                    } else {
                        h.load("BLANK");
                    }
                    Some("done".into())
                }
                _ => panic!("asked {k} times"),
            },
        );
        let all = o.all();
        assert_eq!(o.code, 1, "empty={empty}: {all}");
        assert!(
            all.contains("NOT IN THE DRIVE: slices 2-8 of 8"),
            "empty={empty}: {all}"
        );
        for bad in [
            "differs from the front index",
            "could not be read at file",
            "manifest and the front index disagree",
        ] {
            assert!(!all.contains(bad), "empty={empty} {bad}: {all}");
        }
    }
}

// ---- #577 follow-up: the reason of a refused directory ----

/// A non-empty unit directory with no list is not "a list that is not this
/// unit's": it is said to hold none.
#[test]
fn a_complete_sibling_directory_is_refused_for_what_it_is() {
    let mut shape = Shape::two();
    shape.units = vec![
        ("tv/a/s01".into(), heir::TENANT_A, false),
        ("tv/a/s02".into(), heir::TENANT_A, false),
    ];
    shape.copies = 2;
    let t = Tape::build_series(&shape);
    let h1 = Heir::of(&t[0]);
    let ka = key(&h1, Who::TenantA);
    // Only the first unit's slice is bad; the second unit comes out whole.
    h1.flip(t[0].slice_positions()[0], 500);
    let dest = h1.dest("out");
    let o = h1.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(!dest.join("tv/a/s02/.tapectl-damaged-files.txt").exists());
    let h2 = Heir::of(&t[1]);
    let o = h2.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&dest)]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(all.contains("holds no damaged-file list"), "{all}");
    assert!(!all.contains("not this unit's and version's"), "{all}");
}

// ---- round 3 ----

fn sibling_pair() -> Vec<Tape> {
    let mut shape = Shape::two();
    shape.units = vec![
        ("tv/a/s01".into(), heir::TENANT_A, false),
        ("tv/a/s02".into(), heir::TENANT_A, false),
    ];
    shape.copies = 2;
    Tape::build_series(&shape)
}

/// heir2-1: a start tape whose File 0 states no uuid is still the cartridge
/// in the drive after `done`: its slices are restored.
#[test]
fn done_on_a_start_tape_whose_file_0_has_no_uuid_still_restores_what_it_holds() {
    let t = span2();
    let base = Heir::of_series(&[&t[1], &t[0]]);
    let want_dest = base.dest("out");
    let ka = key(&base, Who::TenantA);
    base.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&want_dest)]);
    let want_tree = heir::tree(&want_dest);
    assert!(!want_tree.is_empty());
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let text = String::from_utf8_lossy(&t[1].files[0]).into_owned();
    let text = text.trim_end_matches('\0');
    assert!(text.lines().any(|l| l.trim_start().starts_with("uuid")));
    let edited: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with("uuid"))
        .map(|l| format!("{l}\n"))
        .collect();
    h.replace(0, edited.as_bytes());
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&dest)]);
    let all = o.all();
    assert!(!all.contains("NOT IN THE DRIVE"), "{all}");
    assert_eq!(heir::tree(&dest), want_tree, "{all}");
}

/// heir2-2: the remedy the refusal names works and ends in a continuation.
#[test]
fn the_refusal_of_a_sibling_names_a_command_that_continues_the_damaged_unit() {
    let t = sibling_pair();
    let h1 = Heir::of(&t[0]);
    let ka = key(&h1, Who::TenantA);
    h1.flip(t[0].slice_positions()[0], 500);
    let dest = h1.dest("out");
    let o = h1.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let h2 = Heir::of(&t[1]);
    let o = h2.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&dest)]);
    let all = o.all();
    let remedy = format!("--unit tv/a/s01 --to {}/tv/a/s01", dstr(&dest));
    assert!(all.contains(&remedy), "{remedy}: {all}");
    let unit_dir = dest.join("tv/a/s01");
    let o = h2.run(&[
        "--restore",
        "--key",
        &ka,
        "--unit",
        "tv/a/s01",
        "--to",
        dstr(&unit_dir),
    ]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(all.contains("this run adds to it"), "{all}");
    assert!(!unit_dir.join(".tapectl-damaged-files.txt").exists());
}

/// heir2-3: once the start tape is not in the drive the next prompt names it.
#[test]
fn the_prompt_names_the_start_tape_once_another_cartridge_was_taken() {
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, text| match k {
            1 => {
                h.load("HEIR01");
                Some(String::new())
            }
            2 => {
                let after = &text[text.rfind("needs slice 2").expect("slice 2 prompt")..];
                assert!(
                    after.contains("tape HEIR02 (cartridge serial")
                        && after.contains("the tape this restore started on"),
                    "{after}"
                );
                Some("done".into())
            }
            _ => panic!("asked {k} times"),
        },
    );
    let all = o.all();
    assert!(all.contains("NOT IN THE DRIVE: slices 2-8 of 8"), "{all}");
    assert!(
        !all.contains("No tape the index names holds slice(s) 2"),
        "{all}"
    );
    assert!(!all.contains("NOT ON THIS CARTRIDGE: slices 2"), "{all}");
}

/// heir2-4: quit stops; nothing after the prompt is fetched or fed, and
/// nothing is called damage.
#[test]
fn quit_stops_reading() {
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    h.shelve_blank("BLANK");
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| match k {
            1 => {
                h.load("BLANK");
                Some("quit".into())
            }
            _ => panic!("asked {k} times"),
        },
    );
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(all.contains("RESTORE STOPPED"), "{all}");
    for bad in ["could not be read", "differs from the front index"] {
        assert!(!all.contains(bad), "{bad}: {all}");
    }
    assert!(
        h.reads_by_cartridge().last().unwrap().is_empty(),
        "{:?}",
        h.reads_by_cartridge()
    );
}

/// heir2-5: a checked continuation removes every listed path that passes,
/// fed or not, and keeps the one that still fails.
#[test]
fn a_checked_continuation_removes_every_listed_path_that_passes() {
    let mut shape = Shape::two();
    shape.copies = 2;
    let t = Tape::build_series(&shape);
    let h1 = Heir::of(&t[0]);
    let kb = key(&h1, Who::TenantB);
    let dest = h1.dest("out");
    let o = h1.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 0, "{}", o.all());
    std::fs::remove_file(dest.join("inner/mid-1.dat")).unwrap();
    write_list(
        &t[0],
        heir::UNIT_B,
        &dest,
        &["notes.txt", "inner/mid-1.dat"],
    );
    // The second copy is damaged in every slice, so the missing file cannot
    // come back; notes.txt is whole on disk.
    let h2 = Heir::of(&t[1]);
    for p in t[1].slice_positions() {
        h2.flip(p, 500);
    }
    let o = h2.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert_eq!(
        damaged_list(&dest),
        vec!["inner/mid-1.dat".to_string()],
        "{all}"
    );
}

// ---- item 301: a flagged run whose tar failed is incomplete (#596 heir2-C1) ----

/// The unit B tape with tar standing in as one that exits 2 after the real
/// tar restored into `dest`.
fn failing_tar_heir() -> (Heir, std::path::PathBuf) {
    let h = Heir::of(two());
    let dest = h.dest("out");
    let real = heir::host_tool("tar").unwrap();
    h.put_tool("tar", &heir::failing_tar(&real, &dest));
    (h, dest)
}

/// Item 301, a fresh run: the flag skips the check, not tar's report.
#[test]
fn a_flagged_fresh_restore_whose_tar_failed_is_incomplete() {
    let (h, dest) = failing_tar_heir();
    let kb = key(&h, Who::TenantB);
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dstr(&dest),
        "--no-file-check",
    ]);
    let all = o.all();
    assert!(all.contains("tar ended with status 2"), "{all}");
    assert!(all.contains("RESTORE INCOMPLETE"), "{all}");
    assert!(!all.contains("RESTORE COMPLETE"), "{all}");
    assert_eq!(o.code, 1, "{all}");
}

/// Item 301, a `--path` run.
#[test]
fn a_flagged_path_restore_whose_tar_failed_is_incomplete() {
    let (h, dest) = failing_tar_heir();
    let kb = key(&h, Who::TenantB);
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--unit",
        heir::UNIT_B,
        "--path",
        "notes.txt",
        "--to",
        dstr(&dest),
        "--no-file-check",
    ]);
    let all = o.all();
    assert!(all.contains("tar ended with status 2"), "{all}");
    assert!(all.contains("RESTORE INCOMPLETE"), "{all}");
    assert!(!all.contains("RESTORE COMPLETE"), "{all}");
    assert_eq!(o.code, 1, "{all}");
}

/// Item 301, a repair (its list is in `--to`, as the documented form has it).
#[test]
fn a_flagged_repair_whose_tar_failed_is_incomplete() {
    let t = two();
    let (h, dest) = failing_tar_heir();
    let good = Heir::of(t);
    let kb = key(&good, Who::TenantB);
    let o = good.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 0, "{}", o.all());
    write_list(t, heir::UNIT_B, &dest, &["notes.txt"]);
    let list = dest.join(".tapectl-damaged-files.txt");
    let kb = key(&h, Who::TenantB);
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dstr(&dest),
        "--paths-from",
        dstr(&list),
        "--no-file-check",
    ]);
    let all = o.all();
    assert!(all.contains("tar ended with status 2"), "{all}");
    assert!(all.contains("RESTORE INCOMPLETE"), "{all}");
    assert_eq!(o.code, 1, "{all}");
    assert_eq!(damaged_list(&dest), vec!["notes.txt".to_string()], "{all}");
}

/// Item 301's positive control: a flagged whole restore whose tar exited 0
/// still ends complete, exit 0 (`scripts/mhvtl-verify-gate.sh` expects it).
#[test]
fn a_flagged_whole_restore_whose_tar_exited_zero_is_complete() {
    let h = Heir::of(two());
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dstr(&dest),
        "--no-file-check",
    ]);
    let all = o.all();
    assert!(all.contains("RESTORE COMPLETE"), "{all}");
    assert_eq!(o.code, 0, "{all}");
}

// ---- #596 heir2-6: what to do about slices not in the drive ----

/// `--path` has no continuation: "run the same command again" dies "already
/// in DEST". The remedy named is `--paths-from` with the damaged-file list,
/// whole, and it restores the path once that tape is loaded. Under
/// `--no-file-check` no repair is named: the same command with the check is.
#[test]
fn not_in_the_drive_for_a_path_run_names_paths_from_not_the_same_command() {
    let t = span2();
    for check in [true, false] {
        let h = Heir::of_series(&[&t[1], &t[0]]);
        h.shelve_blank("BLANK");
        let dest = h.dest("out");
        let ka = key(&h, Who::TenantA);
        // Slice 1 (the first name) is asked for first; the blank cartridge is
        // loaded and refused, and `notes.txt`, in a slice of the start tape,
        // is then not read from the drive.
        let mut args = vec![
            "--restore",
            "--key",
            &ka,
            "--unit",
            heir::UNIT_A,
            "--path",
            "alpha-unit-small.txt",
            "--path",
            "notes.txt",
            "--to",
            dstr(&dest),
        ];
        if !check {
            args.push("--no-file-check");
        }
        let o = h.run_prompted(&args, |k, _| match k {
            1 => {
                h.load("BLANK");
                Some("done".into())
            }
            _ => panic!("asked {k} times"),
        });
        let all = o.all();
        assert!(all.contains("NOT IN THE DRIVE"), "{all}");
        let said = all
            .split_once("Load HEIR02 and ")
            .unwrap_or_else(|| panic!("{all}"))
            .1;
        if check {
            assert!(!all.contains("run the same command again"), "{all}");
            let line = said
                .strip_prefix("give the damaged-file list to --paths-from (")
                .and_then(|l| l.split_once("): "))
                .unwrap_or_else(|| panic!("{all}"))
                .0;
            h.load("HEIR02");
            let o = run_printed(&h, line, &ka);
            assert!(dest.join("notes.txt").is_file(), "{line}\n{}", o.all());
        } else {
            let way = "run the same command again without --no-file-check and with --overwrite: the named paths are restored again.";
            assert!(said.starts_with(way), "{all}");
            assert!(!all.contains("--paths-from "), "{all}");
        }
    }
}

/// `--all` with a unit that came out whole: the same command is refused for
/// that unit's directory. The remedy names the units that did not.
#[test]
fn not_in_the_drive_for_all_names_only_the_units_that_did_not_come_out_whole() {
    let mut shape = Shape::two();
    shape.units[0].2 = true;
    shape.span = Some(heir::Span {
        min_copies: 1,
        warns: vec![Some(0), None],
    });
    let t = Tape::build_series(&shape);
    let h = Heir::of_series(&[&t[1], &t[0]]);
    h.shelve_blank("BLANK");
    let dest = h.dest("out");
    let ko = key(&h, Who::Operator);
    let o = h.run_prompted(
        &["--restore", "--key", &ko, "--all", "--to", dstr(&dest)],
        |_, _| {
            h.load("BLANK");
            Some("done".into())
        },
    );
    let all = o.all();
    assert!(all.contains("NOT IN THE DRIVE"), "{all}");
    assert!(all.contains("did not come out whole"), "{all}");
}

// ---- #596 heir2-7: a repair into a directory that holds no list ----

/// The list of unit A at a path of its own, for `--paths-from` into a `--to`
/// that holds none.
fn list_outside(h: &Heir, t: &Tape, paths: &[&str]) -> std::path::PathBuf {
    let d = h.dest("lists");
    std::fs::create_dir_all(&d).unwrap();
    write_list(t, heir::UNIT_A, &d, paths);
    d.join(".tapectl-damaged-files.txt")
}

/// A flagged repair whose `--to` holds no list checked nothing: it neither
/// says a list is removed (none was there) nor ends COMPLETE; what it asked
/// for goes on a list a checked run can judge.
#[test]
fn a_flagged_repair_into_a_directory_with_no_list_is_not_complete() {
    let t = span2();
    let h = Heir::of(&t[0]);
    let ka = key(&h, Who::TenantA);
    let list = list_outside(&h, &t[0], &["alpha-unit-small.txt"]);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dstr(&dest),
        "--paths-from",
        dstr(&list),
        "--no-file-check",
    ]);
    let all = o.all();
    assert!(
        !all.contains("is removed: nothing is left to repair"),
        "{all}"
    );
    assert!(!all.contains("RESTORE COMPLETE"), "{all}");
    assert_eq!(o.code, 1, "{all}");
    assert!(dest.join("alpha-unit-small.txt").is_file(), "{all}");
    assert!(
        damaged_list(&dest).contains(&"alpha-unit-small.txt".to_string()),
        "{all}"
    );
}

/// The same repair with the check on says nothing of a list that was never
/// there, and ends complete.
#[test]
fn a_checked_repair_into_a_directory_with_no_list_does_not_claim_to_remove_one() {
    let t = span2();
    let h = Heir::of(&t[0]);
    let ka = key(&h, Who::TenantA);
    let list = list_outside(&h, &t[0], &["alpha-unit-small.txt"]);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dstr(&dest),
        "--paths-from",
        dstr(&list),
    ]);
    let all = o.all();
    assert!(
        !all.contains("is removed: nothing is left to repair"),
        "{all}"
    );
    assert!(all.contains("RESTORE COMPLETE"), "{all}");
    assert_eq!(o.code, 0, "{all}");
}

/// A hard-linked name whose first name is on a cartridge not given is neither
/// made nor, before this, listed under the flag: it is listed.
#[test]
fn a_flagged_repair_lists_a_hard_link_whose_first_name_is_absent() {
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let ka = key(&h, Who::TenantA);
    let list = list_outside(&h, &t[0], &["alpha-unit-small.txt"]);
    let dest = h.dest("out");
    let o = h.run_prompted(
        &[
            "--restore",
            "--key",
            &ka,
            "--to",
            dstr(&dest),
            "--paths-from",
            dstr(&list),
            "--no-file-check",
        ],
        |_, _| Some("done".into()),
    );
    let all = o.all();
    assert!(
        damaged_list(&dest).contains(&"alpha-unit-small.txt".to_string()),
        "{all}"
    );
    assert_eq!(o.code, 1, "{all}");
}

// ---- #596 heir2-8: what the probe found on `done` ----

fn span3() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::one("none");
        shape.span = Some(heir::Span {
            min_copies: 1,
            warns: vec![Some(0), Some(0), None],
        });
        Tape::build_series(&shape)
    })
}

/// `done` typed with the cartridge that holds the asked slice in the drive
/// (after another cartridge was taken, HOME_CART 0): the reason says what the
/// probe found, not that the cartridge does not hold it.
#[test]
fn done_with_the_cartridge_that_holds_the_slice_in_the_drive_says_so() {
    let t = span3();
    let h = Heir::of_series(&[&t[2], &t[0], &t[1]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| match k {
            1 => {
                h.load("HEIR01");
                Some(String::new())
            }
            2 => {
                h.load("HEIR02");
                Some("done".into())
            }
            _ => panic!("asked {k} times"),
        },
    );
    let all = o.all();
    assert!(
        !all.contains("the cartridge in the drive does not hold it"),
        "{all}"
    );
    assert!(
        all.contains("the cartridge in the drive does hold it"),
        "{all}"
    );
}

/// `done` with a refused cartridge in the drive: the reason keeps its suffix,
/// "no cartridge that holds it was given", which is true there.
#[test]
fn done_with_a_refused_cartridge_keeps_the_no_cartridge_was_given_suffix() {
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    h.shelve_blank("BLANK");
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| match k {
            1 => {
                h.load("BLANK");
                Some("done".into())
            }
            _ => panic!("asked {k} times"),
        },
    );
    let all = o.all();
    assert!(
        all.contains("slice 1: this tape's plan does not hold it (it is on another cartridge); no cartridge that holds it was given"),
        "{all}"
    );
}

/// #548 T6.2-3: `--info`'s rows for the front index and the seal marker had
/// a blank size (the index cannot hold its own); each now says its size.
#[test]
fn info_gives_the_front_index_and_seal_marker_rows_a_size() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    for kind in ["front_index", "seal_marker"] {
        let row = o
            .stdout
            .lines()
            .find(|l| l.split_whitespace().nth(1) == Some(kind))
            .unwrap_or_else(|| panic!("no {kind} row: {}", o.stdout));
        let size: Vec<&str> = row.split_whitespace().skip(2).collect();
        assert!(
            size.len() >= 2 && size[0].parse::<u64>().is_ok_and(|n| n > 0) && size[1] == "bytes",
            "the {kind} row has no size: {row:?}"
        );
    }
}

// ---- T6.4-1 (#552): names uutils quotes ----

/// uutils' `sha256sum -c` quotes a name with a space, a quote, a `;`, a `*`,
/// a `$`, `,@%+=:` or a non-ASCII byte under `LC_ALL=C`. The per-file check
/// reads no name back, so a whole restore of such names is COMPLETE.
fn quoted_tape() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::one("none");
        shape.quoted_names = true;
        Tape::build(&shape)
    })
}

#[test]
fn a_whole_restore_of_names_a_tool_quotes_is_complete_with_no_damaged_file() {
    let t = quoted_tape();
    let h = Heir::of(t);
    let dest = h.dest("quoted");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{all}");
    assert!(!dest.join(".tapectl-damaged-files.txt").exists(), "{all}");
    for n in heir::QUOTED_NAMES {
        assert!(dest.join(n).is_file(), "{n} is restored: {all}");
    }
}

#[test]
fn a_damaged_file_among_quoted_names_is_the_only_one_reported() {
    let t = quoted_tape();
    let h = Heir::of(t);
    let dest = h.dest("quoted-damaged");
    let real = heir::host_tool("tar").expect("tar");
    h.put_tool("tar", &heir::corrupting_tar(&real, "caf\u{e9}.txt"));
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{all}");
    assert_eq!(
        damaged_list(&dest),
        vec!["caf\u{e9}.txt".to_string()],
        "{all}"
    );
}

// ---- #611, ADR-0012 item 313: a damaged tape ----

/// Make the read of tape file `n` of the cartridge in the drive fail with an
/// I/O error (the stand-in `dd`'s `.fail.N`).
fn fail_read(h: &Heir, n: usize) {
    std::fs::write(h.root.path().join("files").join(format!(".fail.{n}")), "").unwrap();
}

/// The text of tape file `n` of `t`, without its padding.
fn text_of(t: &Tape, n: usize) -> String {
    String::from_utf8_lossy(&t.files[n])
        .trim_end_matches('\0')
        .to_string()
}

const FILE0_WARNING: &str = "WARNING: File 0 cannot be read from /dev/nst0";

/// DI-1 (`volume-format-v3.md` 1.2 rule 2): a File 0 that gives a read error
/// is a damaged File 0, warned about and never a hard stop. Every mode runs
/// as it does on the sound tape, and nothing asks whether a cartridge is
/// loaded, since the rest of the tape reads.
#[test]
fn an_unreadable_file_0_is_warned_about_and_every_mode_runs_as_on_the_sound_tape() {
    let t = two();
    let good = Heir::of(t);
    let h = Heir::of(t);
    fail_read(&h, 0);
    let ka = key(&h, Who::TenantA);
    let ke = key(&h, Who::Escrow);
    // The label and the date in the index banner are File 0's; no other line
    // of these modes' output is. The script names itself by its path, which
    // is each harness's own.
    let body = |h: &Heir, s: &str| -> String {
        s.replace(h.root.path().to_str().unwrap(), "ROOT")
            .lines()
            .filter(|l| !l.starts_with("Index read from tape:"))
            .map(|l| format!("{l}\n"))
            .collect()
    };
    for args in [
        vec!["--find-envelope", "--key", &ka],
        vec!["--list", "--key", &ka],
        vec!["--where", heir::UNIT_A, "--key", &ka],
        vec!["--where", "--all", "--key", &ke],
        vec!["--find", "deep", "--key", &ke],
    ] {
        let want = good.run(&args);
        assert_eq!(want.code, 0, "{args:?} on the sound tape: {}", want.all());
        let o = h.run(&args);
        assert_eq!(o.code, want.code, "{args:?}: {}", o.all());
        assert!(o.stderr.contains(FILE0_WARNING), "{args:?}: {}", o.stderr);
        assert!(
            !o.all().contains("is a cartridge loaded"),
            "{args:?}: {}",
            o.all()
        );
        assert_eq!(body(&h, &o.stdout), body(&good, &want.stdout), "{args:?}");
    }

    // --info: the map and the seal, as on the sound tape; File 0's own facts
    // (the first two lines) are not known.
    let want = good.run(&["--info"]);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stderr.contains(FILE0_WARNING), "{}", o.stderr);
    let from_map = |s: &str| -> String { s.lines().skip(2).map(|l| format!("{l}\n")).collect() };
    assert!(
        from_map(&want.stdout).contains("the tape is complete, every planned file is on it"),
        "{}",
        want.stdout
    );
    assert_eq!(from_map(&o.stdout), from_map(&want.stdout));

    // --restore: every unit of the tape, each with its tenant's key, and every
    // file of it as the source had it.
    for (who, unit) in [(Who::TenantA, heir::UNIT_A), (Who::TenantB, heir::UNIT_B)] {
        let dest = h.dest(&format!("out-{unit}"));
        let o = h.run(&["--restore", "--key", &key(&h, who), "--to", dstr(&dest)]);
        let all = o.all();
        assert_eq!(o.code, 0, "{unit}: {all}");
        assert!(o.stderr.contains(FILE0_WARNING), "{unit}: {all}");
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{unit}: {all}");
        let got = heir::tree(&dest);
        for (path, bytes) in unit_files(t, unit) {
            assert_eq!(got.get(path), Some(bytes), "{unit} {path}: {all}");
        }
        assert!(
            !dest.join(".tapectl-damaged-files.txt").exists(),
            "{unit}: {all}"
        );
    }
}

/// DI-1 and File 1's sentence on `--verify`: a file that will not read is a
/// FAIL, File 0 too, and the run does not end `VERIFY PASSED`. Every other
/// file is still judged.
#[test]
fn verify_fails_an_unreadable_file_0_and_judges_every_other_file() {
    let t = two();
    let h = Heir::of(t);
    fail_read(&h, 0);
    let o = h.run(&["--verify"]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(o.stderr.contains(FILE0_WARNING), "{all}");
    let fail: Vec<&str> = o.stdout.lines().filter(|l| l.starts_with("FAIL")).collect();
    assert_eq!(fail.len(), 1, "{all}");
    assert!(
        fail[0].starts_with("FAIL     0  ") && fail[0].contains("cannot be read from the tape"),
        "{all}"
    );
    assert_eq!(
        o.stdout.matches("PASS ").count(),
        t.files.len() - 1,
        "every other file has a PASS line: {all}"
    );
    assert!(!o.stdout.contains("VERIFY PASSED"), "{all}");
    assert!(o.stdout.contains("VERIFY FAILED: 1 file(s)"), "{all}");
}

/// DI-1 keeps the fence (ADR-0012 item 313): with File 0 unreadable the seal
/// marker's `requires` decides, and a feature this script does not know is
/// refused by name.
#[test]
fn an_unreadable_file_0_leaves_the_seals_requires_to_refuse_an_unknown_feature() {
    let t = two();
    let h = Heir::of(t);
    fail_read(&h, 0);
    let last = t.files.len() - 1;
    let seal = text_of(t, last);
    assert!(seal.contains("requires = [\"mlkem768x25519\"]"), "{seal}");
    h.replace(
        last,
        seal.replace(
            "requires = [\"mlkem768x25519\"]",
            "requires = [\"future-thing\"]",
        )
        .as_bytes(),
    );
    let dest = h.dest("out");
    for args in [
        vec!["--info"],
        vec![
            "--restore",
            "--key",
            &key(&h, Who::TenantA),
            "--to",
            dstr(&dest),
        ],
    ] {
        let o = h.run(&args);
        assert_eq!(o.code, 1, "{args:?}: {}", o.all());
        assert!(o.stderr.contains(FILE0_WARNING), "{args:?}: {}", o.stderr);
        assert!(
            o.stderr
                .contains("the seal marker requires feature(s) this RESTORE.sh does not know")
                && o.stderr.contains("future-thing"),
            "{args:?}: {}",
            o.stderr
        );
    }
    assert!(heir::tree(&dest).is_empty(), "nothing was restored");

    // The fence does not depend on the seal keeping its parse rules: a seal
    // that names the feature and breaks rule S1 (its file_count is one off) is
    // refused by name too, with File 0 unread and with File 0 sound. Only the
    // check before `seal_valid` reaches it (H1 of the read of the fixes'
    // fixes); without it the tape would be read as an unsealed one.
    let fc = format!("\nfile_count = {}\n", t.files.len());
    assert!(seal.contains(&fc), "{seal}");
    let broken = seal
        .replace(
            "requires = [\"mlkem768x25519\"]",
            "requires = [\"future-thing\"]",
        )
        .replacen(&fc, &format!("\nfile_count = {}\n", t.files.len() + 1), 1);
    let unread = Heir::of(t);
    fail_read(&unread, 0);
    unread.replace(last, broken.as_bytes());
    let sound = Heir::of(t);
    sound.replace(last, broken.as_bytes());
    for (name, h) in [("File 0 does not read", &unread), ("File 0 reads", &sound)] {
        let dest = h.dest("out");
        for args in [
            vec!["--info"],
            vec![
                "--restore",
                "--key",
                &key(h, Who::TenantA),
                "--to",
                dstr(&dest),
            ],
        ] {
            let o = h.run(&args);
            assert_eq!(o.code, 1, "broken seal, {name} {args:?}: {}", o.all());
            assert!(
                o.stderr
                    .contains("the seal marker requires feature(s) this RESTORE.sh does not know")
                    && o.stderr.contains("future-thing")
                    && !o.stderr.contains("the tape is read as unsealed"),
                "broken seal, {name} {args:?}: {}",
                o.stderr
            );
        }
        assert!(
            heir::tree(&dest).is_empty(),
            "broken seal, {name}: nothing was restored"
        );
    }
}

/// DI-1: File 0 and the seal marker both unreadable. The tape is read as an
/// unsealed one from its front index, and the script says so, exactly as it
/// does for a File 0 that reads as garbage on a tape with no readable seal.
#[test]
fn an_unreadable_file_0_and_seal_read_as_an_unsealed_tape_as_a_garbage_file_0_does() {
    let t = two();
    let last = t.files.len() - 1;
    let garbage = Heir::of(t);
    garbage.replace(0, &heir::noise(4096, 7));
    fail_read(&garbage, last);
    let h = Heir::of(t);
    fail_read(&h, 0);
    fail_read(&h, last);
    let kb = key(&h, Who::TenantB);

    let want = garbage.run(&["--info"]);
    let o = h.run(&["--info"]);
    assert_eq!(want.code, 0, "{}", want.all());
    assert!(
        want.stdout.contains("Seal marker: NOT FOUND"),
        "{}",
        want.all()
    );
    assert_eq!(o.code, want.code, "{}", o.all());
    assert_eq!(o.stdout, want.stdout);
    assert!(
        o.stderr.contains(FILE0_WARNING)
            && o.stderr.contains("no seal marker found as the last file")
            && !o.all().contains("is a cartridge loaded"),
        "{}",
        o.stderr
    );

    let (dw, dh) = (garbage.dest("out"), h.dest("out"));
    let want = garbage.run(&["--restore", "--key", &kb, "--to", dstr(&dw)]);
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dh)]);
    assert_eq!(want.code, 0, "{}", want.all());
    assert_eq!(o.code, want.code, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_eq!(heir::tree(&dh), heir::tree(&dw));
    let got = heir::tree(&dh);
    for (path, bytes) in unit_files(t, heir::UNIT_B) {
        assert_eq!(got.get(path), Some(bytes), "{path}");
    }
}

/// DI-1: the question the old message asked ("is a cartridge loaded and is
/// DEVICE the right drive?") is still the right one when NOTHING reads: an
/// empty drive, or a tape whose File 0, front index and seal marker all fail.
/// It is decided by the later files, never by File 0 alone.
#[test]
fn a_drive_that_gives_nothing_is_asked_about_and_the_run_stops() {
    let t = two();
    let empty = Heir::of(t);
    empty.empty_bay();
    let dead = Heir::of(t);
    for n in [0, 3, t.files.len() - 1] {
        fail_read(&dead, n);
    }
    for (name, h) in [
        ("an empty drive", &empty),
        ("three unreadable files", &dead),
    ] {
        let o = h.run(&["--info"]);
        assert_eq!(o.code, 1, "{name}: {}", o.all());
        assert!(
            o.stderr
                .contains("FATAL: nothing can be read from /dev/nst0")
                && o.stderr
                    .contains("is a cartridge loaded and is /dev/nst0 the right drive?")
                && o.stderr.contains("there is no map of the tape")
                && o.stderr.contains("fsf N"),
            "{name}: {}",
            o.stderr
        );
    }
}

/// DI-3 and File 1's sentence on `--verify` ("a file that is missing or will
/// not read is a FAIL, and it ends `VERIFY PASSED` only for a sealed tape
/// every file of which passed"): File 3 is a file of the tape as any other.
/// One that gives a read error, or reads as bytes that are no front index,
/// is a FAIL. The other files are still judged, against the seal marker's
/// copy of the map, and the last line names that map.
#[test]
fn verify_fails_a_front_index_that_did_not_read_and_names_the_map_it_judged_by() {
    let t = two();
    let unreadable = Heir::of(t);
    fail_read(&unreadable, 3);
    let garbage = Heir::of(t);
    garbage.replace(3, &heir::noise(4096, 11));
    for (name, h) in [("a read error", &unreadable), ("garbage", &garbage)] {
        let o = h.run(&["--verify"]);
        let all = o.all();
        assert_eq!(o.code, 1, "{name}: {all}");
        assert!(!o.stdout.contains("VERIFY PASSED"), "{name}: {all}");
        let fail: Vec<&str> = o.stdout.lines().filter(|l| l.starts_with("FAIL")).collect();
        assert_eq!(fail.len(), 1, "{name}: {all}");
        assert!(
            fail[0].starts_with("FAIL     3  front_index ")
                && fail[0].contains("the seal marker's copy of it"),
            "{name}: {all}"
        );
        assert_eq!(
            o.stdout.matches("PASS ").count(),
            t.files.len() - 1,
            "{name}: every other file is still judged: {all}"
        );
        assert!(
            o.stdout.lines().last().unwrap().starts_with(
                "VERIFY FAILED: 1 file(s) differ from the seal marker's copy of the front index or cannot be read; "
            ),
            "{name}: {all}"
        );
        assert!(
            o.stderr
                .contains("falling back to the seal marker's own copy of it"),
            "{name}: {all}"
        );
    }
}

/// What rewrites one value of a map's line: given the value as written, it
/// returns the value to write.
type Edit = fn(&str) -> String;

/// A front index's text with one line of its entry at `pos` rewritten: `edit`
/// is given the value of `key` as written and returns the value to write.
/// Every other byte stays: one damaged line of the plain-text map.
fn entry_line_edited(text: &str, pos: usize, key: &str, edit: Edit) -> String {
    let entry = text
        .find(&format!("\nposition = {pos}\n"))
        .unwrap_or_else(|| panic!("the map has no entry {pos}"));
    let start = entry
        + text[entry..]
            .find(&format!("\n{key} = "))
            .unwrap_or_else(|| panic!("entry {pos} has no {key}"))
        + 1;
    let end = start + text[start..].find('\n').unwrap_or(text.len() - start);
    assert!(
        !text[entry + 1..start].contains("[[files]]"),
        "{key} of entry {pos}"
    );
    let value = text[start..end].split_once(" = ").unwrap().1;
    format!("{}{key} = {}{}", &text[..start], edit(value), &text[end..])
}

/// File 3 of `t` with one line of its entry at `pos` rewritten.
fn front_index_with(t: &Tape, pos: usize, key: &str, edit: Edit) -> Vec<u8> {
    entry_line_edited(&text_of(t, 3), pos, key, edit).into_bytes()
}

/// A quoted sha256 with its first digit changed.
fn another_hash(v: &str) -> String {
    let mut b = v.as_bytes().to_vec();
    b[1] = if b[1] == b'0' { b'1' } else { b'0' };
    String::from_utf8(b).unwrap()
}

/// A size one byte greater.
fn one_more(v: &str) -> String {
    (v.parse::<u64>().unwrap() + 1).to_string()
}

/// The tape files of tenant A's envelope on `t`, and of the other tenant's:
/// `(A's primary, its backup, the other tenant's primary)`. A's is the one its
/// key opens on the sound tape, and a backup is the `_backup` entry with its
/// primary's ciphertext hash.
fn tenant_envelopes(t: &Tape) -> (usize, usize, usize) {
    let h = Heir::of(t);
    let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
    let primaries = t.positions_of("tenant_envelope");
    let a = *primaries
        .iter()
        .find(|p| {
            o.stdout
                .contains(&format!("The key opens the envelope at file {p} "))
        })
        .unwrap_or_else(|| panic!("tenant A's key opens no envelope: {}", o.all()));
    let backup = t
        .entries
        .iter()
        .find(|e| {
            e.type_label == "tenant_envelope_backup"
                && e.sha256_encrypted == t.entries[a].sha256_encrypted
        })
        .unwrap()
        .position as usize;
    let other = *primaries.iter().find(|p| **p != a).unwrap();
    (a, backup, other)
}

fn restore_a(h: &Heir, dest: &std::path::Path) -> heir::Out {
    h.run(&[
        "--restore",
        "--key",
        &key(h, Who::TenantA),
        "--to",
        dstr(dest),
    ])
}

fn assert_unit_restored(t: &Tape, name: &str, dest: &std::path::Path, all: &str) {
    let got = heir::tree(dest);
    for (path, bytes) in unit_files(t, name) {
        assert_eq!(got.get(path), Some(bytes), "{path}: {all}");
    }
    assert!(!dest.join(".tapectl-damaged-files.txt").exists(), "{all}");
}

/// DI-4 (a), `volume-format-v3.md` 7.2 steps 3 and 4 as ADR-0012 item 313
/// amends them: one changed byte in File 3's line for an envelope (its hash,
/// its size or its type) makes the tape's two ends disagree, and costs a try.
/// The envelope is intact, the seal marker's own copy of the map says so, and
/// `age` authenticates what it opens: the tenant's envelope opens and the unit
/// restores whole, as it does when File 3 is lost altogether.
#[test]
fn one_changed_line_of_an_envelope_in_file_3_costs_a_try_and_not_the_envelope() {
    let t = two();
    let (a, _, _) = tenant_envelopes(t);
    let cases: [(&str, &str, Edit); 3] = [
        ("hash", "sha256_encrypted", another_hash),
        ("size", "size_bytes", one_more),
        ("type", "type", |_| "\"tenant_envelopf\"".to_string()),
    ];
    for (name, line, edit) in cases {
        let h = Heir::of(t);
        h.replace(3, &front_index_with(t, a, line, edit));
        let ka = key(&h, Who::TenantA);
        let o = h.run(&["--find-envelope", "--key", &ka]);
        let all = o.all();
        assert_eq!(o.code, 0, "{name}: {all}");
        assert!(
            o.stdout
                .contains(&format!("The key opens the envelope at file {a} ")),
            "{name}: {all}"
        );
        assert!(
            o.stderr.contains("the two ends of the tape disagree") && !all.contains("DAMAGED"),
            "{name}: {all}"
        );
        let o = h.run(&["--list", "--key", &ka]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        let dest = h.dest("out");
        let o = restore_a(&h, &dest);
        let all = o.all();
        assert_eq!(o.code, 0, "{name}: {all}");
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{name}: {all}");
        assert_unit_restored(t, heir::UNIT_A, &dest, &all);
    }
}

/// DI-4 (a): a backup is paired through either map. Here the primary IS
/// damaged and File 3's hash line for it is changed too, so File 3 pairs it
/// with no backup; the seal marker's copy does, and the backup opens. With the
/// backup damaged as well, the envelope matches neither map and is DAMAGED,
/// as before.
#[test]
fn a_damaged_envelope_whose_line_is_changed_too_is_replaced_by_its_backup_through_the_seals_copy() {
    let t = two();
    let (a, backup, _) = tenant_envelopes(t);
    let h = Heir::of(t);
    h.replace(3, &front_index_with(t, a, "sha256_encrypted", another_hash));
    h.flip(a, 200);
    let dest = h.dest("out");
    let o = restore_a(&h, &dest);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(
        o.stderr.contains(&format!(
            "reading the backup copy of the envelope at file {a}: file {backup}."
        )),
        "{all}"
    );
    assert_unit_restored(t, heir::UNIT_A, &dest, &all);

    h.flip(backup, 200);
    let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("envelope(s) on this tape are DAMAGED"),
        "{}",
        o.stderr
    );
}

/// What bash and its builtins say of a number they cannot read: never the
/// script's words.
const BASH_NUMBER_ERRORS: [&str; 4] = [
    "value too great for base",
    "invalid octal number",
    "invalid number",
    "syntax error",
];

fn assert_no_bash_error(all: &str, name: &str) {
    for words in BASH_NUMBER_ERRORS {
        assert!(!all.contains(words), "{name}: {words}: {all}");
    }
}

/// A number with its first digit made a zero.
fn leading_zero(v: &str) -> String {
    format!("0{}", &v[1..])
}

/// A number with its second character made a letter.
fn a_letter(v: &str) -> String {
    format!("{}x{}", &v[..1], &v[2..])
}

/// DI-4 (c): a size in File 3 with a leading zero or a letter is a damaged
/// line of the map. It never reaches bash's arithmetic unread as base 10 and
/// never reaches `head -c` as it stands, so the run goes on. Here the damaged
/// line is the OTHER tenant's envelope: tenant A's restore is whole.
#[test]
fn a_size_with_a_leading_zero_or_a_letter_in_another_tenants_line_does_not_end_the_run() {
    let t = two();
    let (_, _, b) = tenant_envelopes(t);
    let cases: [(&str, Edit); 2] = [("a leading zero", leading_zero), ("a letter", a_letter)];
    for (name, edit) in cases {
        let h = Heir::of(t);
        h.replace(3, &front_index_with(t, b, "size_bytes", edit));
        let dest = h.dest("out");
        let o = restore_a(&h, &dest);
        let all = o.all();
        assert_eq!(o.code, 0, "{name}: {all}");
        assert_no_bash_error(&all, name);
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{name}: {all}");
        assert_unit_restored(t, heir::UNIT_A, &dest, &all);
        if name == "a letter" {
            assert!(
                o.stderr.contains(&format!(
                    "the line the front index has for envelope file {b} gives no size that is a number"
                )),
                "{all}"
            );
        }
    }
}

/// DI-4 (c): `--verify` names a slice whose size line holds a letter as a
/// damaged line of the map, a FAIL of that line alone: the files after it are
/// still judged, where the tape used to be called unreadable from there on.
#[test]
fn verify_fails_the_one_line_whose_size_is_not_a_number_and_judges_the_rest() {
    let t = two();
    let slices = t.slice_positions();
    let p = slices[1];
    let last = *slices.last().unwrap();
    assert!(last > p);
    let h = Heir::of(t);
    h.replace(3, &front_index_with(t, p, "size_bytes", a_letter));
    let o = h.run(&["--verify"]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert_no_bash_error(&all, "--verify");
    let row = o
        .stdout
        .lines()
        .find(|l| l.starts_with(&format!("FAIL  {p:4}  data_slice")))
        .unwrap_or_else(|| panic!("no FAIL row for file {p}: {all}"));
    assert!(row.contains("gives no size that is a number"), "{all}");
    assert!(
        o.stdout.contains(&format!("PASS  {last:4}  data_slice"))
            && !o.stdout.contains("nothing after file"),
        "the later files are judged: {all}"
    );
}

/// DI-4 (c): a position is a plain decimal number. One with a leading zero
/// (which bash's arithmetic and printf read as octal, or refuse) makes File 3
/// inconsistent, and the map is the seal marker's copy. File 0's two
/// pointers are read as base 10 too.
#[test]
fn a_position_or_a_pointer_with_a_leading_zero_is_never_read_as_octal() {
    let t = two();
    let h = Heir::of(t);
    h.replace(3, &front_index_with(t, 8, "position", |v| format!("0{v}")));
    let o = h.run(&["--info"]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_no_bash_error(&all, "position = 08");
    assert!(
        o.stderr.contains("the front index is not consistent")
            && o.stderr
                .contains("falling back to the seal marker's own copy of it"),
        "{all}"
    );

    // File 0's front_index = 08: file 8 is no front index, and the map is the
    // seal marker's copy.
    let h = Heir::of(t);
    let file0 = text_of(t, 0);
    assert!(file0.contains("\nfront_index = 3\n"), "{file0}");
    h.replace(
        0,
        file0
            .replace("\nfront_index = 3\n", "\nfront_index = 08\n")
            .as_bytes(),
    );
    let o = h.run(&["--info"]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_no_bash_error(&all, "front_index = 08");
    assert!(
        o.stderr.contains("the front index (file 8) is unreadable"),
        "{all}"
    );

    // File 0's seal_marker with a leading zero, where mt cannot space to end
    // of data and the pointer is used: the seal is found at that file.
    let h = Heir::of(t);
    let last = t.files.len() - 1;
    let pointer = format!("\nseal_marker = {last}\n");
    assert!(file0.contains(&pointer), "{file0}");
    h.replace(
        0,
        file0
            .replace(&pointer, &format!("\nseal_marker = 0{last}\n"))
            .as_bytes(),
    );
    let o = h.run_with(&["--info"], &[("FAKE_MT_NO_EOD", "1")]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_no_bash_error(&all, "seal_marker with a leading zero");
    assert!(
        o.stdout
            .contains(&format!("Seal marker: present (file {last})")),
        "{all}"
    );
}

const SEAL_VOUCHES: &str =
    "the seal marker at the end of this tape states layout_version = 3 and requires no feature";

/// DI-9 (ADR-0012 item 313: the refusal stays, its words change). A File 0
/// whose `requires` names a feature this script does not know is refused, by
/// `volume-format-v3.md` 1.2 rule 1. When the seal marker reads and states
/// Layout 3 and no feature, the refusal says so (File 0 may be the damaged
/// one), points to File 1's steps by hand, and no longer names the RESTORE.sh
/// in this tape's File 2, the script already running, as the way on. When the
/// seal marker states the feature too, or does not read, the old way on is
/// kept: the tape may well be a later one.
#[test]
fn a_refusal_on_file_0s_requires_says_what_the_seal_marker_states() {
    let t = two();
    let last = t.files.len() - 1;
    let file0 = text_of(t, 0).replace(
        "requires = [\"mlkem768x25519\"]",
        "requires = [\"future-thing\"]",
    );
    let old_way = "the RESTORE.sh in this tape's own File 2";

    let h = Heir::of(t);
    h.replace(0, file0.as_bytes());
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("File 0 requires feature(s) this RESTORE.sh does not know: future-thing.")
            && o.stderr.contains(SEAL_VOUCHES)
            && o.stderr.contains("File 0 may be damaged")
            && o.stderr.contains("by the steps of File 1")
            && o.stderr.contains("fsf 1")
            && !o.stderr.contains(old_way),
        "{}",
        o.stderr
    );
    assert!(o.stdout.is_empty(), "the refusal stays: {}", o.stdout);
    // File 0, then the seal marker, and nothing else of the tape.
    assert_eq!(h.dd_reads(), vec![0, last]);

    let both = Heir::of(t);
    both.replace(0, file0.as_bytes());
    both.replace(
        last,
        text_of(t, last)
            .replace(
                "requires = [\"mlkem768x25519\"]",
                "requires = [\"future-thing\"]",
            )
            .as_bytes(),
    );
    let unread = Heir::of(t);
    unread.replace(0, file0.as_bytes());
    fail_read(&unread, last);
    for (name, h) in [
        ("the seal requires it too", &both),
        ("no seal reads", &unread),
    ] {
        let o = h.run(&["--info"]);
        assert_eq!(o.code, 1, "{name}: {}", o.all());
        assert!(
            o.stderr.contains("File 0 requires feature(s)")
                && o.stderr.contains(old_way)
                && !o.stderr.contains(SEAL_VOUCHES)
                && !o.stderr.contains("File 0 may be damaged"),
            "{name}: {}",
            o.stderr
        );
    }
}

/// DI-9: the same for a File 0 that states another magic or layout. With a
/// seal marker of another layout, or none, the tape is taken for the other
/// layout it says it is, and the way on is the one a reader of that layout
/// gives.
#[test]
fn a_refusal_on_file_0s_layout_keeps_its_old_way_on_when_the_seal_marker_does_not_vouch() {
    let t = two();
    let last = t.files.len() - 1;
    let file0 = text_of(t, 0)
        .replace("tapectl-volume-v3", "tapectl-volume-v2")
        .replace("layout_version = 3", "layout_version = 2");
    let other = Heir::of(t);
    other.replace(0, file0.as_bytes());
    other.replace(
        last,
        text_of(t, last)
            .replace("layout_version = 3", "layout_version = 2")
            .as_bytes(),
    );
    let unread = Heir::of(t);
    unread.replace(0, file0.as_bytes());
    fail_read(&unread, last);
    for (name, h) in [("a seal of Layout 2", &other), ("no seal reads", &unread)] {
        let o = h.run(&["--info"]);
        assert_eq!(o.code, 1, "{name}: {}", o.all());
        assert!(
            o.stderr.contains("a tapectl volume of Layout 2")
                && o.stderr.contains("Layout 3 only")
                && o.stderr.contains("RESTORE.sh in its own File 2")
                && o.stderr.contains("RESTORE-OLD.sh")
                && !o.stderr.contains(SEAL_VOUCHES)
                && !o.stderr.contains("File 0 may be damaged"),
            "{name}: {}",
            o.stderr
        );
    }
}

/// S-5: `--info`, `--verify` and `--find-envelope` print values of the
/// plain-text files (File 3's sizes, kinds and hashes, the seal marker's
/// `front_index_sha256`). None reaches the terminal as it stands: an escape
/// sequence in a damaged or foreign tape's map is shown as `?`.
#[test]
fn no_escape_sequence_of_a_plain_text_file_reaches_the_terminal() {
    let t = two();
    let (a, _, _) = tenant_envelopes(t);
    let slices = t.slice_positions();
    let last = t.files.len() - 1;
    let h = Heir::of(t);
    let mut map = text_of(t, 3);
    map = entry_line_edited(&map, slices[0], "size_bytes", |v| {
        format!("{v}\u{1b}]0;OWNED\u{7}\u{1b}[31m")
    });
    map = entry_line_edited(&map, slices[1], "type", |_| {
        "\"data_slice\u{1b}[2J\"".to_string()
    });
    map = entry_line_edited(&map, slices[2], "sha256_encrypted", |_| {
        "\"ab\u{1b}[2Jcd\"".to_string()
    });
    map = entry_line_edited(&map, a, "type", |_| {
        "\"tenant_envelope\u{1b}[2J\"".to_string()
    });
    h.replace(3, map.as_bytes());
    let seal = text_of(t, last);
    let bound = seal
        .lines()
        .find(|l| l.starts_with("front_index_sha256 = "))
        .unwrap();
    h.replace(
        last,
        seal.replace(
            bound,
            &bound.replace("sha256 = \"", "sha256 = \"\u{1b}[2J\u{7}"),
        )
        .as_bytes(),
    );
    let ka = key(&h, Who::TenantA);
    for args in [
        vec!["--info"],
        vec!["--verify"],
        vec!["--find-envelope", "--key", &ka],
    ] {
        let o = h.run(&args);
        let all = o.all();
        assert!(
            !all.contains('\u{1b}') && !all.contains('\u{7}'),
            "{args:?}: {all:?}"
        );
        // The run reached what it prints of the map.
        match args[0] {
            "--info" => assert!(all.contains("OWNED"), "{all:?}"),
            "--verify" => assert!(all.contains("the front index says ab??2Jcd"), "{all:?}"),
            _ => assert!(
                all.contains(&format!("The key opens the envelope at file {a} (")),
                "{all:?}"
            ),
        }
    }
}

// ---- ADR-0012 item 313: what an unreadable File 0 now reaches ----

/// `volume-format-v3.md` 1.2 rule 2: where File 0 states no magic or no
/// layout_version (it did not read, or is damaged), the seal marker's own
/// `layout_version` decides. One that is not 3 is another layout, refused by
/// name as File 0's would be. And by rule 1 (F9 of the read of #611's fixes),
/// a seal marker that keeps its parse rules and states another layout is
/// refused where File 0 states Layout 3 too, whether File 3 reads or not;
/// the words say the two ends disagree. A seal that breaks its parse rules
/// is no seal and states nothing: the tape reads as unsealed.
#[test]
fn the_seal_markers_layout_version_decides_when_file_0_states_none() {
    let t = two();
    let last = t.files.len() - 1;
    let seal = text_of(t, last);
    assert!(seal.contains("\nlayout_version = 3\n"), "{seal}");
    let seal4 = seal.replacen("\nlayout_version = 3\n", "\nlayout_version = 4\n", 1);
    let unread = Heir::of(t);
    unread.replace(last, seal4.as_bytes());
    fail_read(&unread, 0);
    let garbage = Heir::of(t);
    garbage.replace(last, seal4.as_bytes());
    garbage.replace(0, &heir::noise(4096, 7));
    for (name, h) in [
        ("File 0 does not read", &unread),
        ("File 0 is garbage", &garbage),
    ] {
        let dest = h.dest("out");
        for args in [
            vec!["--info"],
            vec![
                "--restore",
                "--key",
                &key(h, Who::TenantA),
                "--to",
                dstr(&dest),
            ],
        ] {
            let o = h.run(&args);
            assert_eq!(o.code, 1, "{name} {args:?}: {}", o.all());
            assert!(
                o.stderr.contains(
                    "FATAL: the seal marker at the end of this tape states layout_version 4"
                ) && o.stderr.contains("a tapectl volume of Layout 4")
                    && o.stderr.contains("This RESTORE.sh reads Layout 3 only")
                    && o.stderr.contains("the RESTORE.sh in its own File 2"),
                "{name} {args:?}: {}",
                o.stderr
            );
        }
        assert!(heir::tree(&dest).is_empty(), "{name}: nothing was restored");
    }

    // File 0 states Layout 3 (this arm pinned "the run goes on" before F9).
    let sound = Heir::of(t);
    sound.replace(last, seal4.as_bytes());
    let no_file_3 = Heir::of(t);
    no_file_3.replace(last, seal4.as_bytes());
    fail_read(&no_file_3, 3);
    for (name, h) in [
        ("File 3 reads", &sound),
        ("File 3 does not read", &no_file_3),
    ] {
        let dest = h.dest("out");
        for args in [
            vec!["--info"],
            vec![
                "--restore",
                "--key",
                &key(h, Who::TenantA),
                "--to",
                dstr(&dest),
            ],
        ] {
            let o = h.run(&args);
            assert_eq!(o.code, 1, "{name} {args:?}: {}", o.all());
            assert!(o.stdout.is_empty(), "{name} {args:?}: {}", o.all());
            assert!(
                o.stderr.contains(
                    "FATAL: the seal marker at the end of this tape states layout_version 4, and File 0 states Layout 3: the two ends of the tape disagree."
                ) && o.stderr.contains("If it is a tapectl volume of Layout 4, read it with the tapectl that wrote it.")
                    && o.stderr.contains("by the steps of File 1")
                    && !o.stderr.contains("RESTORE.sh in its own File 2"),
                "{name} {args:?}: {}",
                o.stderr
            );
        }
        assert!(heir::tree(&dest).is_empty(), "{name}: nothing was restored");
    }

    // A seal that breaks rule S1 is no seal: stating 4, it refuses nothing,
    // and the tape reads as it does with such a seal stating 3.
    let fc = format!("\nfile_count = {}\n", t.files.len());
    let broken = |s: &str| -> Vec<u8> {
        assert!(s.contains(&fc), "{s}");
        s.replacen(&fc, &format!("\nfile_count = {}\n", t.files.len() + 1), 1)
            .into_bytes()
    };
    let want = Heir::of(t);
    want.replace(last, &broken(&seal));
    let want = want.run(&["--info"]);
    let invalid = Heir::of(t);
    invalid.replace(last, &broken(&seal4));
    let o = invalid.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr.contains("the tape is read as unsealed") && !o.all().contains("Layout 4"),
        "{}",
        o.all()
    );
    assert_eq!(o.stdout, want.stdout, "{}", o.all());

    // Rule 2 holds "whether the seal keeps its parse rules or not": where
    // File 0 states none, the same broken seal stating 4 is refused. Only the
    // check before `seal_valid` reaches it (H1 of the read of the fixes'
    // fixes): the one after it sees valid seals alone.
    let unread = Heir::of(t);
    unread.replace(last, &broken(&seal4));
    fail_read(&unread, 0);
    let garbage = Heir::of(t);
    garbage.replace(last, &broken(&seal4));
    garbage.replace(0, &heir::noise(4096, 7));
    for (name, h) in [
        ("File 0 does not read", &unread),
        ("File 0 is garbage", &garbage),
    ] {
        let dest = h.dest("out");
        for args in [
            vec!["--info"],
            vec![
                "--restore",
                "--key",
                &key(h, Who::TenantA),
                "--to",
                dstr(&dest),
            ],
        ] {
            let o = h.run(&args);
            assert_eq!(o.code, 1, "broken seal, {name} {args:?}: {}", o.all());
            assert!(
                o.stderr.contains(
                    "FATAL: the seal marker at the end of this tape states layout_version 4, and File 0 states no magic or no layout_version"
                ) && o.stderr.contains("a tapectl volume of Layout 4")
                    && !o.stderr.contains("the tape is read as unsealed"),
                "broken seal, {name} {args:?}: {}",
                o.stderr
            );
        }
        assert!(
            heir::tree(&dest).is_empty(),
            "broken seal, {name}: nothing was restored"
        );
    }
}

/// The two units, ended early inside the second slice of the plan: the tape
/// is sealed short.
fn short_tape() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.warning_in_slice = Some(1);
        Tape::build(&shape)
    })
}

/// A short seal is classed short when File 0 does not give the plan's count.
/// The front index lists every file the write planned, so its own count is
/// the plan's where File 0's is absent (File 0 unread, or garbage). `--info`
/// and `--verify` then say of a short-sealed tape what they say with File 0
/// readable, apart from File 0's own lines and row: never "the tape is
/// complete, every planned file is on it".
#[test]
fn a_short_seal_is_classed_short_when_file_0_does_not_give_the_plan() {
    let t = short_tape();
    let good = Heir::of(t);
    let unread = Heir::of(t);
    fail_read(&unread, 0);
    let garbage = Heir::of(t);
    garbage.replace(0, &heir::noise(4096, 7));

    // --info: everything after File 0's own two lines.
    let from_map = |s: &str| -> String { s.lines().skip(2).map(|l| format!("{l}\n")).collect() };
    let want = good.run(&["--info"]);
    assert_eq!(want.code, 0, "{}", want.all());
    assert!(
        want.stdout.contains("this tape ended EARLY") && want.stdout.contains("NOT ON TAPE"),
        "{}",
        want.stdout
    );
    // --verify: every row but file 0's, and not the last line.
    let rows = |s: &str| -> String {
        let lines: Vec<&str> = s.lines().collect();
        lines[..lines.len() - 1]
            .iter()
            .filter(|l| l.split_whitespace().nth(1) != Some("0"))
            .map(|l| format!("{l}\n"))
            .collect()
    };
    let want_v = good.run(&["--verify"]);
    assert_eq!(want_v.code, 0, "{}", want_v.all());
    assert!(
        want_v.stdout.contains("NOT ON TAPE") && want_v.stdout.contains("short seal"),
        "{}",
        want_v.stdout
    );
    for (name, h) in [
        ("File 0 does not read", &unread),
        ("File 0 is garbage", &garbage),
    ] {
        let o = h.run(&["--info"]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert_eq!(from_map(&o.stdout), from_map(&want.stdout), "{name}");
        assert!(!o.stdout.contains("the tape is complete"), "{name}");
        let o = h.run(&["--verify"]);
        assert_eq!(o.code, 1, "{name}: {}", o.all());
        assert_eq!(rows(&o.stdout), rows(&want_v.stdout), "{name}");
        assert!(
            o.stdout
                .lines()
                .last()
                .unwrap()
                .starts_with("VERIFY FAILED: 1 file(s) "),
            "{name}: {}",
            o.stdout
        );
    }
}

/// Rewrite the text of tape file `n` of the shelved cartridge `cart`, keeping
/// the file's padded length.
fn edit_cart_text(h: &Heir, cart: &str, n: usize, edit: impl Fn(&str) -> String) {
    let p = h.cart_file(cart, n);
    let raw = std::fs::read(&p).unwrap();
    let text = String::from_utf8_lossy(&raw)
        .trim_end_matches('\0')
        .to_string();
    let mut new = edit(&text).into_bytes();
    assert!(new.len() <= raw.len());
    new.resize(raw.len(), 0);
    std::fs::write(&p, new).unwrap();
}

/// The whole unit of the span, restored from its first tape with the
/// cartridges of `offers` loaded one at each prompt.
fn restore_span(h: &Heir, dest: &std::path::Path, offers: &[&str]) -> heir::Out {
    let ka = key(h, Who::TenantA);
    h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(dest)],
        |k, _| {
            assert!(k <= offers.len(), "asked {k} times");
            h.load(offers[k - 1]);
            Some(String::new())
        },
    )
}

/// File 1's rule for taking a cartridge at the prompt: its front index lists
/// the next slice's sha256 at a position its own seal marker covers, and "a
/// label or an index never stands in for the hash". File 0 is no part of it.
/// A second cartridge whose File 0 gives a read error, or reads and states
/// nothing, is warned about and taken by that rule, and the unit completes.
#[test]
fn a_cartridge_whose_file_0_gives_nothing_is_taken_by_its_front_index_and_seal() {
    let t = span2();
    let second = t[1].label.as_str();
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want_dest = base.dest("out");
    let o = restore_span(&base, &want_dest, &[second]);
    assert_eq!(o.code, 0, "{}", o.all());
    let want_tree = heir::tree(&want_dest);
    assert!(!want_tree.is_empty());

    let unread = Heir::of_series(&[&t[0], &t[1]]);
    unread.fail_file(second, 0);
    let garbage = Heir::of_series(&[&t[0], &t[1]]);
    let mut noise = heir::noise(4096, 7);
    noise.resize(heir::BLOCK, 0);
    std::fs::write(garbage.cart_file(second, 0), noise).unwrap();
    for (name, h, warning) in [
        (
            "a read error",
            &unread,
            "WARNING: this cartridge: its first file cannot be read (",
        ),
        (
            "garbage",
            &garbage,
            "WARNING: this cartridge: its first file states no magic, layout_version, label or uuid",
        ),
    ] {
        let dest = h.dest("out");
        let o = restore_span(h, &dest, &[second]);
        let all = o.all();
        assert_eq!(o.code, 0, "{name}: {all}");
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{name}: {all}");
        assert!(
            all.contains(warning)
                && all.contains("Its front index and its seal marker decide whether it is taken")
                && all.contains("its front index lists each one's sha256")
                && !all.contains("Nothing is taken from it"),
            "{name}: {all}"
        );
        assert_eq!(all.matches(heir::PROMPT).count(), 1, "{name}: {all}");
        assert_eq!(heir::tree(&dest), want_tree, "{name}: {all}");
        assert!(damaged_list(&dest).is_empty(), "{name}: {all}");
    }
}

/// The fences hold through the seal marker when the offered cartridge's File 0
/// does not read: one whose seal marker names a feature this script does not
/// know, or states another layout, is refused by name, the prompt asks again,
/// and the sound cartridge is then taken.
#[test]
fn a_cartridge_whose_file_0_does_not_read_is_still_fenced_by_its_seal_marker() {
    let t = span2();
    let second = t[1].label.as_str();
    let last = t[1].files.len() - 1;
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want_dest = base.dest("out");
    let o = restore_span(&base, &want_dest, &[second]);
    assert_eq!(o.code, 0, "{}", o.all());

    let h = Heir::of_series(&[&t[0], &t[1]]);
    for (cart, from, to) in [
        (
            "FEATURE",
            "requires = [\"mlkem768x25519\"]",
            "requires = [\"future-thing\"]",
        ),
        (
            "LAYOUT4",
            "\nlayout_version = 3\n",
            "\nlayout_version = 4\n",
        ),
    ] {
        h.copy_cart(second, cart);
        h.fail_file(cart, 0);
        edit_cart_text(&h, cart, last, |s| {
            assert!(s.contains(from), "{cart}: {s}");
            s.replacen(from, to, 1)
        });
    }
    let dest = h.dest("out");
    let o = restore_span(&h, &dest, &["FEATURE", "LAYOUT4", second]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_eq!(all.matches(heir::PROMPT).count(), 3, "{all}");
    assert!(
        all.contains(
            "NOTE: the seal marker requires feature(s) this RESTORE.sh does not know: future-thing."
        ) && all.contains("NOTE: the seal marker at the end of this tape states layout_version 4")
            && !all.contains("FATAL"),
        "{all}"
    );
    assert_eq!(heir::tree(&dest), heir::tree(&want_dest), "{all}");
}

/// The other half: the tape the run STARTED on has a File 0 that does not
/// read, and `done` is answered at the prompt for a slice it does not hold.
/// It is recognised as the cartridge in the drive (it gave no File 0 then and
/// gives none now), and what it holds is restored, as on a start tape whose
/// File 0 reads.
#[test]
fn done_on_a_start_tape_whose_file_0_does_not_read_still_restores_what_it_holds() {
    let t = span2();
    let base = Heir::of_series(&[&t[1], &t[0]]);
    let want_dest = base.dest("out");
    let ka = key(&base, Who::TenantA);
    base.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&want_dest)]);
    let want_tree = heir::tree(&want_dest);
    assert!(!want_tree.is_empty());
    let h = Heir::of_series(&[&t[1], &t[0]]);
    fail_read(&h, 0);
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ka, "--all", "--to", dstr(&dest)]);
    let all = o.all();
    assert!(all.contains(FILE0_WARNING), "{all}");
    assert!(!all.contains("NOT IN THE DRIVE"), "{all}");
    assert_eq!(heir::tree(&dest), want_tree, "{all}");
    assert_eq!(damaged_list(&dest), damaged_list(&want_dest), "{all}");
}

/// `--verify` on a tape with no seal stops at the first file that does not
/// read: that may be the end of the data. A File 0 that does not read is not
/// the end, since the front index after it was read: every later file is
/// judged, and the run ends VERIFY FAILED with file 0's row. The stop at the
/// true end stays.
#[test]
fn verify_on_an_unsealed_tape_does_not_stop_at_a_file_0_that_does_not_read() {
    let t = two();
    let last = t.files.len() - 1;
    let h = Heir::of(t);
    h.cut_after(last);
    fail_read(&h, 0);
    let o = h.run(&["--verify"]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    let fail: Vec<&str> = o.stdout.lines().filter(|l| l.starts_with("FAIL")).collect();
    assert_eq!(fail.len(), 1, "{all}");
    assert!(
        fail[0].starts_with("FAIL     0  ") && fail[0].contains("cannot be read from the tape"),
        "{all}"
    );
    assert_eq!(
        o.stdout.matches("PASS ").count(),
        last - 1,
        "every file after file 0 and before the missing seal is judged: {all}"
    );
    assert!(!o.stdout.contains("nothing after file"), "{all}");
    assert!(o.stdout.contains("there is no seal marker"), "{all}");
    assert!(
        o.stdout.lines().last().unwrap().starts_with(
            "VERIFY FAILED: 1 file(s) differ from the front index or cannot be read; "
        ),
        "{all}"
    );

    // A slice that does not read on a tape with no seal still ends the walk.
    let p = t.slice_positions()[1];
    let h = Heir::of(t);
    h.cut_after(last);
    fail_read(&h, p);
    let o = h.run(&["--verify"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout
            .contains(&format!("nothing after file {p} was tried")),
        "{}",
        o.stdout
    );
}

/// `--verify`'s row for a file whose hash differs names the map it was judged
/// by: "the front index says" when File 3 read (the words are unchanged), and
/// "the seal marker's copy of the front index says" when the map is that copy.
#[test]
fn verifys_mismatch_row_names_the_map_it_judged_by() {
    let t = two();
    let p = t.slice_positions()[1];
    let row_of = |h: &Heir| -> String {
        let o = h.run(&["--verify"]);
        assert_eq!(o.code, 1, "{}", o.all());
        o.stdout
            .lines()
            .find(|l| l.starts_with(&format!("FAIL  {p:4}  data_slice")))
            .unwrap_or_else(|| panic!("no FAIL row for file {p}: {}", o.all()))
            .to_string()
    };
    let h = Heir::of(t);
    h.flip(p, 100);
    let row = row_of(&h);
    assert!(row.contains(", the front index says "), "{row}");

    let h = Heir::of(t);
    fail_read(&h, 3);
    h.flip(p, 100);
    let row = row_of(&h);
    assert!(
        row.contains(", the seal marker's copy of the front index says ")
            && !row.contains(", the front index says "),
        "{row}"
    );
}

/// An envelope is called damaged only once no map is left to try it by. Where
/// the two ends of the tape disagree and the envelope differs from File 3's
/// line, the NOTE says that, and that the seal marker's copy of the map is
/// tried; the word "damaged" as a verdict comes only when it matches neither.
#[test]
fn an_envelope_is_not_called_damaged_before_the_seal_markers_copy_was_tried() {
    let t = two();
    let (a, backup, _) = tenant_envelopes(t);
    let ka_of = |h: &Heir| key(h, Who::TenantA);

    // File 3's line is the damaged one: the envelope opens, and is never
    // called damaged.
    let h = Heir::of(t);
    h.replace(3, &front_index_with(t, a, "sha256_encrypted", another_hash));
    let o = h.run(&["--find-envelope", "--key", &ka_of(&h)]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(
        all.contains(&format!(
            "NOTE: envelope file {a} differs from the hash File 3's line gives it; the seal marker's copy of the map is tried before it is called damaged."
        )) && !all.contains(": damaged.")
            && !all.contains("DAMAGED"),
        "{all}"
    );

    // Both copies ARE damaged: each is called damaged once it matched neither
    // map, by the last map tried.
    h.flip(a, 200);
    h.flip(backup, 200);
    let o = h.run(&["--find-envelope", "--key", &ka_of(&h)]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    for pos in [a, backup] {
        assert!(
            all.contains(&format!(
                "NOTE: envelope file {pos} differs from the seal marker's copy of the front index's hash: damaged."
            )),
            "file {pos}: {all}"
        );
    }
    assert!(
        all.contains("envelope(s) on this tape are DAMAGED"),
        "{all}"
    );

    // A tape whose two ends agree: the words are as they were.
    let h = Heir::of(t);
    h.flip(a, 200);
    let o = h.run(&["--find-envelope", "--key", &ka_of(&h)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr.contains(&format!(
            "NOTE: envelope file {a} differs from the front index's hash: damaged."
        )),
        "{}",
        o.stderr
    );
}

/// A cartridge is never taken for the one in the drive because its File 0
/// fails too. The run starts on a tape whose File 0 does not read, so that
/// tape is known by its front index, not by a File 0 that gave nothing. A
/// cartridge NOTHING of which reads, offered at the prompt, is named as
/// unreadable and the prompt asks again; with `done` answered while it is in
/// the drive, nothing is read from it and the start tape's slices are said to
/// be on a tape that is not in the drive.
#[test]
fn a_cartridge_nothing_of_which_reads_is_not_taken_for_a_start_tape_with_no_file_0() {
    let t = span2();
    let (first, start) = (t[0].label.as_str(), t[1].label.as_str());
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want_dest = base.dest("out");
    let o = restore_span(&base, &want_dest, &[start]);
    assert_eq!(o.code, 0, "{}", o.all());
    let dead_heir = || -> Heir {
        let h = Heir::of_series(&[&t[1], &t[0]]);
        fail_read(&h, 0);
        h.copy_cart(first, "DEAD");
        for n in [0, 3, t[0].files.len() - 1] {
            h.fail_file("DEAD", n);
        }
        h
    };

    // ENTER with the dead cartridge loaded, then the two sound ones in turn.
    let h = dead_heir();
    let dest = h.dest("out");
    let o = restore_span(&h, &dest, &["DEAD", first, start]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_eq!(all.matches(heir::PROMPT).count(), 3, "{all}");
    assert!(
        all.contains("NOTE: this cartridge is unreadable: its first file cannot be read (")
            && !all.contains("is the same cartridge"),
        "{all}"
    );
    assert_eq!(heir::tree(&dest), heir::tree(&want_dest), "{all}");

    // `done` with the dead cartridge in the drive.
    let h = dead_heir();
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| {
            assert_eq!(k, 1, "asked {k} times");
            h.load("DEAD");
            Some("done".into())
        },
    );
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(all.contains("NOT IN THE DRIVE"), "{all}");
    for wrong in ["could not be read at file", "differs from the front index"] {
        assert!(!all.contains(wrong), "{wrong}: {all}");
    }
}

// ---- ADR-0012 item 313: what the independent read of the fixes found ----

const MIB: usize = 1024 * 1024;

/// The bytes the work directories under `dest` hold in all, and the
/// cartridge directories (`cart.N`) in them.
fn work_dirs(dest: &std::path::Path) -> (u64, Vec<String>) {
    fn walk(d: &std::path::Path, bytes: &mut u64, carts: &mut Vec<String>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let Ok(m) = e.path().symlink_metadata() else {
                continue;
            };
            if m.is_dir() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with("cart.") {
                    carts.push(n);
                }
                walk(&e.path(), bytes, carts);
            } else {
                *bytes += m.len();
            }
        }
    }
    let (mut bytes, mut carts) = (0, Vec::new());
    for e in std::fs::read_dir(dest).unwrap().flatten() {
        if e.file_name().to_string_lossy().starts_with(".tapectl-work") {
            walk(&e.path(), &mut bytes, &mut carts);
        }
    }
    (bytes, carts)
}

/// The reads the stand-in `dd` was given a count for: (tape file, blocks).
fn counted_reads(h: &Heir) -> Vec<(usize, usize)> {
    std::fs::read_to_string(h.root.path().join("state/dd.counts"))
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let (p, n) = l.split_once(' ').unwrap();
            (p.parse().unwrap(), n.parse().unwrap())
        })
        .collect()
}

/// Every read of tape file `n` stopped at 33 blocks (16 MiB and one block),
/// and there was at least one.
fn every_read_of_file_is_capped(h: &Heir, n: usize, what: &str) {
    let reads = h.ops().iter().filter(|l| **l == format!("dd {n}")).count();
    let capped: Vec<usize> = counted_reads(h)
        .into_iter()
        .filter(|(p, _)| *p == n)
        .map(|(_, c)| c)
        .collect();
    assert!(reads > 0, "{what}: file {n} was never read");
    assert_eq!(
        capped.len(),
        reads,
        "{what}: a read of file {n} had no count: {:?}",
        h.ops()
    );
    assert!(
        capped.iter().all(|c| *c == 33),
        "{what}: file {n} read with counts {capped:?}"
    );
}

/// F1 of the read of #611's fixes: File 0 and the front index are read no
/// further than 16 MiB (and one block, to know a longer one), as tapectl's
/// own reader holds them (`SMALL_FILE_CAP`): a longer file is neither. A
/// foreign cartridge offered at the prompt, whose file 3 is 64 MiB, is
/// refused with no more than that read of it; its directory in the work
/// directory is gone at the next prompt; and the sound cartridge offered
/// then is taken.
#[test]
fn a_foreign_cartridge_at_the_prompt_is_read_no_further_than_16_mib_and_leaves_nothing() {
    let t = span2();
    let second = t[1].label.as_str();
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want_dest = base.dest("out");
    let o = restore_span(&base, &want_dest, &[second]);
    assert_eq!(o.code, 0, "{}", o.all());

    let h = Heir::of_series(&[&t[0], &t[1]]);
    h.shelve(
        "FOREIGN",
        &[
            b"AMANDA: TAPESTART DATE 20261127 TAPE DailySet1-07\n".to_vec(),
            heir::text(2000, 1),
            heir::text(2000, 2),
            heir::noise(64 * MIB, 3),
            heir::text(2000, 4),
        ],
    );
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let mut at_prompt = Vec::new();
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| {
            assert!(k <= 2, "asked {k} times");
            at_prompt.push(work_dirs(&dest));
            h.load(["FOREIGN", second][k - 1]);
            Some(String::new())
        },
    );
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{all}");
    assert_eq!(heir::tree(&dest), heir::tree(&want_dest), "{all}");
    assert!(
        all.contains("tape file 3 is longer than 16 MiB")
            && all.contains("NOTE: this cartridge is not a tapectl volume"),
        "{all}"
    );
    assert_eq!(at_prompt.len(), 2, "{all}");
    let ((before, _), (after, carts)) = (&at_prompt[0], &at_prompt[1]);
    assert!(
        *after <= before + 16 * MIB as u64,
        "the work directory grew from {before} to {after} bytes"
    );
    assert!(carts.is_empty(), "left behind: {carts:?}");
    every_read_of_file_is_capped(&h, 3, "the run");
}

/// F1: a start tape whose File 0 is 64 MiB of noise. File 0 is read no
/// further than 16 MiB and one block, and is said to be no tapectl File 0. On
/// a tape nothing else of which is a map, the run is refused; on one whose
/// front index and seal marker are sound, that File 0 is a damaged File 0 as
/// one that does not read is (`volume-format-v3.md` 1.2 rule 2), and the
/// tape reads.
#[test]
fn a_file_0_longer_than_16_mib_is_no_file_0_and_is_not_read_whole() {
    let t = two();
    let long = heir::noise(64 * MIB, 5);
    let foreign = Heir::with_files(
        t,
        vec![
            long.clone(),
            heir::text(2000, 1),
            heir::text(2000, 2),
            heir::text(2000, 3),
        ],
    );
    let o = foreign.run(&["--info"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.is_empty(), "{}", o.stdout);
    assert!(
        o.stderr.contains(
            "WARNING: File 0 on /dev/nst0 is longer than 16 MiB, more than a tapectl File 0 can be"
        ) && o.stderr.contains("FATAL: "),
        "{}",
        o.stderr
    );
    every_read_of_file_is_capped(&foreign, 0, "a foreign tape");

    let good = Heir::of(t).run(&["--info"]);
    let h = Heir::of(t);
    h.replace(0, &long);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr.contains(
            "WARNING: File 0 on /dev/nst0 is longer than 16 MiB, more than a tapectl File 0 can be"
        ),
        "{}",
        o.stderr
    );
    let from_map = |s: &str| -> String { s.lines().skip(2).map(|l| format!("{l}\n")).collect() };
    assert_eq!(from_map(&o.stdout), from_map(&good.stdout), "{}", o.all());
    every_read_of_file_is_capped(&h, 0, "a sound tape");
}

/// The two edits of a seal marker's claims a Layout 3 reader refuses: a
/// feature it does not know, and another layout.
const SEAL_CLAIMS: [(&str, &str, &str); 2] = [
    (
        "FEATURE",
        "requires = [\"mlkem768x25519\"]",
        "requires = [\"future-thing\"]",
    ),
    (
        "LAYOUT4",
        "\nlayout_version = 3\n",
        "\nlayout_version = 4\n",
    ),
];

/// F3 of the read of #611's fixes: the seal marker's claims are the fence
/// where neither File 0 nor File 3 reads (`establish`'s fallback, the map
/// the seal's own copy). A seal marker that names a feature this script does
/// not know, or states another layout, is refused by name there too, and
/// nothing is restored.
#[test]
fn with_file_0_and_file_3_unread_the_seal_markers_claims_still_refuse() {
    let t = two();
    let last = t.files.len() - 1;
    for (name, from, to) in SEAL_CLAIMS {
        let h = Heir::of(t);
        fail_read(&h, 0);
        fail_read(&h, 3);
        let seal = text_of(t, last);
        assert!(seal.contains(from), "{name}: {seal}");
        h.replace(last, seal.replacen(from, to, 1).as_bytes());
        let dest = h.dest("out");
        for args in [
            vec!["--info"],
            vec![
                "--restore",
                "--key",
                &key(&h, Who::TenantA),
                "--to",
                dstr(&dest),
            ],
        ] {
            let o = h.run(&args);
            assert_eq!(o.code, 1, "{name} {args:?}: {}", o.all());
            assert!(o.stdout.is_empty(), "{name} {args:?}: {}", o.all());
            let refusal = if name == "FEATURE" {
                "FATAL: the seal marker requires feature(s) this RESTORE.sh does not know: future-thing."
            } else {
                "FATAL: the seal marker at the end of this tape states layout_version 4"
            };
            assert!(
                o.stderr.contains(FILE0_WARNING)
                    && o.stderr
                        .contains("falling back to the seal marker's own copy of it")
                    && o.stderr.contains(refusal),
                "{name} {args:?}: {}",
                o.stderr
            );
        }
        assert!(heir::tree(&dest).is_empty(), "{name}: nothing was restored");
    }
}

/// F3: the same fence at the prompt, for a cartridge whose File 0 and File 3
/// both fail, so that it is judged by its seal marker's copy of the map
/// alone. One whose seal marker names an unknown feature, or states another
/// layout, is refused by name, the prompt asks again, and the sound
/// cartridge is then taken.
#[test]
fn a_cartridge_judged_by_its_seal_marker_alone_is_fenced_by_its_claims() {
    let t = span2();
    let second = t[1].label.as_str();
    let last = t[1].files.len() - 1;
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want_dest = base.dest("out");
    let o = restore_span(&base, &want_dest, &[second]);
    assert_eq!(o.code, 0, "{}", o.all());

    let h = Heir::of_series(&[&t[0], &t[1]]);
    for (cart, from, to) in SEAL_CLAIMS {
        h.copy_cart(second, cart);
        h.fail_file(cart, 0);
        h.fail_file(cart, 3);
        edit_cart_text(&h, cart, last, |s| {
            assert!(s.contains(from), "{cart}: {s}");
            s.replacen(from, to, 1)
        });
    }
    let dest = h.dest("out");
    let o = restore_span(&h, &dest, &["FEATURE", "LAYOUT4", second]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_eq!(all.matches(heir::PROMPT).count(), 3, "{all}");
    assert_eq!(
        all.matches(
            "the front index of this cartridge is unreadable: using the seal marker's copy of it"
        )
        .count(),
        2,
        "each refused cartridge is judged by its seal marker's copy: {all}"
    );
    assert!(
        all.contains(
            "NOTE: the seal marker requires feature(s) this RESTORE.sh does not know: future-thing."
        ) && all.contains("NOTE: the seal marker at the end of this tape states layout_version 4")
            && !all.contains("FATAL"),
        "{all}"
    );
    assert_eq!(heir::tree(&dest), heir::tree(&want_dest), "{all}");
}

/// F9 at the prompt: a cartridge whose File 0 states Layout 3 and whose seal
/// marker, keeping its parse rules, states another layout is refused by
/// name, whether it is judged by its front index or, File 3 failing, by its
/// seal marker's copy alone. The prompt asks again and the sound cartridge
/// is then taken.
#[test]
fn a_cartridge_whose_seal_marker_states_another_layout_is_refused_whatever_file_0_states() {
    let t = span2();
    let second = t[1].label.as_str();
    let last = t[1].files.len() - 1;
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want_dest = base.dest("out");
    let o = restore_span(&base, &want_dest, &[second]);
    assert_eq!(o.code, 0, "{}", o.all());

    let h = Heir::of_series(&[&t[0], &t[1]]);
    for cart in ["LAYOUT4", "LAYOUT4-NO-FILE-3"] {
        h.copy_cart(second, cart);
        edit_cart_text(&h, cart, last, |s| {
            s.replacen("\nlayout_version = 3\n", "\nlayout_version = 4\n", 1)
        });
    }
    h.fail_file("LAYOUT4-NO-FILE-3", 3);
    let dest = h.dest("out");
    let o = restore_span(&h, &dest, &["LAYOUT4", "LAYOUT4-NO-FILE-3", second]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_eq!(all.matches(heir::PROMPT).count(), 3, "{all}");
    assert_eq!(
        all.matches("NOTE: the seal marker at the end of this tape states layout_version 4, and File 0 states Layout 3: the two ends of the tape disagree.")
            .count(),
        2,
        "{all}"
    );
    assert!(!all.contains("FATAL"), "{all}");
    assert_eq!(heir::tree(&dest), heir::tree(&want_dest), "{all}");
}

/// The first line of `--info`.
fn tape_line(o: &heir::Out) -> String {
    o.stdout.lines().next().unwrap_or_default().to_string()
}

/// F6 of the read of #611's fixes: File 1 tells the heir to read which tape
/// is in the drive off `--info`'s first line ("Tape: LABEL"). Where File 0
/// gives no label, the label is the front index's (`[index] volume`), else
/// a valid seal marker's (`[seal] volume`), and the line says File 0 gave
/// none. No file but File 0 states the uuid, and the line says that too. A
/// sound File 0's line is as it was.
#[test]
fn with_file_0_unread_the_tape_line_takes_the_label_from_the_front_index_or_the_seal() {
    let t = two();
    let last = t.files.len() - 1;
    let label = &t.label;
    let sound = Heir::of(t).run(&["--info"]);
    assert!(
        tape_line(&sound).starts_with(&format!("Tape: {label}   uuid "))
            && !tape_line(&sound).contains("not known"),
        "{}",
        sound.stdout
    );

    let index_text = text_of(t, 3);
    let line = format!("\nvolume = \"{label}\"\n");
    assert!(index_text.contains(&line), "{index_text}");
    let no_volume = index_text.replacen(&line, "\n", 1);

    let from_index = Heir::of(t);
    fail_read(&from_index, 0);
    let from_seal = Heir::of(t);
    fail_read(&from_seal, 0);
    fail_read(&from_seal, 3);
    let index_says_none = Heir::of(t);
    fail_read(&index_says_none, 0);
    index_says_none.replace(3, no_volume.as_bytes());
    let none = Heir::of(t);
    fail_read(&none, 0);
    none.replace(3, no_volume.as_bytes());
    fail_read(&none, last);
    let uuid = "   uuid not known (File 0 gives none)";
    for (name, h, want) in [
        (
            "File 0 unread",
            &from_index,
            format!("Tape: {label} (File 0 gives no label: this one is the front index's){uuid}"),
        ),
        (
            "File 0 and File 3 unread",
            &from_seal,
            format!("Tape: {label} (File 0 gives no label: this one is the seal marker's){uuid}"),
        ),
        (
            "File 3 states no label",
            &index_says_none,
            format!("Tape: {label} (File 0 gives no label: this one is the seal marker's){uuid}"),
        ),
        (
            "nothing states a label",
            &none,
            format!("Tape: not known (File 0 gives no label, and neither the front index nor a valid seal marker states one){uuid}"),
        ),
    ] {
        let o = h.run(&["--info"]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert_eq!(tape_line(&o), want, "{name}: {}", o.all());
    }
}

/// F6 at the prompt and after it: a cartridge taken whose File 0 does not
/// read says which tape it is by its front index's label, and that label is
/// the one the run names it by afterwards. The start tape too: with its File
/// 0 unread, `done` with another cartridge in the drive names it by label,
/// not as "the run started on".
#[test]
fn a_tape_whose_file_0_does_not_read_is_named_by_its_front_indexs_label() {
    let t = span2();
    let second = t[1].label.as_str();
    let h = Heir::of_series(&[&t[0], &t[1]]);
    h.fail_file(second, 0);
    let dest = h.dest("out");
    let o = restore_span(&h, &dest, &[second]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(
        all.contains(&format!(
            "This cartridge identifies as: {second} (its File 0 gives no label: this one is its front index's)"
        )),
        "{all}"
    );

    let h = Heir::of_series(&[&t[1], &t[0]]);
    fail_read(&h, 0);
    h.shelve_blank("BLANK");
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| match k {
            1 => {
                h.load("BLANK");
                Some(String::new())
            }
            2 => Some("done".into()),
            _ => panic!("asked {k} times"),
        },
    );
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(
        all.contains(&format!(
            "NOT IN THE DRIVE: slices 2-8 of 8 of unit {} (version 1) are on the tape {second}, which is not in the drive now",
            heir::UNIT_A
        )) && all.contains(&format!("Load {second} and")),
        "{all}"
    );
    assert!(!all.contains("the run started on"), "{all}");
}

/// F2 of the read of #611's fixes: DI-9's words at the prompt. A cartridge
/// whose File 0 states another layout, or a feature this script does not
/// know, is still refused (item 313, `volume-format-v3.md` 1.2 rule 1); when
/// its seal marker reads and states Layout 3 and no feature, the words say so
/// and point to File 1's steps by hand, as at the start of a run, and no
/// longer send the heir to the RESTORE.sh in its File 2. With the seal
/// marker stating the feature too, the old way on stays. The sound cartridge
/// offered last is taken.
#[test]
fn a_cartridge_refused_on_file_0s_word_at_the_prompt_says_what_its_seal_marker_states() {
    let t = span2();
    let second = t[1].label.as_str();
    let last = t[1].files.len() - 1;
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want_dest = base.dest("out");
    let o = restore_span(&base, &want_dest, &[second]);
    assert_eq!(o.code, 0, "{}", o.all());

    let h = Heir::of_series(&[&t[0], &t[1]]);
    let feature = |s: &str| {
        s.replacen(
            "requires = [\"mlkem768x25519\"]",
            "requires = [\"future-thing\"]",
            1,
        )
    };
    h.copy_cart(second, "LAYOUT4");
    edit_cart_text(&h, "LAYOUT4", 0, |s| {
        s.replacen("\nlayout_version = 3\n", "\nlayout_version = 4\n", 1)
    });
    h.copy_cart(second, "FEATURE");
    edit_cart_text(&h, "FEATURE", 0, feature);
    h.copy_cart(second, "BOTH");
    edit_cart_text(&h, "BOTH", 0, feature);
    edit_cart_text(&h, "BOTH", last, feature);
    let dest = h.dest("out");
    let o = restore_span(&h, &dest, &["LAYOUT4", "FEATURE", "BOTH", second]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_eq!(all.matches(heir::PROMPT).count(), 4, "{all}");
    let notes: Vec<&str> = all
        .split("\n>>> Load the cartridge")
        .skip(1)
        .take(3)
        .collect();
    assert_eq!(notes.len(), 3, "{all}");
    let (layout4, feat, both) = (notes[0], notes[1], notes[2]);
    assert!(
        layout4.contains(
            "NOTE: this cartridge is a tapectl volume of Layout 4 (magic tapectl-volume-v3)"
        ) && layout4.contains(SEAL_VOUCHES)
            && layout4.contains("by the steps of File 1")
            && !layout4.contains("RESTORE.sh in its own File 2"),
        "{layout4}"
    );
    assert!(
        feat.contains("NOTE: this cartridge requires feature(s) future-thing")
            && feat.contains(SEAL_VOUCHES)
            && feat.contains("by the steps of File 1")
            && !feat.contains("own File 2"),
        "{feat}"
    );
    assert!(
        both.contains("NOTE: this cartridge requires feature(s) future-thing")
            && both.contains("or the RESTORE.sh in this tape's own File 2.")
            && !both.contains(SEAL_VOUCHES),
        "{both}"
    );
    assert!(!all.contains("FATAL"), "{all}");
    assert_eq!(heir::tree(&dest), heir::tree(&want_dest), "{all}");
}

/// F4 of the read of #611's fixes: File 0's `total_files` is a number off a
/// plain-text file like the others, held to at most 18 digits (DI-4(c)). A
/// value of 19 or 20 digits is a damaged line, never bash's own words: the
/// plan's count is then the front index's, and the tape reads as the sound
/// one does.
#[test]
fn a_total_files_too_long_to_be_a_number_is_a_damaged_line() {
    let t = two();
    let good = Heir::of(t).run(&["--info"]);
    let file0 = text_of(t, 0);
    let line = format!("\ntotal_files = {}\n", t.files.len());
    assert!(file0.contains(&line), "{file0}");
    for digits in ["9999999999999999999", "99999999999999999999"] {
        let h = Heir::of(t);
        h.replace(
            0,
            file0
                .replacen(&line, &format!("\ntotal_files = {digits}\n"), 1)
                .as_bytes(),
        );
        let o = h.run(&["--info"]);
        let all = o.all();
        assert_eq!(o.code, 0, "{digits}: {all}");
        assert_no_bash_error(&all, digits);
        assert!(!all.contains("RESTORE.sh: line "), "{digits}: {all}");
        assert!(!all.contains("not consistent"), "{digits}: {all}");
        assert_eq!(o.stdout, good.stdout, "{digits}: {all}");
    }
}

/// F5 of the read of #611's fixes: where `mt` cannot space to end of data,
/// the seal marker is read at its planned position (`volume-format-v3.md`
/// 1.2 rule 6): File 0's pointer, or File 3's `seal_marker` entry when File 0
/// gives none. With File 0 unread a sealed tape is read as sealed, as with
/// File 0 readable, not called unsealed.
#[test]
fn with_file_0_unread_and_no_end_of_data_the_seal_is_found_by_the_front_index() {
    let t = two();
    let no_eod = [("FAKE_MT_NO_EOD", "1")];
    let good = Heir::of(t).run_with(&["--info"], &no_eod);
    assert!(
        good.stdout.contains("the tape is complete"),
        "{}",
        good.all()
    );
    let h = Heir::of(t);
    fail_read(&h, 0);
    let o = h.run_with(&["--info"], &no_eod);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("the tape is complete, every planned file is on it")
            && !o.all().contains("no seal marker found"),
        "{}",
        o.all()
    );
    let o = h.run_with(&["--verify"], &no_eod);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(
        o.stdout.contains(&format!(
            "PASS  {:4}  seal_marker          full seal",
            t.files.len() - 1
        )) && !o.stdout.contains("there is no seal marker"),
        "{all}"
    );
    assert!(o.stdout.contains("VERIFY FAILED: 1 file(s)"), "{all}");
    // The read there is the seal's own capped read, by the map's position.
    assert!(
        counted_reads(&h).contains(&(t.files.len() - 1, 128)),
        "{all}"
    );
}

/// F10 of the read of #611's fixes: two messages say only what is true in
/// the state they are printed in. The warning about File 0 is printed before
/// the seal marker is read, so it does not say the seal decides, only that it
/// does if it reads. And where File 0 gives nothing but the front index and
/// the seal marker DO give bytes that are no map, the stop does not say
/// nothing can be read, nor ask whether a cartridge is loaded.
#[test]
fn the_words_for_a_tape_with_no_file_0_say_only_what_is_true() {
    let t = two();
    let last = t.files.len() - 1;
    let unread = Heir::of(t);
    fail_read(&unread, 0);
    fail_read(&unread, last);
    let garbage = Heir::of(t);
    garbage.replace(0, &heir::noise(4096, 7));
    fail_read(&garbage, last);
    for (name, h) in [("File 0 unread", &unread), ("File 0 garbage", &garbage)] {
        let o = h.run(&["--info"]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert!(
            o.stderr.contains(
                "this is read as a Layout 3 tape, and if a seal marker reads, its own claims decide."
            ) || o.stderr.contains(
                "Going on as a Layout 3 tape; if a seal marker reads, its own claims decide."
            ),
            "{name}: {}",
            o.stderr
        );
        assert!(
            !o.stderr.contains("the seal marker's own claims decide"),
            "{name}: {}",
            o.stderr
        );
    }

    let no_map = Heir::of(t);
    fail_read(&no_map, 0);
    no_map.replace(3, &heir::noise(4096, 11));
    no_map.replace(last, &heir::noise(4096, 12));
    let o = no_map.run(&["--info"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(
            "FATAL: File 0 gives nothing this script can use, and what the front index and the seal marker give is no map of the tape"
        ) && o.stderr.contains("or this is not a tapectl tape")
            && !o.stderr.contains("nothing can be read")
            && !o.stderr.contains("is a cartridge loaded"),
        "{}",
        o.stderr
    );
}

/// The cartridge `FOREIGN` on the shelf: a first file of 64 MiB, a third of
/// 64 MiB, the rest short text; nothing of tapectl's.
fn shelve_foreign_with_a_long_file_0(h: &Heir) {
    h.shelve(
        "FOREIGN",
        &[
            heir::noise(64 * MIB, 9),
            heir::text(2000, 1),
            heir::text(2000, 2),
            heir::noise(64 * MIB, 3),
            heir::text(2000, 4),
        ],
    );
}

/// F1 in the probe's own read of File 0: a cartridge offered at the prompt
/// whose first file is 64 MiB is read no further than 16 MiB and one block.
/// A foreign one is refused as no tapectl volume, its first file named as
/// longer than a File 0 can be; one whose front index and seal marker are
/// sound is taken by them, as one whose File 0 does not read is. And after
/// `done`, the probe of the cartridge in the drive reads no further either.
#[test]
fn a_cartridge_whose_first_file_is_64_mib_is_read_no_further_than_16_mib() {
    let t = span2();
    let second = t[1].label.as_str();
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want_dest = base.dest("out");
    let o = restore_span(&base, &want_dest, &[second]);
    assert_eq!(o.code, 0, "{}", o.all());

    let h = Heir::of_series(&[&t[0], &t[1]]);
    shelve_foreign_with_a_long_file_0(&h);
    h.copy_cart(second, "LONG0");
    std::fs::write(h.cart_file("LONG0", 0), heir::noise(64 * MIB, 9)).unwrap();
    let dest = h.dest("out");
    let o = restore_span(&h, &dest, &["FOREIGN", "LONG0"]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert_eq!(all.matches(heir::PROMPT).count(), 2, "{all}");
    let long_words = "its first file is longer than 16 MiB, more than a tapectl File 0 can be";
    assert!(
        all.contains(&format!(
            "NOTE: this cartridge is not a tapectl volume: {long_words}"
        )) && all.contains(&format!("WARNING: this cartridge: {long_words}")),
        "{all}"
    );
    assert_eq!(heir::tree(&dest), heir::tree(&want_dest), "{all}");
    every_read_of_file_is_capped(&h, 0, "the prompt");
    every_read_of_file_is_capped(&h, 3, "the prompt");

    // `done` with the foreign cartridge in the drive.
    let h = Heir::of_series(&[&t[0], &t[1]]);
    shelve_foreign_with_a_long_file_0(&h);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| {
            assert_eq!(k, 1, "asked {k} times");
            h.load("FOREIGN");
            Some("done".into())
        },
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        h.reads_by_cartridge().last().unwrap().contains(&3),
        "the probe after done read the cartridge: {:?}",
        h.ops()
    );
    every_read_of_file_is_capped(&h, 0, "after done");
    every_read_of_file_is_capped(&h, 3, "after done");
}

// ---- heir2-C2 (ADR-0012 item 324): a cartridge still loading ----

const SETBLK: &str = "mt setblk 524288";
const REFUSED: &str = "mt-st itself refused, so the device is the problem";

/// The ops after the last `swap` line (the cartridge loaded at the prompt),
/// up to `end` ops of the whole log.
fn ops_after_swap(h: &Heir, end: usize) -> Vec<String> {
    let ops = h.ops();
    let ops = &ops[..end.min(ops.len())];
    let at = ops
        .iter()
        .rposition(|l| l == "swap")
        .expect("a cartridge was loaded");
    ops[at + 1..].to_vec()
}

/// heir2-C2: a `setblk` given while the cartridge loads answers "No medium
/// found" (measured on home2's HP LTO-6, docs/runs/2026-11-29-heir2-c2-load.md).
/// At the start of a run the drive is given the load (one `rewind`, which
/// waits for it) and the `setblk` is asked once more: the restore completes
/// with the truth, the tree of a run on a ready drive.
#[test]
fn a_cartridge_still_loading_at_the_start_is_waited_for() {
    let t = two();
    let base = Heir::of(t);
    let want = base.dest("out");
    let ke = key(&base, Who::Escrow);
    let o = base.run(&["--restore", "--key", &ke, "--all", "--to", dstr(&want)]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    let h = Heir::of(t);
    h.loading(1);
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ke, "--all", "--to", dstr(&dest)]);
    let all = o.all();
    assert_eq!(o.code, 0, "{all}");
    assert!(o.stdout.contains("RESTORE COMPLETE: 2 unit(s)"), "{all}");
    assert!(!all.contains("FATAL"), "{all}");
    assert_eq!(heir::tree(&dest), heir::tree(&want), "{all}");
    assert_eq!(
        h.ops()[..3],
        [SETBLK, "mt rewind", SETBLK],
        "setblk, the rewind that waits for the load, setblk: {:?}",
        h.ops()
    );
}

/// heir2-C2 at the prompt: the cartridge loaded and ENTER pressed at once,
/// its first `setblk` answered "No medium found": the probe gives the drive
/// the load (one `rewind`) and asks again, and the cartridge is taken at the
/// first ENTER. The unit completes as on a ready drive.
#[test]
fn a_cartridge_still_loading_at_the_prompt_is_taken_at_the_first_enter() {
    let t = span2();
    let second = t[1].label.as_str();
    let base = Heir::of_series(&[&t[0], &t[1]]);
    let want = base.dest("out");
    let o = restore_span(&base, &want, &[second]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    let h = Heir::of_series(&[&t[0], &t[1]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| {
            if k == 1 {
                h.load(second);
                h.loading(1);
                Some(String::new())
            } else {
                Some("done".into())
            }
        },
    );
    let all = o.all();
    assert_eq!(all.matches(heir::PROMPT).count(), 1, "taken at once: {all}");
    assert_eq!(o.code, 0, "{all}");
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{all}");
    assert!(
        all.contains(&format!("This cartridge identifies as: {second}")),
        "{all}"
    );
    assert_eq!(heir::tree(&dest), heir::tree(&want), "{all}");
    let after = ops_after_swap(&h, usize::MAX);
    assert_eq!(
        after[..3],
        [SETBLK, "mt rewind", SETBLK],
        "the probe: setblk, the rewind that waits, setblk: {after:?}"
    );
}

/// The controls of heir2-C2's wait. An empty drive (every `mt` answers "No
/// medium found") ends the run with today's FATAL, after one `rewind` tried
/// and one `setblk` more; a `setblk` refused for another reason dies at once,
/// with no rewind; a ready drive's calls are exactly today's (the sequence of
/// a `--info` run, the script's before the wait).
#[test]
fn an_empty_drive_or_another_refusal_ends_as_before_and_a_ready_drive_is_unchanged() {
    let t = two();
    // A ready drive: today's calls, exactly.
    let h = Heir::of(t);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(h.ops(), READY_INFO_OPS, "{}", o.all());
    // An empty drive.
    let h = Heir::of(t);
    h.no_medium(true);
    let o = h.run(&["--info"]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(
        o.stderr
            .contains("FATAL: cannot set the block size on /dev/nst0: /dev/nst0: No medium found")
            && o.stderr.contains(REFUSED)
            && o.stderr
                .contains("is /dev/nst0 a tape drive with a cartridge loaded?"),
        "{all}"
    );
    assert_eq!(
        h.ops(),
        [SETBLK, "mt rewind", SETBLK],
        "one rewind tried, then the refusal: {all}"
    );
    // Another refusal: no rewind.
    let h = Heir::of(t);
    let o = h.run_with(&["--info"], &[("FAKE_MT_SETBLK_FAILS", "1")]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(
        o.stderr.contains("FATAL: cannot set the block size on /dev/nst0: mt: /dev/nst0: setblk failed: No such device")
            && o.stderr.contains(REFUSED),
        "{all}"
    );
    assert_eq!(h.ops(), [SETBLK], "no rewind: {all}");
    // Loading, then refused for another reason: the refusal quotes the last
    // answer, not the first.
    let h = Heir::of(t);
    h.loading(1);
    let o = h.run_with(&["--info"], &[("FAKE_MT_SETBLK_FAILS", "1")]);
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(
        o.stderr.contains(
            "FATAL: cannot set the block size on /dev/nst0: mt: /dev/nst0: setblk failed: No such device"
        ) && o.stderr.contains(REFUSED),
        "{all}"
    );
    assert_eq!(h.ops(), [SETBLK, "mt rewind", SETBLK], "{all}");
}

/// The calls of `--info` on `two()` in a ready drive, as the script made them
/// before the wait for a loading cartridge.
const READY_INFO_OPS: &[&str] = &[
    "mt setblk 524288",
    "mt rewind",
    "dd 0",
    "mt status",
    "mt fsf 2",
    "dd 3",
    "mt eod",
    "mt bsfm 2",
    "dd 19",
];

/// The control at the prompt: a cartridge loaded into a drive that answers
/// "No medium found" to every call is refused as before (the probe's NOTE,
/// the prompt asks again), after one `rewind` tried; nothing is taken from
/// it, and `done` goes on without it. A ready cartridge's probe makes today's
/// calls.
#[test]
fn an_empty_drive_at_the_prompt_is_refused_as_before_after_one_rewind() {
    let t = span2();
    let second = t[1].label.as_str();
    let h = Heir::of_series(&[&t[0], &t[1]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let mut at_second = 0;
    let o = h.run_prompted(
        &["--restore", "--key", &ka, "--all", "--to", dstr(&dest)],
        |k, _| match k {
            1 => {
                h.load(second);
                h.no_medium(true);
                Some(String::new())
            }
            2 => {
                at_second = h.ops().len();
                Some("done".into())
            }
            _ => Some("quit".into()),
        },
    );
    let all = o.all();
    assert_eq!(all.matches(heir::PROMPT).count(), 2, "{all}");
    assert_eq!(o.code, 1, "{all}");
    assert!(
        all.contains("NOTE: cannot set the block size on /dev/nst0: /dev/nst0: No medium found")
            && all.contains(REFUSED),
        "the probe's NOTE: {all}"
    );
    assert!(!all.contains("This cartridge identifies as"), "{all}");
    assert_eq!(
        ops_after_swap(&h, at_second),
        [SETBLK, "mt rewind", SETBLK],
        "one rewind tried at the prompt: {all}"
    );
    // A ready cartridge at the prompt: today's probe.
    let h = Heir::of_series(&[&t[0], &t[1]]);
    let dest = h.dest("out");
    let o = restore_span(&h, &dest, &[second]);
    assert_eq!(o.code, 0, "{}", o.all());
    let after = ops_after_swap(&h, usize::MAX);
    assert_eq!(after[..2], [SETBLK, "mt rewind"], "{after:?}");
    assert_eq!(
        after.iter().filter(|l| l.as_str() == SETBLK).count(),
        1,
        "{after:?}"
    );
}

// ---- #611's older faults (ADR-0012 item 324): a lost append in the feed ----

/// #611 (ADR-0012 items 313, 324): `feed_from` lists each slice it leaves out
/// in `bad.slices` (and one not on the cartridge in `absent.slices`) by an
/// append, and its caller lets it end non-zero (`|| true`, so `set -e` is off
/// in it): a failed append was lost silently. Under `--no-file-check`
/// nothing else lists the members of a slice whose row was lost, and a lost
/// row of `absent.slices` drops the words that say which tapes hold the
/// rest. The run starts on the first tape of two and the heir answers `done`
/// at the prompt; at the prompt, the list is made readable but not writable.
/// Each ends the run with the work directory's FATAL naming the list.
#[test]
fn a_lost_append_to_the_slices_left_out_ends_the_run() {
    let t = span2();
    let run = |h: &Heir, dest: &std::path::Path, name: Option<&str>| {
        let ka = key(h, Who::TenantA);
        h.run_prompted(
            &[
                "--restore",
                "--key",
                &ka,
                "--all",
                "--no-file-check",
                "--to",
                dstr(dest),
            ],
            |k, _| {
                assert_eq!(k, 1, "asked {k} times");
                if let Some(name) = name {
                    let w = std::fs::read_dir(dest)
                        .unwrap()
                        .map(|e| e.unwrap().path())
                        .find(|p| {
                            p.file_name()
                                .unwrap()
                                .to_string_lossy()
                                .starts_with(".tapectl-work.")
                        })
                        .expect("the work directory");
                    let l = w.join(name);
                    assert!(l.is_file(), "{name} is not there");
                    std::fs::set_permissions(
                        &l,
                        std::os::unix::fs::PermissionsExt::from_mode(0o444),
                    )
                    .unwrap();
                    assert!(
                        std::fs::OpenOptions::new().append(true).open(&l).is_err(),
                        "{name}: the permission change did not bite (uid 0?): this test cannot run here"
                    );
                }
                Some("done".into())
            },
        )
    };
    let h = Heir::of_series(&[&t[0], &t[1]]);
    let dest = h.dest("out");
    let o = run(&h, &dest, None);
    let all = o.all();
    assert_eq!(o.code, 1, "control: {all}");
    assert!(
        all.contains("NOT ON THIS CARTRIDGE: slices"),
        "control: {all}"
    );
    assert!(!damaged_list(&dest).is_empty(), "control: {all}");
    for (name, words) in [
        (
            "bad.slices",
            "FATAL: could not add to the list of the slices left out: ",
        ),
        (
            "absent.slices",
            "FATAL: could not add to the list of the slices not on this cartridge: ",
        ),
    ] {
        let h = Heir::of_series(&[&t[0], &t[1]]);
        let dest = h.dest("out");
        let o = run(&h, &dest, Some(name));
        let all = o.all();
        assert_eq!(o.code, 1, "{name}: {all}");
        let fatal = all
            .lines()
            .find(|l| l.starts_with("FATAL"))
            .unwrap_or_default();
        assert!(
            fatal.starts_with(words)
                && fatal.ends_with(&format!("/{name}"))
                && all.contains("cannot take it"),
            "{name}: {all}"
        );
        assert!(!all.contains("RESTORE "), "{name}: {all}");
        assert!(
            !dest.join(".tapectl-damaged-files.txt").exists(),
            "{name}: a damaged-file list"
        );
    }
}

// ---- review 15, ADR-0012 item 365 (Q11): the heir's faults that are not the tape's ----

/// Two tenants' units, each root recorded read-only (0555), as a copied CD or
/// a `chmod -R a-w` tree is (review 15 B10-1).
fn sealed_root() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.root_mode = 0o555;
        Tape::build(&shape)
    })
}

/// [`sealed_root`] with the links GNU tar makes only as it ends.
fn sealed_root_late_links() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.root_mode = 0o555;
        shape.late_links = true;
        Tape::build(&shape)
    })
}

fn running_as_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
        .unwrap_or(false)
}

/// Gives a tree back owner write when it goes, so its temporary directory can
/// be removed whatever a run left its folders at.
struct Writable(std::path::PathBuf);

impl Drop for Writable {
    fn drop(&mut self) {
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.0)
            .status();
    }
}

/// The tape positions of the three slices of unit B's long member (150 kB
/// over 64 kB slices), found by `--list`'s slice column.
fn large_run(t: &Tape, h: &Heir, key_file: &str) -> Vec<usize> {
    let o = h.run(&["--list", "--key", key_file, "--unit", heir::UNIT_B]);
    let first: usize = o
        .stdout
        .lines()
        .find(|l| l.contains(&format!("{}-large.bin", heir::UNIT_B)))
        .map(|l| l.split_whitespace().nth(1).unwrap().parse().unwrap())
        .unwrap_or_else(|| panic!("{}", o.all()));
    let positions = t.slice_positions();
    let a = t
        .units
        .iter()
        .find(|u| u.name == heir::UNIT_A)
        .unwrap()
        .slices;
    (0..3).map(|i| positions[a] + first - 1 + i).collect()
}

/// Review 15 B10-1: as a user who is not root, a unit root recorded 0555 is
/// sealed by tar at the end of each run. The run after a long member's cut
/// still makes the files after it, the partial file is removed as the NOTE
/// says, the damaged-file list is written, and the root ends at its recorded
/// mode.
#[test]
fn a_root_recorded_read_only_does_not_stop_the_run_after_a_cut() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let t = sealed_root();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let run = large_run(t, &h, &kb);
    h.flip(run[1], 4000);
    let dest = h.dest("sealed");
    let _w = Writable(dest.clone());
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let large = format!("{}-large.bin", heir::UNIT_B);
    assert!(
        o.stderr.contains("its partial file was removed"),
        "{}",
        o.stderr
    );
    assert!(!dest.join(&large).exists(), "the partial file was removed");
    let got = heir::tree(&dest);
    for name in ["notes.txt", "inner/mid-7.dat"] {
        let (_, bytes) = unit_files(t, heir::UNIT_B)
            .iter()
            .find(|(p, _)| p == name)
            .unwrap();
        assert_eq!(
            got.get(name),
            Some(bytes),
            "{name} after the cut: {}",
            o.all()
        );
    }
    assert_eq!(damaged_list(&dest), [large], "{}", o.all());
    assert_eq!(
        std::fs::metadata(&dest).unwrap().permissions().mode() & 0o7777,
        0o555,
        "the root ends at its recorded mode"
    );
}

/// Review 15 B10-2: a run killed outright leaves its work directory, with the
/// decrypted envelopes, in --to. The next run removes it (its process is
/// gone), says so, and does not count it as something in --to; a work
/// directory whose run is still going is left alone.
#[test]
fn a_killed_runs_work_directory_is_removed_by_the_next_run() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("killed");
    let dead = dest.join(".tapectl-work.AbCdEf");
    std::fs::create_dir_all(dead.join("env.4")).unwrap();
    std::fs::write(dead.join("env.4/MANIFEST.toml"), "decrypted\n").unwrap();
    // A process id no process has (above the kernel's limit).
    std::fs::write(dead.join(".pid"), "99999999\n").unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!dead.exists(), "the dead run's work directory: {}", o.all());
    assert!(
        o.stderr.contains("the work directory of an earlier run"),
        "{}",
        o.stderr
    );

    // One whose run is alive (this test's own process) stays.
    let dest = h.dest("alive");
    let live = dest.join(".tapectl-work.LiVeOn");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(live.join(".pid"), format!("{}\n", std::process::id())).unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(live.exists(), "a live run's work directory is left alone");
}

/// Review 15 B10-3: an age that cannot run on this computer (a build for
/// another machine) is named as that, never as DAMAGED envelopes.
#[test]
fn an_age_that_cannot_run_is_not_called_damage() {
    let t = two();
    let h = Heir::of(t);
    h.put_tool(
        "age",
        "\u{7f}ELF\u{2}\u{1}\u{1}\u{0}\u{0}\u{0}not a program\n",
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("cannot run on this computer"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("DAMAGED"), "{}", o.stderr);
}

/// Review 15 B10-4: the script's umask 077 keeps its decrypted work files
/// private; the folders it makes in the destination get the caller's umask.
#[test]
fn the_destination_folders_the_script_makes_follow_the_callers_umask() {
    use std::os::unix::fs::PermissionsExt;
    // The script inherits this process's umask (the harness gives it no
    // other); it is not 077, or the test would prove nothing.
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let umask = status
        .lines()
        .find_map(|l| l.strip_prefix("Umask:"))
        .map(|v| u32::from_str_radix(v.trim(), 8).unwrap())
        .unwrap();
    assert_ne!(
        umask & 0o077,
        0o077,
        "this test needs a umask that is not 077"
    );
    let t = two();
    let h = Heir::of(t);
    // `made` is a folder the script makes on the way; `new`, the unit's own
    // folder (one unit opens), takes the unit root's recorded mode.
    let made = h.dest("parent").join("made");
    let to = made.join("new");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--all",
        "--to",
        dstr(&to),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(
        std::fs::metadata(&made).unwrap().permissions().mode() & 0o777,
        0o777 & !umask,
        "a folder of --to's path, made by the script"
    );
    assert_eq!(
        std::fs::metadata(&to).unwrap().permissions().mode() & 0o7777,
        heir::ROOT_MODE,
        "the unit's root keeps its recorded mode"
    );
}

fn compressed(alg: &'static str) -> &'static Tape {
    static XZ: OnceLock<Tape> = OnceLock::new();
    static ZSTD: OnceLock<Tape> = OnceLock::new();
    let cell = match alg {
        "xz" => &XZ,
        "zstd" => &ZSTD,
        other => panic!("no such algorithm: {other}"),
    };
    cell.get_or_init(|| Tape::build(&Shape::one(alg)))
}

/// Review 15 B10-5: XZ_DEFAULTS and XZ_OPT (a site's memory limit) are not
/// let into the script's xz.
#[test]
fn xz_defaults_do_not_reach_the_decompressor() {
    let t = compressed("xz");
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run_with(
        &[
            "--restore",
            "--key",
            &key(&h, Who::TenantA),
            "--to",
            dstr(&dest),
        ],
        &[
            ("XZ_DEFAULTS", "--memlimit-decompress=1KiB"),
            ("XZ_OPT", "--memlimit-decompress=1KiB"),
        ],
    );
    assert_eq!(o.code, 0, "{}", o.all());
}

/// Review 15 B10-5: a decompressor that fails on this computer is named as
/// that, with its words, never as the slice's damage or age's.
#[test]
fn a_decompressor_that_fails_here_is_not_called_damage() {
    let t = compressed("zstd");
    let h = Heir::of(t);
    h.put_tool(
        "zstd",
        "#!/bin/sh\necho 'zstd: error while loading shared libraries: libzstd.so.1' >&2\nexit 127\n",
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.all()
            .contains("the decompressor (zstd) failed on this computer")
            && o.all().contains("libzstd.so.1")
            && o.all().contains("another copy will not help"),
        "{}",
        o.all()
    );
    assert!(!o.all().contains("age could not decrypt"), "{}", o.all());
    // The closing verdict too: never "restore them from another copy".
    let verdict = o
        .stdout
        .lines()
        .find(|l| l.starts_with("RESTORE INCOMPLETE"))
        .unwrap_or_else(|| panic!("{}", o.all()));
    assert!(
        verdict.contains("the decompressor (zstd) failed on this computer")
            && !verdict.contains("restore them from another copy"),
        "{verdict}"
    );
}

/// Review 15 UX4-3: "Permission denied" on the device is the user's access,
/// named as the group `tape`, never "the device is the problem".
#[test]
fn permission_denied_on_the_device_names_the_tape_group() {
    let t = two();
    let h = Heir::of(t);
    h.put_tool(
        "mt",
        "#!/bin/sh\ncase \"$*\" in *--version*) echo 'mt-st v. 1.7'; exit 0 ;; esac\necho '/dev/nst0: Permission denied' >&2\nexit 1\n",
    );
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("group") && o.stderr.contains("usermod -aG tape"),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains("sudo env PATH="), "{}", o.stderr);
    assert!(
        !o.stderr.contains("the device is the problem"),
        "{}",
        o.stderr
    );
}

/// Review 15 UX4-4: under sudo, PATH is the system's: the age refusal and the
/// missing-tool refusal say how to keep the caller's.
#[test]
fn under_sudo_the_age_refusals_say_how_to_keep_path() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::heir_age_binary();
    h.put_tool(
        "age",
        &format!(
            "#!/bin/bash\nif [ \"${{1:-}}\" = --version ]; then echo 1.2.1; exit 0; fi\nexec {} \"$@\"\n",
            real.display()
        ),
    );
    let dest = h.dest("out");
    let args = [
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ];
    let o = h.run_with(&args, &[("SUDO_USER", "heir")]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stderr.contains("sudo env PATH=\"$PATH\""), "{}", o.stderr);
    assert_sudo_runs_bash(&o.stderr);
    // Without sudo, no word of it.
    let o = h.run(&args);
    assert!(!o.stderr.contains("sudo env PATH"), "{}", o.stderr);
    h.remove_tool("age");
    let o = h.run_with(&args, &[("SUDO_USER", "heir")]);
    assert!(
        o.stderr.contains("missing required tool(s): age")
            && o.stderr.contains("sudo env PATH=\"$PATH\""),
        "{}",
        o.stderr
    );
}

/// Review 15 UX4-5: a rewinding device (/dev/stN) undoes every positioning;
/// it is refused before the tape is touched, naming /dev/nstN.
#[test]
fn a_rewinding_device_is_refused_by_name() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run_with(&["--info"], &[("TAPE_DEVICE", "/dev/st0")]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("REWINDING")
            && o.stderr.contains("/dev/nst0")
            && o.stderr.contains("-nst"),
        "{}",
        o.stderr
    );
    assert!(
        h.ops().is_empty(),
        "nothing was asked of the drive: {:?}",
        h.ops()
    );
}

/// Review 15 UX4-10: "no envelope opens" says what to try next.
#[test]
fn no_envelope_opens_says_what_to_try() {
    use age::secrecy::ExposeSecret;
    let t = two();
    let h = Heir::of(t);
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other.key");
    std::fs::write(
        &other,
        format!(
            "{}\n",
            age::pq::Identity::generate().to_string().expose_secret()
        ),
    )
    .unwrap();
    let o = h.run(&["--find-envelope", "--key", dstr(&other)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("opens with the key given")
            && o.stderr.contains("Which file is your key")
            && o.stderr.contains("--key may be given more than once"),
        "{}",
        o.stderr
    );
}

// ---- review 15 r24-delta: the heir fixes (ADR-0012 item 365) ----

fn two_zstd() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.compression = "zstd";
        Tape::build(&shape)
    })
}

/// A zstd that is the host's for its first `pass` runs and then fails as a
/// zstd missing its library does.
fn zstd_failing_after(h: &Heir, pass: usize) {
    let real = heir::host_tool("zstd").expect("zstd is needed");
    let count = h.root.path().join("zstd.count");
    h.put_tool(
        "zstd",
        &format!(
            "#!/bin/sh\nn=0\n[ -f '{c}' ] && read n <'{c}'\necho $((n + 1)) >'{c}'\n\
             if [ \"$n\" -lt {pass} ]; then exec '{r}' \"$@\"; fi\n\
             echo 'zstd: error while loading shared libraries: libzstd.so.1' >&2\nexit 127\n",
            c = count.display(),
            r = real.display(),
        ),
    );
}

/// Run a command RESTORE.sh printed as an heir pastes it, in the folder the
/// script is in: the line exactly as printed, read by a shell, with `KEY` the
/// key file and nothing else changed or added (r27-delta heir-verdict-3: a
/// helper that put `bash` in front hid that the script did not).
fn run_printed(h: &Heir, line: &str, key: &str) -> heir::Out {
    std::fs::create_dir_all(h.root.path().join("tmp")).unwrap();
    let line = line
        .trim()
        .replacen(" --key KEY", &format!(" --key {key}"), 1);
    let o = std::process::Command::new("timeout")
        .args(["240", "bash", "-c", &line])
        .current_dir(h.root.path())
        .env_clear()
        .env("PATH", h.bin())
        .env("HOME", h.root.path())
        .env("TMPDIR", h.root.path().join("tmp"))
        .env("FAKE_TAPE", h.root.path().join("state"))
        .env("FAKE_FILES", h.root.path().join("files"))
        .env("TAPE_DEVICE", "/dev/nst0")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    heir::Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

/// r24-delta heir-sh-1: a restore of several units (`--all`) whose second
/// unit's decompressor fails here. The verdict names that decompressor (not
/// the last unit's, nor an empty one), counts that unit's paths, and gives
/// the command that goes on with that unit alone: with a working zstd, that
/// command completes (the same command again is refused at the unit that
/// restored clean).
#[test]
fn a_decompressor_verdict_in_a_restore_of_several_names_the_unit_and_its_way_on() {
    let t = two_zstd();
    let h = Heir::of(t);
    let a_slices = t
        .units
        .iter()
        .find(|u| u.name == heir::UNIT_A)
        .unwrap()
        .slices;
    zstd_failing_after(&h, a_slices);
    let ko = key(&h, Who::Operator);
    let dest = h.dest("several");
    let o = h.run(&["--restore", "--key", &ko, "--all", "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let lines: Vec<&str> = o.stdout.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with("RESTORE INCOMPLETE"))
        .unwrap_or_else(|| panic!("{}", o.all()));
    let verdict = lines[at];
    let b_paths = damaged_list(&dest.join(heir::UNIT_B)).len();
    assert!(b_paths > 0, "{}", o.all());
    assert!(
        verdict.starts_with(&format!(
            "RESTORE INCOMPLETE: {b_paths} path(s) of unit(s) {}",
            heir::UNIT_B
        )) && verdict.contains("the decompressor (zstd) failed on this computer")
            && !verdict.contains("()")
            && !verdict.contains("run the same command again"),
        "{verdict}"
    );
    let command = lines[at + 1..]
        .iter()
        .find(|l| l.contains("--restore --key KEY"))
        .unwrap_or_else(|| panic!("no command after the verdict: {}", o.stdout));
    assert!(
        command.contains(&format!("--unit {}", heir::UNIT_B))
            && !command.contains(&format!("--unit {}", heir::UNIT_A))
            && !command.contains("--overwrite"),
        "{command}"
    );
    // The command it printed, with a zstd that works.
    h.link_tool("zstd", &heir::host_tool("zstd").unwrap());
    let o = run_printed(&h, command, &ko);
    assert_eq!(o.code, 0, "the printed command: {}", o.all());
    assert!(
        !dest
            .join(heir::UNIT_B)
            .join(".tapectl-damaged-files.txt")
            .exists(),
        "{}",
        o.all()
    );
}

/// r24-delta heir-sh-1 (c): a run in which one unit's slice fails age's
/// check and another unit's decompressor fails here gives each its own
/// verdict: the tape's fault for the first, "another copy will not help" only
/// for the paths the decompressor left out.
#[test]
fn a_decompressor_verdict_counts_only_its_own_paths() {
    let t = two_zstd();
    let h = Heir::of(t);
    let a_slices = t
        .units
        .iter()
        .find(|u| u.name == heir::UNIT_A)
        .unwrap()
        .slices;
    let first_a = t.slice_positions()[0];
    h.flip(first_a, t.size_of(first_a) - 40);
    zstd_failing_after(&h, a_slices);
    let ko = key(&h, Who::Operator);
    let dest = h.dest("mixed");
    let o = h.run(&["--restore", "--key", &ko, "--all", "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let a_paths = damaged_list(&dest.join(heir::UNIT_A)).len();
    let b_paths = damaged_list(&dest.join(heir::UNIT_B)).len();
    assert!(a_paths > 0 && b_paths > 0, "{}", o.all());
    let verdicts: Vec<&str> = o
        .stdout
        .lines()
        .filter(|l| l.starts_with("RESTORE INCOMPLETE"))
        .collect();
    assert!(
        verdicts.iter().any(|v| v.starts_with(&format!(
            "RESTORE INCOMPLETE: {b_paths} path(s) of unit(s) {} are left out because the decompressor (zstd)",
            heir::UNIT_B
        ))),
        "{verdicts:#?}"
    );
    assert!(
        verdicts.iter().any(|v| v.starts_with(&format!(
            "RESTORE INCOMPLETE: {a_paths} other path(s) are damaged or left out; restore them from another copy"
        ))),
        "{verdicts:#?}"
    );
}

/// The UX4-3 text: the user's access, never the tape. Its sudo line runs the
/// script with `bash`, so it works when the script was started as `bash
/// RESTORE.sh` (r25-delta heir-res-2).
fn assert_tape_group_text(o: &heir::Out) {
    assert!(
        o.stderr.contains("group")
            && o.stderr.contains("usermod -aG tape")
            && o.stderr.contains("sudo env PATH="),
        "{}",
        o.stderr
    );
    assert_sudo_runs_bash(&o.stderr);
    assert!(
        !o.stderr.contains("both ends of the tape are damaged")
            && !o.stderr.contains("the device is the problem"),
        "{}",
        o.stderr
    );
}

/// r24-delta heir-sh-2: with GNU cpio's mt (which refuses setblk before it
/// opens the device), a device this user may not read is still named as the
/// user's access, before any mt call.
#[test]
fn a_device_this_user_cannot_read_names_the_tape_group_whatever_mt_is() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        eprintln!("SKIPPED: root reads any device; this needs a user who is not root");
        return;
    }
    let t = two();
    let h = Heir::of(t);
    let device = h.root.path().join("nst-noaccess");
    std::fs::write(&device, b"").unwrap();
    std::fs::set_permissions(&device, std::fs::Permissions::from_mode(0o000)).unwrap();
    h.put_tool(
        "mt",
        "#!/bin/sh\ncase \"$*\" in *--version*) echo 'mt (GNU cpio) 2.15'; exit 0 ;; esac\n\
         case \"$*\" in *setblk*) echo \"mt: invalid argument 'setblk' for 'operation'\" >&2; exit 2 ;; esac\n\
         echo \"mt: $2: Permission denied\" >&2\nexit 2\n",
    );
    let o = h.run_with(&["--info"], &[("TAPE_DEVICE", dstr(&device))]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert_tape_group_text(&o);
    assert!(
        o.stderr.contains("cannot open") || o.stderr.contains("cannot read"),
        "{}",
        o.stderr
    );
}

/// A work directory a killed run left: a process id no process has.
fn dead_work_dir(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let dead = dir.join(name);
    std::fs::create_dir_all(dead.join("env.4")).unwrap();
    std::fs::write(dead.join("env.4/MANIFEST.toml"), "decrypted\n").unwrap();
    std::fs::write(dead.join(".pid"), "99999999\n").unwrap();
    dead
}

/// r24-delta heir-sh-3: a killed run's work directory in --to is swept by a
/// `--path` run too (and a repair), not only by a whole-unit restore; and one
/// in a `--work DIR` is swept as well.
#[test]
fn a_killed_runs_work_directory_is_swept_by_a_path_run_and_from_a_work_dir() {
    let t = two();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("path-run");
    let dead = dead_work_dir(&dest, ".tapectl-work.PaThRn");
    let path = &unit_files(t, heir::UNIT_A)[0].0;
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--unit",
        heir::UNIT_A,
        "--path",
        path,
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        !dead.exists(),
        "--path left the dead work directory: {}",
        o.all()
    );
    assert!(
        o.stderr.contains("the work directory of an earlier run"),
        "{}",
        o.stderr
    );

    let dest = h.dest("work-arg");
    let work = h.dest("wk");
    let dead = dead_work_dir(&work, ".tapectl-work.WoRkDr");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dstr(&dest),
        "--work",
        dstr(&work),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!dead.exists(), "--work's dead work directory: {}", o.all());
}

/// r24-delta heir-sh-6: a work directory whose run cannot be told (no .pid,
/// or one this user cannot read) is never removed: the run says it is there
/// and how to remove it once no run is using it.
#[test]
fn a_work_directory_with_no_pid_is_left_and_said() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("no-pid");
    let unknown = dest.join(".tapectl-work.NoPiD1");
    std::fs::create_dir_all(unknown.join("env.4")).unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        unknown.exists(),
        "a work directory with no .pid was removed: {}",
        o.all()
    );
    assert!(
        o.stderr.contains(".tapectl-work.NoPiD1") && o.stderr.contains("rm -rf"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("was killed"), "{}", o.stderr);
}

/// r24-delta heir-sh-4: --to a symbolic link to a directory. A unit root
/// recorded read-only is opened through the link after a cut (the partial
/// file is removed, the files after it are made), the real directory ends at
/// exactly its recorded mode, and a second run finds the damaged-file list
/// through the link and continues from it.
#[test]
fn a_symlinked_to_is_unsealed_and_its_list_is_found() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let t = sealed_root();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let run = large_run(t, &h, &kb);
    h.flip(run[1], 4000);
    let real = h.dest("real-dest");
    let _w = Writable(real.clone());
    let link = h.root.path().join("linked-dest");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&link)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let large = format!("{}-large.bin", heir::UNIT_B);
    assert!(
        o.stderr.contains("its partial file was removed"),
        "{}",
        o.stderr
    );
    assert!(!real.join(&large).exists(), "the partial file was removed");
    let got = heir::tree(&real);
    for name in ["notes.txt", "inner/mid-7.dat"] {
        let (_, bytes) = unit_files(t, heir::UNIT_B)
            .iter()
            .find(|(p, _)| p == name)
            .unwrap();
        assert_eq!(got.get(name), Some(bytes), "{name}: {}", o.all());
    }
    assert_eq!(damaged_list(&real), [large], "{}", o.all());
    assert_eq!(
        std::fs::metadata(&real).unwrap().permissions().mode() & 0o7777,
        0o555,
        "the real root ends at its recorded mode"
    );
    // The same command again finds the list through the link. (Its work
    // directory goes elsewhere: the root, sealed at its recorded 0555, takes
    // none.)
    let work = h.dest("wk-again");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dstr(&link),
        "--work",
        dstr(&work),
    ]);
    assert!(
        !o.stderr.contains("no damaged-file list"),
        "the list behind the link was not found: {}",
        o.all()
    );
    assert!(
        o.stderr
            .contains("holds the damaged-file list of an earlier run"),
        "{}",
        o.all()
    );
}

/// r24-delta heir-sh-5: a TERM to the script alone while tar is inside a
/// member of a folder recorded read-only: tar ends at the closed input and
/// seals the folder, and the cleanup still removes the partial file.
#[test]
fn a_term_to_the_script_removes_the_partial_file_from_a_sealed_folder() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let t = sealed_root();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let run = large_run(t, &h, &kb);
    let dest = h.dest("sealed-term");
    let _w = Writable(dest.clone());
    let large = format!("{}-large.bin", heir::UNIT_B);
    let held = faults::held_read(run[1]);
    let args = ["--restore", "--key", &kb, "--to", dstr(&dest)];
    let mut r = h.spawn(&args, &held.env());
    held.wait(&h, &mut r);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !dest.join(&large).exists() {
        assert!(
            std::time::Instant::now() < until,
            "tar began nothing: {}",
            r.text()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    r.send("TERM", false);
    held.release(&h);
    let o = r.finish();
    assert_eq!(o.code, 143, "{}", o.all());
    assert!(
        !dest.join(&large).exists(),
        "the partial file stayed: {}",
        o.all()
    );
}

/// r24-delta heir-sh-7: an age with no execute bit (or on a noexec mount)
/// ends 126 "Permission denied": that is said, with chmod and noexec, never
/// "an age built for another computer".
#[test]
fn an_age_that_may_not_run_names_the_execute_bit() {
    use std::os::unix::fs::PermissionsExt;
    let t = two();
    let h = Heir::of(t);
    h.put_tool("age", "#!/bin/sh\nexit 0\n");
    std::fs::set_permissions(h.bin().join("age"), std::fs::Permissions::from_mode(0o644)).unwrap();
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("chmod +x") && o.stderr.contains("noexec"),
        "{}",
        o.stderr
    );
    assert!(
        !o.stderr.contains("Use an age built for this computer"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("DAMAGED"), "{}", o.stderr);
}

/// r25-delta heir-res-2: every `sudo env PATH="$PATH" ...` the script prints
/// runs it as `bash SCRIPT`, which works however the script was started (as
/// `bash RESTORE.sh`, with no execute bit, `sudo ... RESTORE.sh` is not found).
fn assert_sudo_runs_bash(stderr: &str) {
    let hints: Vec<&str> = stderr
        .match_indices("sudo env PATH=")
        .map(|(at, _)| stderr[at..].lines().next().unwrap())
        .collect();
    assert!(!hints.is_empty(), "{stderr}");
    for hint in hints {
        let after = hint
            .split_once("TAPE_DEVICE=")
            .map(|(_, rest)| rest)
            .unwrap_or_else(|| panic!("{hint}"));
        let words: Vec<&str> = after.split_whitespace().collect();
        assert!(
            words.len() > 2 && words[1] == "bash" && words[2].ends_with("RESTORE.sh"),
            "{hint}"
        );
    }
}

/// A permission-denied mt (UX4-3) under the heir's usual start, `bash
/// RESTORE.sh` from the script's own folder: the sudo line names `bash
/// RESTORE.sh` (r25-delta heir-res-2).
#[test]
fn the_tape_group_hint_runs_the_script_with_bash() {
    let t = two();
    let h = Heir::of(t);
    h.put_tool(
        "mt",
        "#!/bin/sh\ncase \"$*\" in *--version*) echo 'mt-st v. 1.7'; exit 0 ;; esac\necho '/dev/nst0: Permission denied' >&2\nexit 1\n",
    );
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert_tape_group_text(&o);
}

// ---- review 15 r25-delta: the heir fixes (ADR-0012 item 367) ----

/// A zstd that fails as one missing its library does for its first `fail`
/// runs, and is the host's after.
fn zstd_failing_first(h: &Heir, fail: usize) {
    let real = heir::host_tool("zstd").expect("zstd is needed");
    let count = h.root.path().join("zstd.count");
    h.put_tool(
        "zstd",
        &format!(
            "#!/bin/sh\nn=0\n[ -f '{c}' ] && read n <'{c}'\necho $((n + 1)) >'{c}'\n\
             if [ \"$n\" -ge {fail} ]; then exec '{r}' \"$@\"; fi\n\
             echo 'zstd: error while loading shared libraries: libzstd.so.1' >&2\nexit 127\n",
            c = count.display(),
            r = real.display(),
        ),
    );
}

fn slices_of(t: &Tape, unit: &str) -> usize {
    t.units.iter().find(|u| u.name == unit).unwrap().slices
}

/// What a stopped restore of several says of unit A, whose every slice the
/// decompressor failed on here, when A finished and B stopped the run: the
/// decompressor's verdict (named, A's paths counted, never "another copy"),
/// and the command that goes on with A alone. `text` is where the stop's
/// verdicts are (stdout for a full destination, stderr for a FATAL).
fn assert_finished_decompressor_verdict(text: &str, dest: &std::path::Path, all: &str) -> String {
    let a_paths = damaged_list(&dest.join(heir::UNIT_A)).len();
    assert!(a_paths > 0, "control: {} left a list: {all}", heir::UNIT_A);
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| {
            l.contains(&format!(
                "{a_paths} path(s) of unit(s) {}, which this run finished before it stopped, \
                 are left out because the decompressor (zstd) failed on this computer",
                heir::UNIT_A
            ))
        })
        .unwrap_or_else(|| panic!("no decompressor verdict for {}: {all}", heir::UNIT_A));
    assert!(
        lines[at].contains("another copy will not help"),
        "{}",
        lines[at]
    );
    for l in &lines {
        assert!(
            !(l.contains(heir::UNIT_A) && l.contains("restore them from another copy")),
            "{} is not the tape's: {l}\n{all}",
            heir::UNIT_A
        );
    }
    let command = lines[at + 1].trim().to_string();
    let want = format!(
        " --restore --key KEY --unit {} --to {}",
        heir::UNIT_A,
        dest.join(heir::UNIT_A).display()
    );
    assert!(command.ends_with(&want), "{want}\n{command}\n{all}");
    command
}

/// r25-delta heir-sh-1: a restore of several (`--all`) whose first unit's
/// decompressor fails here, stopped by a full destination in the second: the
/// end still gives the first unit the decompressor's verdict and the command
/// that goes on with it (never "restore them from another copy", which fails
/// the same way), and that command, with a zstd that works and room, finishes
/// it.
#[test]
fn a_full_destination_after_a_decompressor_unit_keeps_its_verdict_and_way_on() {
    let t = two_zstd();
    let h = Heir::of(t);
    zstd_failing_first(&h, slices_of(t, heir::UNIT_A));
    let ko = key(&h, Who::Operator);
    let dest = h.dest("full-after");
    let fault = faults::destination_full(&dest.join(heir::UNIT_B));
    h.inject(&fault);
    let o = h.run(&["--restore", "--key", &ko, "--all", "--to", dstr(&dest)]);
    h.assert_fired(&fault, "the destination fills in the second unit");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains(&format!(
            "RESTORE INCOMPLETE: the destination {} is full",
            dest.join(heir::UNIT_B).display()
        )),
        "{}",
        o.all()
    );
    let command = assert_finished_decompressor_verdict(&o.stdout, &dest, &o.all());
    h.link_tool("zstd", &heir::host_tool("zstd").unwrap());
    h.link_tool("tar", &heir::host_tool("tar").unwrap());
    let o = run_printed(&h, &command, &ko);
    assert_eq!(o.code, 0, "the printed command: {}", o.all());
    assert!(
        !dest
            .join(heir::UNIT_A)
            .join(".tapectl-damaged-files.txt")
            .exists(),
        "{}",
        o.all()
    );
}

/// r25-delta heir-sh-1: the same when a FATAL stops the second unit (the work
/// directory, on the destination's disk, cannot take a slice): the FATAL's
/// "Also:" line gives the first unit the decompressor's verdict and the
/// command that goes on with it.
#[test]
fn a_fatal_after_a_decompressor_unit_keeps_its_verdict_and_way_on() {
    let t = two_zstd();
    let h = Heir::of(t);
    zstd_failing_first(&h, slices_of(t, heir::UNIT_A));
    let ko = key(&h, Who::Operator);
    let dest = h.dest("fatal-after");
    let real = heir::host_tool("tee").unwrap();
    h.put_tool(
        "tee",
        &format!(
            "#!/bin/bash\ncase \"$1\" in\n  *{plain})\n    if [ -d {b} ]; then\n      echo x >>\"$FAKE_TAPE/fired.r25-tee\"\n      cat >/dev/null\n      echo \"tee: $1: No space left on device\" >&2\n      exit 1\n    fi ;;\nesac\nexec {real} \"$@\"\n",
            plain = faults::work::PLAIN_CUT,
            b = dest.join(heir::UNIT_B).display(),
            real = real.display()
        ),
    );
    let o = h.run(&["--restore", "--key", &ko, "--all", "--to", dstr(&dest)]);
    assert!(h.fired("r25-tee") > 0, "the fault never acted: {}", o.all());
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stderr.contains("FATAL: "), "{}", o.all());
    let at = o
        .stderr
        .find("       Also: ")
        .unwrap_or_else(|| panic!("no Also: line: {}", o.all()));
    assert_finished_decompressor_verdict(&o.stderr[at..], &dest, &o.all());
}

/// Unit B with a folder of hard links (names about 220 bytes long, so that
/// some lie in a later slice than their first name), compressed with zstd.
fn links_zstd() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.compression = "zstd";
        shape.links = 60;
        Tape::build(&shape)
    })
}

/// r25-delta heir-sh-2: `--path` of a hard-linked name and its first name,
/// the first name's slice failing in the decompressor here and the link's
/// slice whole: tar cannot make the link either, and the path run counts it
/// as the decompressor's, as a whole-unit run does, never as "restore them
/// from another copy".
#[test]
fn a_hard_link_whose_first_name_the_decompressor_lost_is_counted_as_its() {
    let t = links_zstd();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let o = h.run(&["--list", "--key", &kb, "--unit", heir::UNIT_B]);
    let slice_of = |needle: &str| -> Vec<(usize, String)> {
        o.stdout
            .lines()
            .filter(|l| l.contains(needle))
            .map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                let path = w.iter().find(|x| x.contains(needle)).unwrap().to_string();
                (w[1].parse().unwrap(), path)
            })
            .collect()
    };
    let (first_slice, first) = slice_of("zz-links/0-first-")
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("{}", o.all()));
    let (link_slice, link) = slice_of("zz-links/link-")
        .pop()
        .unwrap_or_else(|| panic!("{}", o.all()));
    assert!(
        link_slice > first_slice,
        "control: a link lies in a later slice ({link_slice}) than its first name ({first_slice})"
    );
    zstd_failing_first(&h, 1);
    let dest = h.dest("links");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--unit",
        heir::UNIT_B,
        "--path",
        &first,
        "--path",
        &link,
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    let listed = damaged_list(&dest);
    assert!(
        listed.contains(&first) && listed.contains(&link),
        "control: both are on the list: {listed:?}\n{}",
        o.all()
    );
    let verdicts: Vec<&str> = o
        .stdout
        .lines()
        .filter(|l| l.starts_with("RESTORE INCOMPLETE"))
        .collect();
    assert!(
        verdicts.iter().any(|v| v.starts_with(&format!(
            "RESTORE INCOMPLETE: 2 path(s) of unit(s) {} are left out because the decompressor (zstd)",
            heir::UNIT_B
        ))),
        "{verdicts:#?}\n{}",
        o.all()
    );
    assert!(
        !verdicts
            .iter()
            .any(|v| v.contains("restore them from another copy")),
        "{verdicts:#?}"
    );
}

/// r25-delta heir-res-1: as a user who is not root, a run that continues a
/// unit restored into --to itself, whose root is recorded read-only (0555,
/// given back by the first run), makes its work directory there, continues
/// from the damaged-file list, and leaves the root at its recorded mode.
#[test]
fn a_rerun_into_a_root_recorded_read_only_continues_and_reseals() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let t = sealed_root();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let run = large_run(t, &h, &kb);
    h.flip(run[1], 4000);
    let dest = h.dest("sealed-rerun");
    let _w = Writable(dest.clone());
    let args = ["--restore", "--key", &kb, "--to", dstr(&dest)];
    let o = h.run(&args);
    assert_eq!(o.code, 1, "{}", o.all());
    let mode = || std::fs::metadata(&dest).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(), 0o555, "control: the root is sealed: {}", o.all());
    assert!(!damaged_list(&dest).is_empty(), "{}", o.all());
    // The slice whole again (the flip undone), the same command.
    h.flip(run[1], 4000);
    let o = h.run(&args);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    let large = format!("{}-large.bin", heir::UNIT_B);
    let (_, bytes) = unit_files(t, heir::UNIT_B)
        .iter()
        .find(|(p, _)| *p == large)
        .unwrap();
    assert_eq!(heir::tree(&dest).get(&large), Some(bytes), "{}", o.all());
    assert!(
        !dest.join(".tapectl-damaged-files.txt").exists(),
        "{}",
        o.all()
    );
    assert_eq!(mode(), 0o555, "the root ends at its recorded mode");
    let left: Vec<_> = std::fs::read_dir(&dest)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tapectl-work"))
        .collect();
    assert!(left.is_empty(), "no work directory is left: {}", o.all());
}

// ---- review 15 r27-delta: the last heir fixes before 2.5.0 ----

fn mode_of(p: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

fn set_mode(p: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// r27-delta heir-verdict-1: a `--to` this user cannot write, which no earlier
/// run of a unit left, is refused before anything is read from the tape and is
/// not opened: empty, or holding files and given `--overwrite`. (It was
/// opened, and the first unit's end closed it on the second.)
#[test]
fn a_to_this_user_cannot_write_is_refused_before_the_tape_is_read() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let t = two();
    for (name, held) in [("ro-empty", false), ("ro-held", true)] {
        let h = Heir::of(t);
        let ko = key(&h, Who::Operator);
        let dest = h.dest(name);
        let _w = Writable(dest.clone());
        let mut args = vec!["--restore", "--key", &ko, "--all", "--to", dstr(&dest)];
        if held {
            std::fs::write(dest.join("mine.txt"), "mine").unwrap();
            args.push("--overwrite");
        }
        set_mode(&dest, 0o555);
        let o = h.run(&args);
        assert_eq!(o.code, 1, "{name}: {}", o.all());
        assert!(
            o.stderr.contains(&format!(
                "FATAL: cannot make a work directory in {}: the folder is not writable by this user",
                dest.display()
            )),
            "{name}: {}",
            o.all()
        );
        assert_eq!(h.dd_reads(), Vec::<usize>::new(), "{name}: {}", o.all());
        assert_eq!(mode_of(&dest), 0o555, "{name}: not opened");
        let left = std::fs::read_dir(&dest).unwrap().count();
        assert_eq!(left, usize::from(held), "{name}: nothing is made in it");
    }
}

/// r27-delta heir-verdict-1: the damaged-file list of a unit restored short
/// into a read-only root is evidence for that folder as the parent of several
/// units too. It is opened for each of them, and ends at the mode it had.
#[test]
fn several_units_into_a_read_only_root_with_a_list_are_all_restored() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let t = sealed_root();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let run = large_run(t, &h, &kb);
    h.flip(run[1], 4000);
    let dest = h.dest("sealed-parent");
    let _w = Writable(dest.clone());
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert_eq!(mode_of(&dest), 0o555, "control: the root is sealed");
    assert!(!damaged_list(&dest).is_empty(), "control: a list is in it");
    h.flip(run[1], 4000);
    let ko = key(&h, Who::Operator);
    let o = h.run(&["--restore", "--key", &ko, "--all", "--to", dstr(&dest)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE: 2 unit(s)"),
        "{}",
        o.all()
    );
    for unit in [heir::UNIT_A, heir::UNIT_B] {
        let got = heir::tree(&dest.join(unit));
        for (path, bytes) in unit_files(t, unit) {
            assert_eq!(got.get(path), Some(bytes), "{unit}/{path}: {}", o.all());
        }
        assert_eq!(mode_of(&dest.join(unit)), 0o555, "{unit}'s recorded mode");
    }
    assert_eq!(mode_of(&dest), 0o555, "the parent ends at the mode it had");
}

/// r27-delta heir-perm-2: `--overwrite` of another unit version (its root
/// recorded writable) over one restored short with a read-only root: the root
/// ends at the mode tar just set, the recorded one, never at the mode it had
/// before the run.
#[test]
fn a_root_mode_tar_has_set_is_not_laid_over_by_the_one_before_the_run() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let old = sealed_root();
    let h = Heir::of(old);
    let kb = key(&h, Who::TenantB);
    let run = large_run(old, &h, &kb);
    h.flip(run[1], 4000);
    let dest = h.dest("overwritten");
    let _w = Writable(dest.clone());
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert_eq!(mode_of(&dest), 0o555, "control: the root is sealed");
    assert!(!damaged_list(&dest).is_empty(), "control: a list is in it");
    let new = Heir::of(two());
    let o = new.run(&[
        "--restore",
        "--key",
        &key(&new, Who::TenantB),
        "--overwrite",
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_eq!(mode_of(&dest), heir::ROOT_MODE, "{}", o.all());
}

/// r27-delta heir-perm-2, the older sibling: with `--work` on another
/// directory and `--overwrite`, the root and a folder of the unit that were
/// read-only before the run end at their recorded modes; a folder the unit
/// does not hold keeps the one it had.
#[test]
fn folders_tar_was_given_end_at_their_recorded_modes_and_others_keep_theirs() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let t = two();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("over");
    let work = h.dest("over-work");
    let _w = Writable(dest.clone());
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 0, "{}", o.all());
    let inner = dest.join("inner");
    let recorded = mode_of(&inner);
    assert_ne!(recorded, 0o555, "control: the folder is recorded writable");
    let mine = dest.join("mine");
    std::fs::create_dir(&mine).unwrap();
    for p in [&mine, &inner, &dest] {
        set_mode(p, 0o555);
    }
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--overwrite",
        "--work",
        dstr(&work),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_eq!(mode_of(&dest), heir::ROOT_MODE, "the root");
    assert_eq!(mode_of(&inner), recorded, "a folder of the unit");
    assert_eq!(mode_of(&mine), 0o555, "a folder that is not the unit's");
}

/// r27-delta heir-verdict-3: started as `bash RESTORE.sh` in its own folder
/// (no execute bit, the folder not on PATH), every command the script prints
/// for the heir starts `bash RESTORE.sh`, and one pasted as printed runs.
#[test]
fn a_script_started_by_its_bare_name_prints_commands_that_run() {
    let t = two();
    let h = Heir::of(t);
    let ko = key(&h, Who::Operator);
    let dest = h.dest("bare");
    let bare = |args: &str| run_printed(&h, &format!("bash RESTORE.sh {args}"), &ko);
    let o = bare("--find-envelope --key KEY");
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("run: bash RESTORE.sh --restore --key KEY --to DIR"),
        "{}",
        o.all()
    );
    // The paths are in the tenants' envelopes alone.
    let kb = key(&h, Who::TenantB);
    let o = run_printed(&h, "bash RESTORE.sh --find notes --key KEY", &kb);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("  bash RESTORE.sh --restore --key KEY --unit UNIT --path PATH"),
        "{}",
        o.all()
    );
    let o = bare("--no-such-option");
    assert_eq!(o.code, 2, "{}", o.all());
    let help = o
        .stderr
        .lines()
        .find_map(|l| l.split_once("run: "))
        .unwrap_or_else(|| panic!("no command is printed: {}", o.all()))
        .1;
    let o = run_printed(&h, help, &ko);
    assert_eq!(o.code, 0, "{help}: {}", o.all());
    assert!(o.stdout.contains("Usage:"), "{help}: {}", o.all());
    // A run of several stopped by a full destination, and its way on.
    let fault = faults::destination_full(&dest.join(heir::UNIT_B));
    h.inject(&fault);
    let o = bare(&format!("--restore --key KEY --all --to {}", dstr(&dest)));
    h.assert_fired(&fault, "the destination fills in the second unit");
    assert_eq!(o.code, 1, "{}", o.all());
    let line = o
        .stdout
        .lines()
        .find(|l| l.contains(" --restore --key KEY "))
        .unwrap_or_else(|| panic!("no command is printed: {}", o.all()));
    assert!(
        line.trim().starts_with("bash RESTORE.sh --restore "),
        "{line}"
    );
    h.link_tool("tar", &heir::host_tool("tar").unwrap());
    let o = run_printed(&h, line, &ko);
    assert_eq!(o.code, 0, "{line}\n{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
}

/// r27-delta, the same refusal later: with `--work` elsewhere, a `--to` of the
/// user's own that cannot be written ends a restore of several at its first
/// unit in the words of the refusal, not a bare "cannot create".
#[test]
fn several_units_with_work_elsewhere_name_a_to_that_cannot_be_written() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let h = Heir::of(two());
    let ko = key(&h, Who::Operator);
    let dest = h.dest("ro-several");
    let work = h.dest("ro-several-work");
    let _w = Writable(dest.clone());
    set_mode(&dest, 0o555);
    let o = h.run(&[
        "--restore",
        "--key",
        &ko,
        "--all",
        "--work",
        dstr(&work),
        "--to",
        dstr(&dest),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!(
            "FATAL: cannot create {} in {}: the folder is not writable by this user",
            dest.join(heir::UNIT_A).display(),
            dest.display()
        )),
        "{}",
        o.all()
    );
    assert_eq!(mode_of(&dest), 0o555, "not opened");
}

/// r27-delta: an exit before the main part (`--help`, a usage error, a
/// missing tool) prints its own words alone, never those of a cleanup whose
/// functions are not there yet, and its status is what it was.
#[test]
fn an_early_exit_prints_nothing_of_the_cleanups() {
    let h = Heir::of(two());
    let kb = key(&h, Who::TenantB);
    let quiet = |o: &heir::Out, code: i32, what: &str| {
        assert_eq!(o.code, code, "{what}: {}", o.all());
        assert!(
            !o.stderr.contains("command not found") && !o.stderr.contains("line "),
            "{what}: {}",
            o.stderr
        );
    };
    let o = h.run(&["--help"]);
    quiet(&o, 0, "--help");
    assert_eq!(o.stderr, "", "--help");
    let o = h.run(&["--no-such-option"]);
    quiet(&o, 2, "a usage error");
    assert_eq!(o.stderr.lines().count(), 2, "{}", o.stderr);
    h.remove_tool("age");
    let o = h.run(&["--list", "--key", &kb]);
    quiet(&o, 1, "a missing tool");
    assert!(
        o.stderr.contains("FATAL: missing required tool(s): age"),
        "{}",
        o.stderr
    );
}

/// r27-delta: a command printed by a run whose device is not the default one
/// carries `TAPE_DEVICE`, quoted, once, in front; pasted with nothing set, it
/// reads that device. The sudo lines have it already, and `--help` needs none.
/// With the default device the lines have none.
#[test]
fn a_printed_command_carries_the_device_of_the_run() {
    let t = two();
    let h = Heir::of(t);
    let ko = key(&h, Who::Operator);
    let device = "/dev/my tape";
    let env = [("TAPE_DEVICE", device)];
    // The stand-in mt, noting the device it is given.
    let mt = std::fs::read_to_string(h.bin().join("mt")).unwrap();
    h.put_tool("mt-inner", &mt);
    h.put_tool(
        "mt",
        "#!/bin/sh\n[ \"$1\" != -f ] || printf '%s\\n' \"$2\" >>\"$FAKE_TAPE/devices\"\nexec mt-inner \"$@\"\n",
    );
    let front = "TAPE_DEVICE='/dev/my tape' bash ";
    let o = h.run_with(&["--find-envelope", "--key", &ko], &env);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains(&format!("run: {front}")), "{}", o.all());
    let dest = h.dest("device");
    let fault = faults::destination_full(&dest.join(heir::UNIT_B));
    h.inject(&fault);
    let o = h.run_with(
        &["--restore", "--key", &ko, "--all", "--to", dstr(&dest)],
        &env,
    );
    h.assert_fired(&fault, "the destination fills in the second unit");
    assert_eq!(o.code, 1, "{}", o.all());
    let line = o
        .stdout
        .lines()
        .find(|l| l.contains(" --restore --key KEY "))
        .unwrap_or_else(|| panic!("no command is printed: {}", o.all()));
    assert!(line.trim().starts_with(front), "{line}");
    assert_eq!(line.matches("TAPE_DEVICE").count(), 1, "{line}");
    h.link_tool("tar", &heir::host_tool("tar").unwrap());
    let devices = h.root.path().join("state/devices");
    std::fs::write(&devices, "").unwrap();
    // run_printed sets TAPE_DEVICE to the default: the line's own wins.
    let o = run_printed(&h, line, &ko);
    assert_eq!(o.code, 0, "{line}\n{}", o.all());
    let read = std::fs::read_to_string(&devices).unwrap();
    assert!(!read.is_empty(), "control: mt was run");
    assert!(read.lines().all(|l| l == device), "{read}");
    // --help reads no tape, and the sudo line names the device once.
    let o = h.run_with(&["--no-such-option"], &env);
    assert!(!o.stderr.contains("TAPE_DEVICE"), "{}", o.stderr);
    h.remove_tool("age");
    let o = h.run_with(
        &["--list", "--key", &ko],
        &[("TAPE_DEVICE", device), ("SUDO_USER", "heir")],
    );
    assert_eq!(
        o.stderr.matches("TAPE_DEVICE").count(),
        1,
        "the sudo line: {}",
        o.stderr
    );
    assert!(o.stderr.contains(front), "{}", o.stderr);
    // The default device: nothing in front.
    let h = Heir::of(t);
    let o = h.run(&["--find-envelope", "--key", &key(&h, Who::Operator)]);
    assert!(!o.stdout.contains("TAPE_DEVICE"), "{}", o.stdout);
}

fn tv_and_season(u: &mut tapectl::volume::build::BuildUnit) {
    u.unit_name = match u.unit_name.as_str() {
        heir::UNIT_A => "tv",
        _ => "tv/s01",
    }
    .to_string();
}

/// r27-delta: a unit named under another (tv, then tv/s01), the first one's
/// root recorded read-only: the second's folder is made in it all the same,
/// and both roots end at their recorded mode.
#[test]
fn a_unit_named_under_one_with_a_read_only_root_is_restored() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let mut shape = Shape::two();
    shape.root_mode = 0o555;
    shape.unit_edit = Some(tv_and_season);
    let t = Tape::build(&shape);
    let h = Heir::of(&t);
    let ko = key(&h, Who::Operator);
    let dest = h.dest("named-under");
    let _w = Writable(dest.clone());
    let o = h.run(&["--restore", "--key", &ko, "--all", "--to", dstr(&dest)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE: 2 unit(s)"),
        "{}",
        o.all()
    );
    for (unit, at) in [(heir::UNIT_A, "tv"), (heir::UNIT_B, "tv/s01")] {
        let dir = dest.join(at);
        assert_eq!(mode_of(&dir), 0o555, "{at}: its recorded mode");
        let got = heir::tree(&dir);
        for (path, bytes) in unit_files(&t, unit) {
            assert_eq!(got.get(path), Some(bytes), "{at}/{path}: {}", o.all());
        }
    }
}

/// r27-delta: what the script (and File 1) say a BusyBox tar does as an
/// ordinary user, of the host's BusyBox: a new file or folder gets its
/// recorded permission bits less the umask, no setuid; a folder that is there
/// keeps its mode; and it stops at a file in a folder recorded read-only.
#[test]
fn busybox_tar_does_what_the_script_says_of_it() {
    if running_as_root() {
        eprintln!("SKIPPED: this measures an ordinary user's tar");
        return;
    }
    let Some(bb) = heir::host_tool("busybox") else {
        eprintln!("SKIPPED: no busybox on this host");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let _w = Writable(dir.path().to_path_buf());
    let sh = |script: &str| {
        let o = std::process::Command::new("bash")
            .args(["-euc", script, "bash"])
            .arg(&bb)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{}",
            String::from_utf8_lossy(&o.stderr).into_owned()
        );
    };
    sh(
        "mkdir -p src/full; echo x >src/full/f; touch -d '2001-06-01 01:02:03' src/full\n\
        mkdir -p src/new src/there out/there; echo x >src/wide; echo x >src/set\n\
        chmod 666 src/wide; chmod 4711 src/set; chmod 777 src/new; chmod 700 src/there\n\
        touch -d '2001-06-01 01:02:03' src/new\n\
        tar -C src --format=pax -cf a.tar ./; chmod 755 out/there\n\
        umask 027; \"$1\" tar -x -f - -C out <a.tar",
    );
    let out = dir.path().join("out");
    assert_eq!(mode_of(&out.join("wide")), 0o640, "a new file");
    assert_eq!(mode_of(&out.join("set")), 0o710, "no setuid");
    assert_eq!(mode_of(&out.join("new")), 0o750, "a new folder");
    assert_eq!(mode_of(&out.join("there")), 0o755, "a folder that is there");
    let year = |p: &str| {
        let t = std::fs::metadata(out.join(p)).unwrap().modified().unwrap();
        t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 31_557_600 + 1970
    };
    assert_eq!(year("new"), 2001, "an empty folder keeps its time");
    assert!(year("full") > 2001, "one with a file put in it does not");
    sh(
        "mkdir -p ro/shut ro-out; echo x >ro/shut/in; chmod 555 ro/shut\n\
        tar -C ro -cf ro.tar ./; ! \"$1\" tar -x -f - -C ro-out <ro.tar 2>/dev/null",
    );
    assert!(!dir.path().join("ro-out/shut/in").exists());
}

// ---- r28-delta: a mode is dropped only when tar has set it ----

/// Unit B of [`sealed_root`] restored whole into `dest` (its root ends at the
/// recorded 0555), and the arguments that restore it again over that, the work
/// directory elsewhere.
fn restored_sealed(h: &Heir, name: &str) -> (std::path::PathBuf, Vec<String>) {
    let kb = key(h, Who::TenantB);
    let dest = h.dest(name);
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(mode_of(&dest), 0o555, "control: the root is sealed");
    let work = h.dest(&format!("{name}-work"));
    let args = [
        "--restore",
        "--key",
        &kb,
        "--overwrite",
        "--work",
        dstr(&work),
        "--to",
        dstr(&dest),
    ];
    (dest.clone(), args.iter().map(|a| a.to_string()).collect())
}

/// r28-delta modes-1, traps-1: a run stopped while tar is inside a member
/// (Ctrl-C, a closed terminal or a TERM to the whole group, which kill tar
/// before it sets the root's mode; a TERM to the script alone) leaves a root
/// that was, and is recorded, read-only at that mode, never opened.
#[test]
fn a_signal_in_a_restore_over_a_read_only_root_leaves_it_read_only() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let t = sealed_root();
    for (sig, group, status) in [
        ("INT", true, 130),
        ("HUP", true, 129),
        ("TERM", true, 143),
        ("TERM", false, 143),
    ] {
        let what = format!("{sig}, group {group}");
        let h = Heir::of(t);
        let (dest, args) = restored_sealed(&h, "signalled");
        let _w = Writable(dest.clone());
        let kb = key(&h, Who::TenantB);
        let run = large_run(t, &h, &kb);
        h.reset_ops();
        let large = dest.join(format!("{}-large.bin", heir::UNIT_B));
        set_mode(&dest, 0o755);
        std::fs::remove_file(&large).unwrap();
        set_mode(&dest, 0o555);
        let held = faults::held_read(run[1]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut r = h.spawn_group(&args, &held.env());
        held.wait(&h, &mut r);
        // tar has the root's member and has begun the long one.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !large.exists() {
            assert!(
                std::time::Instant::now() < until,
                "{what}: tar began nothing: {}",
                r.text()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(mode_of(&dest), 0o755, "{what}, control: opened for the run");
        r.send(sig, group);
        held.release(&h);
        let o = r.finish();
        assert_eq!(o.code, status, "{what}: {}", o.all());
        assert_eq!(mode_of(&dest), 0o555, "{what}: {}", o.all());
    }
}

/// r28-delta modes-1: the same when tar alone dies (killed for memory) and the
/// run goes on to its verdict: the unit's later look at the folders finds the
/// root open, and the mode kept for it is not lost.
#[test]
fn a_tar_that_dies_over_a_read_only_root_leaves_it_read_only() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let h = Heir::of(sealed_root());
    let (dest, args) = restored_sealed(&h, "tar-died");
    let _w = Writable(dest.clone());
    h.reset_ops();
    let real = heir::host_tool("tar").unwrap();
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\ncase \"$*\" in\n  *\"-C {to} \"*)\n    head -c 40000 >/dev/null\n    echo x >>\"$FAKE_TAPE/fired.tar-died\"\n    kill -KILL $$ ;;\nesac\nexec {real} \"$@\"\n",
            to = dest.display(),
            real = real.display()
        ),
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let o = h.run(&args);
    assert!(
        h.fired("tar-died") > 0,
        "the fault never acted: {}",
        o.all()
    );
    assert_eq!(mode_of(&dest), 0o555, "{}", o.all());
}

// ---- r29: the commands the script prints, over a root recorded read-only ----

/// A tar that extracts all it is given into `dest` or below and then fails as
/// it does on a full disk (or with `words` of another failure).
fn tar_failing_in(h: &Heir, dest: &std::path::Path, words: &str) {
    let real = heir::host_tool("tar").unwrap();
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\ncase \"$*\" in\n  *\"-C {to}/.tapectl\"*) ;;\n  *\"-C {to}\"*)\n    {real} \"$@\"\n    echo x >>\"$FAKE_TAPE/fired.tar-failing\"\n    echo '{words}' >&2\n    exit 2 ;;\nesac\nexec {real} \"$@\"\n",
            to = dest.display(),
            real = real.display()
        ),
    );
}

/// The command a run printed on a line of its own.
fn printed_command(o: &heir::Out) -> String {
    o.all()
        .lines()
        .map(str::trim)
        .find(|l| l.contains("RESTORE.sh --restore --key KEY"))
        .unwrap_or_else(|| panic!("no command is printed: {}", o.all()))
        .to_string()
}

/// r29-1: a unit root recorded 0555 that holds no damaged-file list. Every
/// command the script prints, or says to give again, for such a unit is run
/// as it says, as an ordinary user with no --work: it restores, and the root
/// ends at 0555. (Each was refused: "cannot make a work directory".)
#[test]
fn each_command_the_script_gives_runs_over_a_read_only_root_with_no_list() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    const FULL: &str = "tar: big: Cannot write: No space left on device";
    const OTHER: &str = "tar: Exiting with failure status due to previous errors";
    let t = sealed_root();
    let real = heir::host_tool("tar").unwrap();
    let large = format!("{}-large.bin", heir::UNIT_B);
    // The unit is whole at `at`, its root 0555 and no list in it.
    let sealed = |what: &str, at: &std::path::Path| {
        assert_eq!(mode_of(at), 0o555, "{what}, control: the root is sealed");
        assert!(
            !at.join(".tapectl-damaged-files.txt").exists(),
            "{what}, control: no list"
        );
    };
    let done = |what: &str, at: &std::path::Path, o: &heir::Out| {
        assert_eq!(o.code, 0, "{what}: {}", o.all());
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{what}: {}", o.all());
        let got = heir::tree(at);
        for (path, bytes) in unit_files(t, heir::UNIT_B) {
            assert_eq!(got.get(path), Some(bytes), "{what}: {path}");
        }
        assert_eq!(mode_of(at), 0o555, "{what}: the root's recorded mode");
    };

    // The destination fills in the last unit of --all --no-file-check: the
    // command printed is that unit's own, with --overwrite.
    {
        let what = "the last unit of several";
        let h = Heir::of(t);
        let ko = key(&h, Who::Operator);
        let dest = h.dest("several");
        let _w = Writable(dest.clone());
        let at = dest.join(heir::UNIT_B);
        tar_failing_in(&h, &at, FULL);
        let o = h.run(&[
            "--restore",
            "--key",
            &ko,
            "--all",
            "--no-file-check",
            "--to",
            dstr(&dest),
        ]);
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        assert!(h.fired("tar-failing") > 0, "{what}: {}", o.all());
        sealed(what, &at);
        let cmd = printed_command(&o);
        assert!(
            cmd.contains("--no-file-check --overwrite") && cmd.contains(dstr(&at)),
            "{what}: {cmd}"
        );
        h.link_tool("tar", &real);
        done(what, &at, &run_printed(&h, &cmd, &ko));
    }

    // One unit: what the first run is given, the words it answers with, and
    // the arguments they ask for, all with --to.
    struct Row<'a> {
        what: &'a str,
        first: Vec<&'a str>,
        fails: Option<&'a str>,
        says: &'a str,
        again: Vec<&'a str>,
    }
    let b = ["--unit", heir::UNIT_B];
    let rows = [
        Row {
            what: "a finished unit, refused without --overwrite",
            first: b.to_vec(),
            fails: None,
            says: "of one unit, run the same command with --overwrite;",
            again: [&b[..], &["--overwrite"]].concat(),
        },
        Row {
            what: "the destination is full, no check",
            first: [&b[..], &["--no-file-check"]].concat(),
            fails: Some(FULL),
            says: "run the same command again with --overwrite: the unit is restored again",
            again: [&b[..], &["--no-file-check", "--overwrite"]].concat(),
        },
        Row {
            what: "the only unit of the key, with no --unit",
            first: vec!["--no-file-check"],
            fails: Some(FULL),
            says: "run the same command again with --overwrite: the unit is restored again",
            again: vec!["--no-file-check", "--overwrite"],
        },
        Row {
            what: "the only unit of the key, with --all",
            first: vec!["--all", "--no-file-check"],
            fails: Some(FULL),
            says: "again with --overwrite, and with --unit NAME in place of --all:",
            again: [&b[..], &["--no-file-check", "--overwrite"]].concat(),
        },
        Row {
            what: "tar failed, no check",
            first: [&b[..], &["--no-file-check"]].concat(),
            fails: Some(OTHER),
            says: "Run the same command again without --no-file-check and with --overwrite: it",
            again: [&b[..], &["--overwrite"]].concat(),
        },
        Row {
            what: "a named path that is there",
            first: [&b[..], &["--path", &large]].concat(),
            fails: None,
            says: "Give --overwrite to replace the named files",
            again: [&b[..], &["--path", &large, "--overwrite"]].concat(),
        },
    ];
    for row in &rows {
        let what = row.what;
        let h = Heir::of(t);
        let kb = key(&h, Who::TenantB);
        let dest = h.dest("one");
        let _w = Writable(dest.clone());
        let base = ["--restore", "--key", &kb, "--to", dstr(&dest)];
        if let Some(words) = row.fails {
            tar_failing_in(&h, &dest, words);
        } else {
            let o = h.run(&[&base[..], &b[..]].concat());
            assert_eq!(o.code, 0, "{what}: {}", o.all());
            sealed(what, &dest);
        }
        let o = h.run(&[&base[..], &row.first[..]].concat());
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        assert!(o.all().contains(row.says), "{what}: {}", o.all());
        sealed(what, &dest);
        h.link_tool("tar", &real);
        let o = h.run(&[&base[..], &row.again[..]].concat());
        done(what, &dest, &o);
    }

    // A named path that is gone, and the repair with its list kept elsewhere.
    for repair in [false, true] {
        let what = if repair { "--paths-from" } else { "--path" };
        let h = Heir::of(t);
        let kb = key(&h, Who::TenantB);
        let dest = h.dest("repaired");
        let _w = Writable(dest.clone());
        let run = large_run(t, &h, &kb);
        let base = ["--restore", "--key", &kb, "--to", dstr(&dest)];
        let list = h.dest("kept").join("list.txt");
        if repair {
            h.flip(run[1], 4000);
            let o = h.run(&base);
            assert_eq!(o.code, 1, "{what}: {}", o.all());
            h.flip(run[1], 4000);
            set_mode(&dest, 0o755);
            std::fs::rename(dest.join(".tapectl-damaged-files.txt"), &list).unwrap();
            set_mode(&dest, 0o555);
        } else {
            let o = h.run(&base);
            assert_eq!(o.code, 0, "{what}: {}", o.all());
            set_mode(&dest, 0o755);
            std::fs::remove_file(dest.join(&large)).unwrap();
            set_mode(&dest, 0o555);
        }
        sealed(what, &dest);
        let list = dstr(&list).to_string();
        let more = if repair {
            vec!["--paths-from", &list]
        } else {
            [&b[..], &["--path", &large]].concat()
        };
        let o = h.run(&[&base[..], &more[..]].concat());
        done(what, &dest, &o);
    }
}

/// r29-1, the other side: the parent of several units, or an --all into it, is
/// not opened by --overwrite: it is a folder of the heir's own.
#[test]
fn a_read_only_parent_of_several_units_is_not_opened_by_overwrite() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let h = Heir::of(two());
    let ko = key(&h, Who::Operator);
    let several = ["--unit", heir::UNIT_A, "--unit", heir::UNIT_B];
    for choice in [&["--all"][..], &several[..]] {
        let dest = h.dest("parent");
        let _w = Writable(dest.clone());
        set_mode(&dest, 0o555);
        let base = [
            "--restore",
            "--key",
            &ko,
            "--overwrite",
            "--to",
            dstr(&dest),
        ];
        let o = h.run(&[&base[..], choice].concat());
        assert_eq!(o.code, 1, "{choice:?}: {}", o.all());
        assert!(
            o.stderr.contains("FATAL: cannot make a work directory in"),
            "{choice:?}: {}",
            o.all()
        );
        assert_eq!(mode_of(&dest), 0o555, "{choice:?}");
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0, "{choice:?}");
    }
}

// ---- r29: a tar that is killed before it sets the folders ----

/// A tar whose first run into `dest` is given what `feed` passes of its input
/// (`cat`: all of it) and is then killed, as the kernel's out-of-memory killer
/// does: it has made the folders and set none, and each link of
/// [`heir::LATE_LINKS`] is an empty file yet. Every other run is the real tar.
fn tar_killed_once(h: &Heir, dest: &std::path::Path, feed: &str) {
    let tool = |n: &str| heir::host_tool(n).unwrap().display().to_string();
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\ncase \"$*\" in\n  *\"-C {to} \"*)\n    if [ ! -e \"$FAKE_TAPE/fired.tar-killed\" ]; then\n      echo x >\"$FAKE_TAPE/fired.tar-killed\"\n      {mkfifo} \"$FAKE_TAPE/tar.fifo\"\n      {tar} \"$@\" -b1 <\"$FAKE_TAPE/tar.fifo\" &\n      p=$!\n      exec 3>\"$FAKE_TAPE/tar.fifo\"\n      {feed} >&3\n      {sleep} 1\n      kill -KILL $p\n      wait $p 2>/dev/null\n      kill -KILL $$\n    fi ;;\nesac\nexec {tar} \"$@\"\n",
            to = dest.display(),
            mkfifo = tool("mkfifo"),
            tar = tool("tar"),
            sleep = tool("sleep"),
        ),
    );
}

/// The mode of every folder of a restored unit, its root (`.`) among them, and
/// the time of each but the root, which a list written in it moves.
fn folders_of(at: &std::path::Path) -> std::collections::BTreeMap<String, (u32, i64)> {
    use std::os::unix::fs::MetadataExt;
    [".", "inner", "dir\\one"]
        .into_iter()
        .filter(|d| at.join(d).is_dir())
        .map(|d| {
            let time = std::fs::metadata(at.join(d)).unwrap().mtime();
            (
                d.to_string(),
                (mode_of(&at.join(d)), if d == "." { 0 } else { time }),
            )
        })
        .collect()
}

/// Unit B of [`sealed_root`] in `dest`, restored from a tape whose slices of it
/// are bad but for the last: its folders are not made, and the list names them.
/// The tape is right again after it. Returns what a clean restore gives the
/// folders, and the positions of the unit's slices.
fn restored_short(
    t: &Tape,
    h: &Heir,
    dest: &std::path::Path,
) -> (std::collections::BTreeMap<String, (u32, i64)>, Vec<usize>) {
    let kb = key(h, Who::TenantB);
    let clean = h.dest("clean");
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&clean)]);
    assert_eq!(o.code, 0, "{}", o.all());
    let want = folders_of(&clean);
    assert_eq!(want["."].0, 0o555, "control: a root recorded read-only");
    assert_eq!(want.len(), 3, "control: {want:?}");
    set_mode(&clean, 0o755);
    let of = |name: &str| t.units.iter().find(|u| u.name == name).unwrap().slices;
    let slices = t.slice_positions()[of(heir::UNIT_A)..][..of(heir::UNIT_B)].to_vec();
    let bad = &slices[..slices.len() - 1];
    bad.iter().for_each(|p| h.flip(*p, 4000));
    let o = h.run(&["--restore", "--key", &kb, "--to", dstr(dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    bad.iter().for_each(|p| h.flip(*p, 4000));
    assert!(!dest.join("inner").exists(), "control: {}", o.all());
    assert!(
        damaged_list(dest).iter().any(|p| p == "inner"),
        "control: the list names the folder"
    );
    (want, slices)
}

/// r29-2: a run that goes on from the damaged-file list, whose tar is killed
/// when it has written every file. The folders it made are at 0700, and the
/// next run found them there and said RESTORE COMPLETE. They go on the list:
/// that run is not complete and says why, and the same command again sets them.
#[test]
fn a_tar_killed_in_a_continuing_run_leaves_its_folders_on_the_list() {
    let t = sealed_root_late_links();
    for feed in ["head -c 320000", "cat"] {
        let h = Heir::of(t);
        let kb = key(&h, Who::TenantB);
        let dest = h.dest("continued");
        let _w = (Writable(dest.clone()), Writable(h.dest("clean")));
        let (want, _) = restored_short(t, &h, &dest);
        let args = ["--restore", "--key", &kb, "--to", dstr(&dest)];
        // A file recorded after the links, so one is short when tar is killed
        // with the links made and not all of its input read.
        std::fs::remove_file(dest.join("notes.txt")).unwrap();
        tar_killed_once(&h, &dest, feed);
        let two = h.run(&args);
        assert!(h.fired("tar-killed") > 0, "{feed}: {}", two.all());
        assert_eq!(
            mode_of(&dest.join("inner")),
            0o700,
            "{feed}, control: tar set nothing"
        );
        assert_links_not_made(&dest);
        if feed == "cat" {
            let list = damaged_list(&dest);
            for (path, _) in heir::LATE_LINKS {
                assert!(list.iter().any(|p| p == path), "{path}: {list:?}");
            }
        }
        let three = h.run(&args);
        assert_eq!(three.code, 0, "{feed}: {}", three.all());
        assert!(
            three.stdout.contains("RESTORE COMPLETE"),
            "{feed}: {}",
            three.all()
        );
        assert_links_whole(&dest);
        assert_eq!(folders_of(&dest), want, "{feed}: {}", three.all());
        assert!(!dest.join(".tapectl-damaged-files.txt").exists());
        assert_restored_files(t, &dest);
        assert_eq!(two.code, 1, "{feed}: {}", two.all());
        for words in [
            "NOT SET: tar was killed before it finished ",
            "another copy will not help. To set them:\n  run the same command again: it gives tar those again.",
        ] {
            assert!(two.stdout.contains(words), "{feed}: {words}\n{}", two.all());
        }
        assert_eq!(
            two.stdout.contains("restore them from another copy"),
            feed != "cat",
            "{feed}: nothing else is short when tar had it all: {}",
            two.all()
        );
    }
}

/// Each link of the unit is a link with its recorded target, there or not.
fn assert_links_whole(at: &std::path::Path) {
    let plain = ("a-symlink", "bravo-unit-small.txt");
    for (path, target) in heir::LATE_LINKS.into_iter().chain([plain]) {
        let got = std::fs::read_link(at.join(path)).unwrap_or_else(|e| {
            panic!(
                "{path} is not a link ({e}): {:?}",
                std::fs::symlink_metadata(at.join(path))
            )
        });
        assert_eq!(got, std::path::Path::new(target), "{path}");
    }
}

/// Control: a killed tar left an empty file where each late link belongs.
fn assert_links_not_made(at: &std::path::Path) {
    for (path, _) in heir::LATE_LINKS {
        let m = std::fs::symlink_metadata(at.join(path)).unwrap();
        assert!(m.is_file() && m.len() == 0, "{path}, control: {m:?}");
    }
}

fn assert_restored_files(t: &Tape, at: &std::path::Path) {
    assert_links_whole(at);
    let got = heir::tree(at);
    for (path, bytes) in unit_files(t, heir::UNIT_B) {
        assert_eq!(got.get(path), Some(bytes), "{path}");
    }
}

/// r29-2: the same in the first run of a unit, with the file check and without
/// it (the command given then is the one with the check).
#[test]
fn a_tar_killed_in_a_first_run_leaves_its_folders_on_the_list() {
    let t = sealed_root_late_links();
    for check in [true, false] {
        let h = Heir::of(t);
        let kb = key(&h, Who::TenantB);
        let clean = h.dest("clean");
        let dest = h.dest("first");
        let _w = (Writable(dest.clone()), Writable(clean.clone()));
        let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&clean)]);
        assert_eq!(o.code, 0, "{}", o.all());
        let want = folders_of(&clean);
        tar_killed_once(&h, &dest, "head -c 320000");
        let args = ["--restore", "--key", &kb, "--to", dstr(&dest)];
        let more: &[&str] = if check { &[] } else { &["--no-file-check"] };
        let one = h.run(&[&args[..], more].concat());
        assert!(h.fired("tar-killed") > 0, "{check}: {}", one.all());
        assert_eq!(mode_of(&dest.join("inner")), 0o700, "{check}, control");
        assert_links_not_made(&dest);
        let two = h.run(&args);
        assert_eq!(two.code, 0, "{check}: {}", two.all());
        assert_eq!(folders_of(&dest), want, "{check}: {}", two.all());
        assert_restored_files(t, &dest);
        assert_eq!(one.code, 1, "{check}: {}", one.all());
        // One way on: without the check it is the run tar's failure names.
        let ways = if check {
            [
                "To set them:\n  run the same command again: it gives tar",
                "Run the same command again",
            ]
        } else {
            [
                "will not help. The run above sets them.",
                "run the same command again",
            ]
        };
        assert!(one.stdout.contains(ways[0]), "{check}: {}", one.all());
        assert!(!one.stdout.contains(ways[1]), "{check}: {}", one.all());
    }
}

/// r29-2: in a restore of several, the command printed for the unit whose tar
/// was killed is that unit's own, and sets its folders.
#[test]
fn a_tar_killed_in_one_unit_of_several_gives_that_units_command() {
    let t = sealed_root_late_links();
    let h = Heir::of(t);
    let ko = key(&h, Who::Operator);
    let dest = h.dest("several");
    let clean = h.dest("clean");
    let _w = (Writable(dest.clone()), Writable(clean.clone()));
    let o = h.run(&["--restore", "--key", &ko, "--all", "--to", dstr(&clean)]);
    assert_eq!(o.code, 0, "{}", o.all());
    let at = dest.join(heir::UNIT_B);
    tar_killed_once(&h, &at, "head -c 320000");
    let o = h.run(&["--restore", "--key", &ko, "--all", "--to", dstr(&dest)]);
    assert!(h.fired("tar-killed") > 0, "{}", o.all());
    assert_eq!(o.code, 1, "{}", o.all());
    assert_eq!(mode_of(&at.join("inner")), 0o700, "control");
    let cmd = printed_command(&o);
    let o = run_printed(&h, &cmd, &ko);
    assert_eq!(o.code, 0, "{cmd}: {}", o.all());
    assert_eq!(folders_of(&at), folders_of(&clean.join(heir::UNIT_B)));
    assert_restored_files(t, &at);
}

/// Start a run that goes on from the list, and stop it by `sig` to its whole
/// group while it reads a later slice, the folder made and files in it.
/// Returns the folder's mode as the run left it.
fn continued_and_stopped(t: &Tape, h: &Heir, dest: &std::path::Path, sig: &str) -> u32 {
    let kb = key(h, Who::TenantB);
    let (_, slices) = restored_short(t, h, dest);
    let held = faults::held_read(slices[slices.len() - 2]);
    let args = ["--restore", "--key", &kb, "--to", dstr(dest)];
    let mut r = h.spawn_group(&args, &held.env());
    held.wait(h, &mut r);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !dest.join("inner/mid-0.dat").exists() {
        assert!(std::time::Instant::now() < until, "{sig}: {}", r.text());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(mode_of(&dest.join("inner")), 0o700, "{sig}, control");
    if sig == "KILL" {
        r.signal_group(sig);
    } else {
        r.send(sig, true);
    }
    held.release(h);
    r.finish();
    mode_of(&dest.join("inner"))
}

/// r29-2, r29-3: a run that goes on from the list, stopped by Ctrl-C, a
/// hang-up or a TERM to the whole group: tar is not killed by it, and sets the
/// folders it was given as its input ends. Killed whole (KILL to the group: no
/// way out runs), it leaves the folder at 0700, but on the list. Either way
/// the next run is complete with every folder as recorded.
#[test]
fn a_continuing_run_that_is_stopped_loses_no_folders_mode() {
    let t = sealed_root_late_links();
    for sig in ["INT", "HUP", "TERM", "KILL"] {
        let h = Heir::of(t);
        let kb = key(&h, Who::TenantB);
        let dest = h.dest("stopped");
        let _w = (Writable(dest.clone()), Writable(h.dest("clean")));
        let left = continued_and_stopped(t, &h, &dest, sig);
        let want = folders_of(&h.dest("clean"));
        let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&dest)]);
        assert_eq!(o.code, 0, "{sig}: {}", o.all());
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{sig}: {}", o.all());
        let got = folders_of(&dest);
        for d in ["inner", "dir\\one"] {
            assert_eq!(got[d], want[d], "{sig}: {d}: {}", o.all());
        }
        assert_eq!(got["."].0, 0o555, "{sig}: the root");
        assert_restored_files(t, &dest);
        let set = if sig == "KILL" {
            0o700
        } else {
            want["inner"].0
        };
        assert_eq!(left, set, "{sig}: as the stopped run left it");
    }
}

/// r29-5: one unit restored alone into its place under a unit whose root is
/// recorded read-only (tv/s01 under tv): the folder that cannot be written is
/// named, with the way out.
#[test]
fn a_to_that_cannot_be_made_names_the_folder_that_is_read_only() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    let h = Heir::of(two());
    let kb = key(&h, Who::TenantB);
    let tv = h.dest("tv");
    let _w = Writable(tv.clone());
    set_mode(&tv, 0o555);
    for below in ["s01", "s01/disc1"] {
        let to = tv.join(below);
        let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&to)]);
        assert_eq!(o.code, 1, "{}", o.all());
        assert!(
            o.stderr.contains(&format!(
                "FATAL: cannot create --to {} in {}: the folder is not writable by this user, so give another --to, or make it writable first (chmod u+wx, by its owner).",
                to.display(),
                tv.display()
            )),
            "{}",
            o.all()
        );
        assert_eq!(h.dd_reads(), Vec::<usize>::new(), "{}", o.all());
        assert_eq!(mode_of(&tv), 0o555);
    }
}

/// What tar_unset says of GNU tar, of the host's: with its input still open, a
/// folder is at 0700 and a link whose target holds `..` or begins with `/` is
/// an empty file; when the input ends, both are as recorded.
#[test]
fn gnu_tar_finishes_folders_and_some_links_as_it_ends() {
    let tar = heir::host_tool("tar").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let o = std::process::Command::new("bash")
        .args([
            "-euc",
            "mkdir -p s/d o; chmod 755 s/d; echo x >s/d/f; ln -s ../f s/d/up; ln -s /f s/d/abs; ln -s f s/d/in; echo z >s/last\n\
             \"$1\" -C s --format=pax --no-recursion -b1 -cf a.tar ./d ./d/f ./d/up ./d/abs ./d/in ./last\n\
             mkfifo p; \"$1\" -x -f - -b1 -C o -p --delay-directory-restore <p & t=$!\n\
             exec 4>p; head -c -1024 a.tar >&4\n\
             n=0; until [ -s o/last ] || [ $n -ge 300 ]; do sleep 0.1; n=$((n + 1)); done\n\
             look() { stat -c '%F %a' o/d; for l in up abs in; do stat -c '%F' o/d/$l; done; }\n\
             look; exec 4>&-; wait $t; look",
            "bash",
        ])
        .arg(&tar)
        .current_dir(dir.path())
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .collect::<Vec<_>>(),
        [
            "directory 700",
            "regular empty file",
            "regular empty file",
            "symbolic link",
            "directory 755",
            "symbolic link",
            "symbolic link",
            "symbolic link",
        ]
    );
}

/// r29-8: a link is there when it is a link, whether its target is or not. The
/// unit's links restored whole and then judged again: a run that goes on from
/// a list feeds those it names, there or not, an empty file in the place of
/// one is replaced without --overwrite, and --path gives each back.
#[test]
fn a_link_is_present_when_it_is_a_link_whatever_its_target() {
    let t = sealed_root_late_links();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("links");
    let _w = Writable(dest.clone());
    let args = ["--restore", "--key", &kb, "--to", dstr(&dest)];
    let o = h.run(&args);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_links_whole(&dest);
    let list = dest.join(".tapectl-damaged-files.txt");
    let head = {
        // The list's own first line, from a run that leaves one.
        let other = h.dest("short");
        let _w = Writable(other.clone());
        let of = |name: &str| t.units.iter().find(|u| u.name == name).unwrap().slices;
        let last = t.slice_positions()[of(heir::UNIT_A) + of(heir::UNIT_B) - 1];
        h.flip(last, 4000);
        let o = h.run(&["--restore", "--key", &kb, "--to", dstr(&other)]);
        assert_eq!(o.code, 1, "{}", o.all());
        h.flip(last, 4000);
        let text = std::fs::read_to_string(other.join(".tapectl-damaged-files.txt")).unwrap();
        text.lines().next().unwrap().to_string()
    };
    let named: String = heir::LATE_LINKS
        .iter()
        .map(|l| format!("{}\n", l.0))
        .collect();
    let give = |dest: &std::path::Path| {
        set_mode(dest, 0o755);
        std::fs::write(&list, format!("{head}\n{named}")).unwrap();
    };
    // Every one is a link, and the list names it: whose link it is nothing
    // says, so each is fed again (r30-5) and is present after it, the
    // dangling one included.
    give(&dest);
    let o = h.run(&args);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_links_whole(&dest);
    assert!(!list.exists());
    // Empty files in their places are replaced; so are links that are gone.
    for gone in [false, true] {
        give(&dest);
        for (path, _) in heir::LATE_LINKS {
            std::fs::remove_file(dest.join(path)).unwrap();
            if !gone {
                std::fs::write(dest.join(path), b"").unwrap();
            }
        }
        let o = h.run(&args);
        assert_eq!(o.code, 0, "{gone}: {}", o.all());
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{gone}: {}", o.all());
        assert_links_whole(&dest);
        assert!(!list.exists(), "{gone}");
    }
    // Named, over what is there.
    let one = h.dest("named");
    for over in [false, true] {
        let mut args = vec![
            "--restore",
            "--key",
            &kb,
            "--to",
            dstr(&one),
            "--unit",
            heir::UNIT_B,
        ];
        for (path, _) in heir::LATE_LINKS {
            args.extend(["--path", path]);
        }
        if over {
            for (path, _) in heir::LATE_LINKS {
                std::fs::remove_file(one.join(path)).unwrap();
                std::fs::write(one.join(path), b"").unwrap();
            }
            args.push("--overwrite");
        }
        let o = h.run(&args);
        assert_eq!(o.code, 0, "{over}: {}", o.all());
        for (path, target) in heir::LATE_LINKS {
            assert_eq!(
                std::fs::read_link(one.join(path)).unwrap(),
                std::path::Path::new(target),
                "{over}: {path}"
            );
        }
    }
}

/// r30-3, r30-5: a unit restored with --overwrite over another version, whose
/// link of the same name has another target, by a tar that is killed before it
/// came to that link and to a FIFO. Both are NOT SET, never NOT MADE (it is no
/// matter of the file system), and the next run does not take the old link for
/// the recorded one.
#[test]
fn another_versions_link_is_replaced_after_a_tar_that_was_killed() {
    use std::os::unix::fs::FileTypeExt;
    let h = Heir::of(sealed_root_late_links());
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("over");
    let _w = Writable(dest.clone());
    let args = ["--restore", "--key", &kb, "--to", dstr(&dest)];
    let o = h.run(&args);
    assert_eq!(o.code, 0, "{}", o.all());
    set_mode(&dest, 0o755);
    let (up, pipe) = (dest.join("inner/up"), dest.join(heir::LATE_PIPE));
    std::fs::remove_file(&up).unwrap();
    std::os::unix::fs::symlink("../another", &up).unwrap();
    std::fs::remove_file(&pipe).unwrap();
    // The rest of the unit fits in tar's pipe: the script gives it all, and
    // only tar knows that it did not come to the link and the FIFO.
    tar_killed_once(&h, &dest, "head -c 300000");
    let one = h.run(&[&args[..], &["--overwrite"]].concat());
    assert!(h.fired("tar-killed") > 0, "{}", one.all());
    assert_eq!(one.code, 1, "{}", one.all());
    let old = std::fs::read_link(&up).unwrap();
    assert_eq!(old, std::path::Path::new("../another"), "control");
    assert!(!pipe.exists(), "control");
    let two = h.run(&args);
    let mut bad = Vec::new();
    if one.all().contains("NOT MADE") {
        bad.push(format!("the FIFO is said NOT MADE: {}", one.all()));
    }
    let now = std::fs::read_link(&up).unwrap();
    if now != std::path::Path::new("../notes.txt") {
        bad.push(format!("the link is still {now:?}: {}", two.all()));
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert_eq!(two.code, 0, "{}", two.all());
    assert!(two.stdout.contains("RESTORE COMPLETE"), "{}", two.all());
    assert_links_whole(&dest);
    let m = std::fs::symlink_metadata(&pipe).unwrap();
    assert!(m.file_type().is_fifo(), "{m:?}");
}

/// r30-6: the second name of a symbolic link, named alone, cannot be made: tar
/// names the first, and the script says to give that too, which works.
#[test]
fn a_second_name_of_a_link_named_alone_says_to_name_the_first() {
    let h = Heir::of(sealed_root_late_links());
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("second");
    let [first, again, _] = heir::LATE_LINKS;
    let mut args = vec!["--restore", "--key", &kb, "--to", dstr(&dest)];
    args.extend(["--unit", heir::UNIT_B, "--path", again.0]);
    let o = h.run(&args);
    assert_eq!(o.code, 1, "{}", o.all());
    for words in [
        "inner/up'",
        "A second name of a symbolic link cannot be made alone while its first name is not here: tar's words name the first, so give that with --path too.",
    ] {
        assert!(o.all().contains(words), "{words}\n{}", o.all());
    }
    args.extend(["--path", first.0, "--overwrite"]);
    let o = h.run(&args);
    assert_eq!(o.code, 0, "{}", o.all());
    for (path, target) in [first, again] {
        let got = std::fs::read_link(dest.join(path)).unwrap();
        assert_eq!(got, std::path::Path::new(target), "{path}");
    }
}

/// r30-1: a signal that comes while the script already waits for a slow tar to
/// end: the way out waits for it too. The tar here is given most of its input
/// two seconds after the signal was sent (the test says so in `tar.signalled`,
/// however long it takes to send it on a loaded host); until then the work
/// directory is there and the root is open, and the folders and files end as
/// recorded.
#[test]
fn a_signal_while_tar_is_waited_for_does_not_run_the_way_out_before_it() {
    if running_as_root() {
        eprintln!("SKIPPED: root writes into any folder; this needs a user who is not root");
        return;
    }
    for (sig, group, status) in [("TERM", false, 143), ("INT", true, 130)] {
        let h = Heir::of(sealed_root());
        let (dest, args) = restored_sealed(&h, "waited");
        let _w = Writable(dest.clone());
        let (want, files) = (folders_of(&dest), heir::tree(&dest));
        h.reset_ops();
        let tool = |n: &str| heir::host_tool(n).unwrap().display().to_string();
        h.put_tool(
            "tar",
            &format!(
                "#!/bin/bash\ncase \"$*\" in\n  *\"-C {to} \"*)\n    {{\n      {head} -c 100000\n      {cat} >\"$FAKE_TAPE/tar.rest\"\n      echo x >\"$FAKE_TAPE/tar.input-ended\"\n      n=0; until [ -e \"$FAKE_TAPE/tar.signalled\" ] || [ $n -ge 600 ]; do {sleep} 0.1; n=$((n + 1)); done\n      {sleep} 2\n      for w in \"{to}-work\"/.tapectl-work.*; do [ ! -d \"$w\" ] || {stat} -c %a \"{to}\" >\"$FAKE_TAPE/tar.saw\"; done\n      {cat} \"$FAKE_TAPE/tar.rest\"\n    }} | {tar} \"$@\"\n    exit ;;\nesac\nexec {tar} \"$@\"\n",
                to = dest.display(),
                cat = tool("cat"),
                sleep = tool("sleep"),
                stat = tool("stat"),
                head = tool("head"),
                tar = tool("tar"),
            ),
        );
        let state = h.root.path().join("state");
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut r = h.spawn_group(&args, &[]);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !state.join("tar.input-ended").exists() {
            assert!(std::time::Instant::now() < until, "{sig}: {}", r.text());
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        r.send(sig, group);
        std::fs::write(state.join("tar.signalled"), "").unwrap();
        let o = r.finish();
        assert_eq!(o.code, status, "{sig}: {}", o.all());
        let saw = std::fs::read_to_string(state.join("tar.saw")).unwrap_or_default();
        assert_eq!(
            (saw.trim(), folders_of(&dest)),
            ("755", want),
            "{sig}: the work directory there and the root open until tar ended: {}",
            o.all()
        );
        assert!(heir::tree(&dest) == files, "{sig}: the files are whole");
    }
}
