//! RESTORE.sh, the heir's script, File 2 of every Layout 3 tape: part one, the
//! modes that read a tape and restore whole units (the plan's T4.10;
//! `docs/design/volume-format-v3.md` §7.2 to §7.4).
//!
//! The script under test is the one the tape itself holds in File 2, run whole,
//! mode by mode, the way an heir runs it, against a directory tape laid out
//! from a REAL staging and a REAL volume build (`tests/common/heir/mod.rs`).
//! `mt` and `dd` are stand-ins that drive the directory tape and log every
//! call; `age` is `examples/heir_age.rs`, built from the `age` crate; tar,
//! sha256sum, awk, gzip, xz and zstd are the host's own. Every run is under
//! `timeout`.
//!
//! The lint tests (`lint_*`) run `bash -n`, `shellcheck` and the script's awk
//! programs under gawk, mawk and BusyBox awk where each is installed; the CI
//! lint job sets `TAPECTL_REQUIRE_HEIR_TOOLS=1`, which turns a missing tool
//! into a failure (a lint that quietly did not run proves nothing).

#[path = "common/heir/mod.rs"]
mod heir;

use std::path::Path;
use std::sync::OnceLock;

use heir::faults::{self, act, out, site, when, work, Fault};
use heir::{Heir, Shape, Tape, Who, LABEL, TENANT_A, TENANT_B, UNIT_A, UNIT_B};

// ---- the tapes, built once each ----

fn two() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| Tape::build(&Shape::two()))
}

/// The same two units, ended early inside the second slice of the plan: the
/// small unit is whole, the big one has only its first slice.
fn short() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.warning_in_slice = Some(1);
        Tape::build(&shape)
    })
}

fn compressed(alg: &'static str) -> &'static Tape {
    static GZIP: OnceLock<Tape> = OnceLock::new();
    static XZ: OnceLock<Tape> = OnceLock::new();
    static ZSTD: OnceLock<Tape> = OnceLock::new();
    let cell = match alg {
        "gzip" => &GZIP,
        "xz" => &XZ,
        "zstd" => &ZSTD,
        other => panic!("no such algorithm: {other}"),
    };
    cell.get_or_init(|| Tape::build(&Shape::one(alg)))
}

/// Units whose names are equal as numbers and differ as text (#525 A4).
fn numeric() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.units = vec![
            ("7".into(), TENANT_A, false),
            ("007".into(), TENANT_A, false),
        ];
        Tape::build(&shape)
    })
}

fn optional_tools_required() -> bool {
    std::env::var("TAPECTL_REQUIRE_HEIR_TOOLS").is_ok_and(|v| v == "1")
}

/// A host tool a test needs beyond the base set: `None` (with a line saying
/// so) where it is absent, unless the lint job requires it.
fn optional_tool(name: &str) -> Option<std::path::PathBuf> {
    match heir::host_tool(name) {
        Some(p) => Some(p),
        None => {
            assert!(
                !optional_tools_required(),
                "TAPECTL_REQUIRE_HEIR_TOOLS=1 and `{name}` is not installed"
            );
            eprintln!("SKIPPED: `{name}` is not installed on this host");
            None
        }
    }
}

/// Every awk this host has: `(name, how to put it on the PATH as `awk`)`.
fn awks() -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for name in ["gawk", "mawk"] {
        if let Some(p) = optional_tool(name) {
            out.push((name, format!("exec {} \"$@\"\n", p.display())));
        }
    }
    if let Some(p) = optional_tool("busybox") {
        out.push(("busybox awk", format!("exec {} awk \"$@\"\n", p.display())));
    }
    out
}

fn put_awk(h: &Heir, body: &str) {
    h.put_tool("awk", &format!("#!/bin/sh\n{body}"));
}

fn key(h: &Heir, who: Who) -> String {
    h.key(who).to_string_lossy().into_owned()
}

/// A path as the index writes it (§1.5): a backslash is `\\\\`, a TAB `\\t`,
/// a newline `\\n`, a carriage return `\\r`.
fn escaped(path: &str) -> String {
    path.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unit_files<'a>(t: &'a Tape, name: &str) -> &'a [(String, Vec<u8>)] {
    &t.units.iter().find(|u| u.name == name).unwrap().files
}

/// The files of unit `name` restored into `dir` are exactly those it was
/// made of.
fn assert_restored(t: &Tape, name: &str, dir: &Path) {
    let got = heir::tree(dir);
    for (path, bytes) in unit_files(t, name) {
        let have = got
            .get(path)
            .unwrap_or_else(|| panic!("{path} was not restored; got {:?}", got.keys()));
        assert_eq!(have, bytes, "{path}");
    }
}

// ---- the script itself ----

/// The script on the tape is the file in the tree, byte for byte, the same on
/// every tape (§7.4): nothing is substituted into it.
#[test]
fn file_2_is_the_file_in_the_tree_byte_for_byte() {
    let tree = tapectl::volume::heir::RESTORE_SH.as_bytes();
    assert_eq!(two().script, tree);
    assert_eq!(short().script, tree);
    assert_eq!(compressed("gzip").script, tree);
    assert!(
        !String::from_utf8_lossy(tree).contains("__"),
        "no placeholder is left in the script"
    );
}

#[test]
fn lint_bash_parses_the_script() {
    let h = Heir::of(two());
    let o = std::process::Command::new("bash")
        .arg("-n")
        .arg(h.root.path().join("RESTORE.sh"))
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn lint_shellcheck_is_clean_at_warning_level() {
    let Some(shellcheck) = optional_tool("shellcheck") else {
        return;
    };
    let h = Heir::of(two());
    let o = std::process::Command::new(shellcheck)
        .args(["-S", "warning"])
        .arg(h.root.path().join("RESTORE.sh"))
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
}

/// The script's awk programs read the same under every awk this host has:
/// the whole modes run under each and give the same words (the awk
/// differences the review found: numeric-looking unit names).
#[test]
fn lint_every_awk_reads_the_modes_alike() {
    let all = awks();
    assert!(
        !all.is_empty(),
        "no awk at all on this host (gawk, mawk or busybox)"
    );
    let mut outputs: Vec<(String, String)> = Vec::new();
    for (name, body) in &all {
        let h = Heir::of(two());
        put_awk(&h, body);
        let ka = key(&h, Who::TenantA);
        let info = h.run(&["--info"]);
        assert_eq!(info.code, 0, "{name}: {}", info.all());
        let list = h.run(&["--list", "--key", &ka]);
        assert_eq!(list.code, 0, "{name}: {}", list.all());
        let dest = h.dest("out");
        let r = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
        assert_eq!(r.code, 0, "{name}: {}", r.all());
        assert_restored(two(), UNIT_A, &dest);
        let v = h.run(&["--verify"]);
        assert_eq!(v.code, 0, "{name}: {}", v.all());
        let find = h.run(&["--find-envelope", "--key", &ka]);
        // The named paths, the index modes: the same words under every awk.
        let one = h.dest("one");
        let deep = format!("inner/{UNIT_A}-deep.dat");
        let p = h.run(&[
            "--restore",
            "--key",
            &ka,
            "--to",
            one.to_str().unwrap(),
            "--unit",
            UNIT_A,
            "--path",
            &deep,
        ]);
        assert_eq!(p.code, 0, "{name}: {}", p.all());
        assert!(one.join(&deep).is_file(), "{name}");
        let hh = Heir::of(with_holders());
        put_awk(&hh, body);
        let kh = key(&hh, Who::TenantA);
        let ke = key(&hh, Who::Escrow);
        let mut index = String::new();
        for args in [
            vec!["--where", UNIT_A, "--key", &kh],
            vec!["--where", "--all", "--key", &ke],
            vec!["--find", "deep", "--key", &ke],
            vec!["--where", "nothing", "--key", &kh],
        ] {
            let o = hh.run(&args);
            assert!(o.code <= 1, "{name} {args:?}: {}", o.all());
            index.push_str(&o.stdout);
        }
        outputs.push((
            name.to_string(),
            format!(
                "{}\n{}\n{}\n{}\n{}",
                info.stdout, list.stdout, find.stdout, p.stdout, index
            ),
        ));
    }
    // The words each mode printed are the same under every awk, but for the
    // work directory's random name.
    let norm = |s: &str| {
        s.lines()
            .filter(|l| {
                !l.contains("tapectl-work")
                    && !l.contains("To restore, run:")
                    && !l.contains("into /")
                    && !l.contains("/RESTORE.sh --")
                    && !l.contains("written 20")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    for (name, out) in &outputs[1..] {
        let (a, b) = (norm(out), norm(&outputs[0].1));
        if let Some((x, y)) = a.lines().zip(b.lines()).find(|(x, y)| x != y) {
            panic!("{name} against {}: {x:?} against {y:?}", outputs[0].0);
        }
        assert_eq!(a, b, "{name} against {}", outputs[0].0);
    }
}

/// #525 A4: two units whose names are equal as numbers read as two units under
/// every awk: `--unit 7` lists, restores and checks unit 7 alone.
#[test]
fn lint_numeric_looking_unit_names_are_two_units_under_every_awk() {
    for (name, body) in awks() {
        let t = numeric();
        let h = Heir::of(t);
        put_awk(&h, &body);
        let ka = key(&h, Who::TenantA);
        let list = h.run(&["--list", "--key", &ka, "--unit", "7"]);
        assert_eq!(list.code, 0, "{name}: {}", list.all());
        assert!(list.stdout.contains("Unit 7 "), "{name}: {}", list.stdout);
        assert!(!list.stdout.contains("Unit 007"), "{name}: {}", list.stdout);
        let dest = h.dest("seven");
        let r = h.run(&[
            "--restore",
            "--key",
            &ka,
            "--to",
            dest.to_str().unwrap(),
            "--unit",
            "7",
        ]);
        assert_eq!(r.code, 0, "{name}: {}", r.all());
        assert!(r.stdout.contains("RESTORE COMPLETE"), "{name}: {}", r.all());
        assert_restored(t, "7", &dest);
        assert!(
            !dest.join(".tapectl-damaged-files.txt").exists(),
            "{name}: unit 007's files were expected under unit 7"
        );
    }
}

// ---- usage and the tool check ----

#[test]
fn an_unknown_option_a_missing_mode_and_a_missing_key_are_told_by_name() {
    let h = Heir::of(two());
    let o = h.run(&["--frobnicate"]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert!(
        o.stderr.contains("unknown option: --frobnicate"),
        "{}",
        o.stderr
    );
    let o = h.run(&[]);
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("no mode given"), "{}", o.stderr);
    let o = h.run(&["--restore", "--to", "/nowhere"]);
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("--key"), "{}", o.stderr);
    let o = h.run(&["--find-envelope"]);
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("--key"), "{}", o.stderr);
    assert!(h.ops().is_empty(), "no usage error reads the tape");
}

/// Layout 2's spellings for a second cartridge are gone (item 255, §9): each
/// is refused by name, before the tape moves, with the Layout 3 way
/// (`--paths-from`, and the prompt a unit across cartridges asks at);
/// `--scratch` is spelled `--work`.
#[test]
fn the_removed_spellings_are_refused_by_name_before_the_tape_moves() {
    let h = Heir::of(two());
    let ka = key(&h, Who::TenantA);
    for args in [
        vec![
            "--restore",
            "--key",
            &ka,
            "--to",
            "/x",
            "--slices-from",
            "/y",
        ],
        vec!["--restore", "--key", &ka, "--to", "/x", "--swap-tapes"],
        vec!["--restore", "--key", &ka, "--to", "/x", "--stream-tapes"],
        vec!["--restore", "--key", &ka, "--to", "/x", "--fill-from", "/y"],
    ] {
        let o = h.run(&args);
        assert_eq!(o.code, 2, "{args:?}: {}", o.all());
        assert!(
            o.stderr.contains("is not in this RESTORE.sh")
                && o.stderr.contains("--paths-from")
                && o.stderr.contains("prompt"),
            "{args:?}: {}",
            o.stderr
        );
    }
    assert!(h.ops().is_empty(), "a refusal reads no tape");
    let o = h.run(&["--restore", "--key", &ka, "--to", "/x", "--scratch", "/y"]);
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("--work"), "{}", o.stderr);
}

/// #449: each mode checks the tools it runs, before the tape is read: a host
/// with no `age` still reads and verifies a tape.
#[test]
fn each_mode_checks_the_tools_it_runs_and_no_others() {
    let t = two();
    let h = Heir::of(t);
    h.remove_tool("age");
    let ka = key(&h, Who::TenantA);
    for args in [
        vec!["--find-envelope", "--key", &ka],
        vec!["--list", "--key", &ka],
        vec!["--restore", "--key", &ka, "--to", "/nowhere-at-all"],
    ] {
        let o = h.run(&args);
        assert_eq!(o.code, 1, "{args:?}: {}", o.all());
        assert!(
            o.stderr.contains("missing required tool(s): age"),
            "{args:?}: {}",
            o.stderr
        );
        // HEIR-5: which age, and where one is.
        for needle in ["age must be 1.3 or later", "the Heir Kit carries one"] {
            assert!(
                o.stderr.contains(needle),
                "{args:?}: {needle}\n{}",
                o.stderr
            );
        }
    }
    assert!(
        h.ops().is_empty(),
        "the tool check is before the first tape read"
    );
    assert_eq!(h.run(&["--info"]).code, 0);
    assert_eq!(h.run(&["--verify"]).code, 0);

    let h = Heir::of(t);
    h.remove_tool("mt");
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("mt (package mt-st)"), "{}", o.stderr);
}

/// The decompressor is in the tool table for a unit that states compression,
/// and only for such a unit: refused before any slice is read, naming the
/// tool; an uncompressed unit is never asked for one.
#[test]
fn a_decompressor_is_needed_only_by_a_unit_that_states_one() {
    let t = compressed("xz");
    let h = Heir::of(t);
    h.remove_tool("xz");
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("needs the tool 'xz'") && o.stderr.contains("compressed with xz"),
        "{}",
        o.stderr
    );
    let slice_positions = t.slice_positions();
    assert!(
        h.dd_reads().iter().all(|p| !slice_positions.contains(p)),
        "no slice was read: {:?}",
        h.dd_reads()
    );
    // An uncompressed unit restores on a host with none of the three.
    let h = Heir::of(two());
    for tool in ["gzip", "xz", "zstd"] {
        h.remove_tool(tool);
    }
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.all());
}

// ---- File 0's claims ----

fn file_0_with(t: &Tape, edit: impl Fn(&str) -> String) -> Vec<u8> {
    let text = String::from_utf8_lossy(&t.files[0]).into_owned();
    let text = text.trim_end_matches('\0').to_string();
    edit(&text).into_bytes()
}

#[test]
fn another_layout_is_refused_by_name_with_its_label() {
    let t = two();
    let h = Heir::of(t);
    h.replace(
        0,
        &file_0_with(t, |s| {
            s.replace("tapectl-volume-v3", "tapectl-volume-v2")
                .replace("layout_version = 3", "layout_version = 2")
        }),
    );
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("a tapectl volume of Layout 2")
            && o.stderr.contains("magic tapectl-volume-v2")
            && o.stderr.contains(LABEL)
            && o.stderr.contains("Layout 3 only"),
        "{}",
        o.stderr
    );
    // This is a Layout 3 tape whose File 0 alone was changed, so its seal
    // marker still states Layout 3 and no feature. The refusal stays, and
    // says so: File 0 may be the damaged one, and the RESTORE.sh in this
    // tape's File 2, the script that is running, is not the way on (ADR-0012
    // item 313, DI-9). A tape whose seal marker does not vouch keeps the old
    // way on: `tests/heir_restore_s6.rs`.
    assert!(
        o.stderr.contains(
            "the seal marker at the end of this tape states layout_version = 3 and requires no feature"
        ) && o.stderr.contains("File 0 may be damaged")
            && o.stderr.contains("by the steps of File 1")
            && !o.stderr.contains("RESTORE.sh in its own File 2"),
        "{}",
        o.stderr
    );
    // Nothing but File 0 and the seal marker was read.
    assert_eq!(h.dd_reads(), vec![0, t.files.len() - 1]);
}

#[test]
fn a_tape_requiring_a_feature_is_refused_by_name_and_a_missing_magic_is_only_warned() {
    let t = two();
    let h = Heir::of(t);
    h.replace(
        0,
        &file_0_with(t, |s| {
            s.replace(
                "requires = [\"mlkem768x25519\"]",
                "requires = [\"future-thing\", \"another\"]",
            )
        }),
    );
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("File 0 requires feature(s)")
            && o.stderr.contains("future-thing another"),
        "{}",
        o.stderr
    );
    let h = Heir::of(t);
    h.replace(
        0,
        &file_0_with(t, |s| {
            s.replace("magic = \"tapectl-volume-v3\"\n", "")
                .replace("layout_version = 3\n", "")
        }),
    );
    let o = h.run(&["--info"]);
    assert_eq!(
        o.code,
        0,
        "a damaged File 0 is warned about, never a hard stop: {}",
        o.all()
    );
    assert!(
        o.stderr.contains("states no magic or no layout_version"),
        "{}",
        o.stderr
    );
}

/// `volume-format-v3.md` §1.2 (ADR-0012 item 336): this script knows
/// `mlkem768x25519`, the one feature a tape tapectl 2.2.0 writes states, and
/// reads an empty list too (a tape tapectl 2.0 or 2.1 wrote). A list that also
/// names a feature it does not know is refused, naming that feature only.
#[test]
fn the_post_quantum_feature_is_known_an_empty_list_reads_and_another_is_refused_alone() {
    const STATED: &str = "requires = [\"mlkem768x25519\"]";
    let t = two();
    let last = t.files.len() - 1;
    let file0 = String::from_utf8(file_0_with(t, |s| s.to_string())).unwrap();
    let seal = String::from_utf8_lossy(&t.files[last])
        .trim_end_matches('\0')
        .to_string();
    for (what, text) in [("File 0", &file0), ("the seal marker", &seal)] {
        assert_eq!(text.matches(STATED).count(), 1, "{what} as written: {text}");
    }

    // As written: every heir test reads such a tape; here, the restore whole.
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("pq");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);

    // An empty list in File 0 and the seal marker, as 2.0 and 2.1 wrote it.
    let h = Heir::of(t);
    h.replace(0, file0.replacen(STATED, "requires = []", 1).as_bytes());
    h.replace(last, seal.replacen(STATED, "requires = []", 1).as_bytes());
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("empty");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);

    // The known feature and an unknown one: only the unknown one is named.
    let both = "requires = [\"mlkem768x25519\", \"future-thing\"]";
    for (at, n, text) in [("File 0", 0, &file0), ("the seal marker", last, &seal)] {
        let h = Heir::of(t);
        h.replace(n, text.replacen(STATED, both, 1).as_bytes());
        let o = h.run(&["--info"]);
        assert_eq!(o.code, 1, "{at}: {}", o.all());
        assert!(
            o.stderr.contains(&format!(
                "{at} requires feature(s) this RESTORE.sh does not know: future-thing."
            )),
            "{at}: {}",
            o.stderr
        );
        assert!(
            !o.stderr.contains("know: mlkem768x25519"),
            "{at}: {}",
            o.stderr
        );
    }
}

// ---- the age a post-quantum tape needs (ADR-0012 item 336) ----

/// An `age` in front of the stand-in that answers `--version` with `version`
/// (a line of its own; "" prints nothing) and runs the stand-in for anything
/// else.
fn age_saying(h: &Heir, version: &str) {
    let real = heir::heir_age_binary();
    h.put_tool(
        "age",
        &format!(
            "#!/bin/bash\nif [ \"${{1:-}}\" = --version ]; then printf '%s\\n' '{version}'; exit 0; fi\nexec {} \"$@\"\n",
            real.display()
        ),
    );
}

/// What the refusal of an age too old to read a post-quantum tape names.
fn assert_age_refused(h: &Heir, o: &heir::Out, version: &str) {
    let age = h.bin().join("age");
    assert_eq!(o.code, 1, "{version}: {}", o.all());
    for needle in [
        format!(
            "the age this script runs is version {version} ({})",
            age.display()
        ),
        "this tape's files are sealed to post-quantum keys (File 0 requires mlkem768x25519), \
         which only age 1.3 or later can read"
            .to_string(),
        "the `age` in the Heir Kit, beside the Heir Kit's RESTORE.sh".to_string(),
        "https://github.com/FiloSottile/age/releases".to_string(),
        "a release of 1.3.0 or later".to_string(),
        "Nothing of this tape's envelopes or slices has been read.".to_string(),
    ] {
        assert!(
            o.stderr.contains(&needle),
            "{version}: {needle}\n{}",
            o.stderr
        );
    }
}

/// RESTORE.sh asks the `age` it runs for its version before it runs it on
/// anything of a tape that requires `mlkem768x25519`, and refuses one older
/// than 1.3, naming the version and the path, before any envelope or slice is
/// read and leaving no work directory. 1.3.0 and 1.3.2 pass.
#[test]
fn an_age_older_than_1_3_is_refused_by_name_before_anything_it_would_decrypt_is_read() {
    let t = two();
    let last = t.files.len() - 1;
    for version in ["1.2.1", "v1.2.1"] {
        let h = Heir::of(t);
        age_saying(&h, version);
        let ka = key(&h, Who::TenantA);
        let dest = h.dest("out");
        let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
        assert_age_refused(&h, &o, version.trim_start_matches('v'));
        // File 0, the front index and the seal marker, and nothing after.
        let reads = h.dd_reads();
        assert!(
            reads.iter().all(|&n| n <= 3 || n == last),
            "{version}: no envelope or slice is read: {reads:?}"
        );
        assert!(reads.contains(&0) && reads.contains(&3), "{reads:?}");
        assert!(
            std::fs::read_dir(&dest)
                .map(|d| d.count() == 0)
                .unwrap_or(true),
            "{version}: no work directory and nothing else is left in --to"
        );
        // Every mode that runs age asks first; --info runs none and does not.
        for args in [
            vec!["--find-envelope", "--key", &ka],
            vec!["--list", "--key", &ka],
            vec!["--where", "--all", "--key", &ka],
        ] {
            let o = h.run(&args);
            assert_age_refused(&h, &o, version.trim_start_matches('v'));
        }
        let o = h.run(&["--info"]);
        assert_eq!(o.code, 0, "{version}: {}", o.all());
        assert!(!o.stderr.contains("age 1.3"), "{}", o.stderr);
    }

    for version in ["v1.3.0", "v1.3.2", "1.3.2"] {
        let h = Heir::of(t);
        age_saying(&h, version);
        let ka = key(&h, Who::TenantA);
        let dest = h.dest("out");
        let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
        assert_eq!(o.code, 0, "{version}: {}", o.all());
        assert!(!o.stderr.contains("age 1.3"), "{version}: {}", o.stderr);
        assert_restored(t, UNIT_A, &dest);
    }
}

/// How RESTORE.sh reads `age --version` (ADR-0012 item 336): the first word
/// of the first line, a leading `v` dropped, major and minor compared as
/// numbers. Only a version that parses and is below 1.3 is refused; one that
/// does not parse is warned about, naming it, and the run goes on.
#[test]
fn the_age_version_parse_refuses_only_a_parsed_version_below_1_3() {
    let t = two();
    let refused = [
        "1.2.1",
        "v1.2.1",
        "v1.0.0",
        "v1.0.0-rc.1",
        "0.11.1",
        "v1.2.99",
    ];
    let passed = ["v1.3.0", "1.3.2", "v1.3.0-rc.1", "v1.10.0", "v2.0.0"];
    let unread = ["(devel)", "", "rage 0.11.1", "1", "vX.Y"];
    for version in refused.iter().chain(&passed).chain(&unread) {
        let h = Heir::of(t);
        age_saying(&h, version);
        let ka = key(&h, Who::TenantA);
        let o = h.run(&["--find-envelope", "--key", &ka]);
        if refused.contains(version) {
            assert_age_refused(&h, &o, version.trim_start_matches('v'));
            continue;
        }
        assert_eq!(o.code, 0, "{version:?}: {}", o.all());
        assert!(
            o.stdout.contains("The key opens"),
            "{version:?}: {}",
            o.stdout
        );
        let warned = o.stderr.contains("gives a version this script cannot read");
        assert_eq!(
            warned,
            unread.contains(version),
            "{version:?}: {}",
            o.stderr
        );
        if warned {
            for needle in [
                format!("('{version}')"),
                "it cannot read the files: it refuses a post-quantum key file as \"unknown identity type\", \
                 as any age does a key line not typed as the paper shows it (in capitals, starting \
                 AGE-SECRET-KEY-PQ-1)"
                    .to_string(),
                "https://github.com/FiloSottile/age/releases".to_string(),
            ] {
                assert!(
                    o.stderr.contains(&needle),
                    "{version:?}: {needle}\n{}",
                    o.stderr
                );
            }
        }
    }
}

/// A tape that requires nothing (tapectl 2.0 and 2.1 wrote it) gets no age
/// check from the tape: an age reporting 1.2.1 reads it, with no word about
/// age, when the key given is not post-quantum (`tests/recorded_tape.rs`
/// holds that on the recorded 2.0.0 tape and its X25519 keys). This harness's
/// keys are post-quantum, and a post-quantum key file asks the age its
/// version all the same (HEIR-1, ADR-0012 item 339): the refusal names the
/// key file. An age that says 1.3.2 reads it with no word about age.
#[test]
fn a_tape_that_requires_nothing_is_read_with_any_age_and_no_check() {
    const STATED: &str = "requires = [\"mlkem768x25519\"]";
    let t = two();
    let last = t.files.len() - 1;
    let file0 = String::from_utf8(file_0_with(t, |s| s.to_string())).unwrap();
    let seal = String::from_utf8_lossy(&t.files[last])
        .trim_end_matches('\0')
        .to_string();
    let h = Heir::of(t);
    h.replace(0, file0.replacen(STATED, "requires = []", 1).as_bytes());
    h.replace(last, seal.replacen(STATED, "requires = []", 1).as_bytes());
    age_saying(&h, "v1.3.2");
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
    assert!(
        !o.stderr.contains("post-quantum") && !o.stderr.contains("age 1.3"),
        "{}",
        o.stderr
    );
    age_saying(&h, "1.2.1");
    let dest = h.dest("out-old-age");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!(
            "the key file '{ka}' holds a post-quantum key (AGE-SECRET-KEY-PQ-1...), which only age 1.3 or later can read"
        )) && o.stderr.contains("version 1.2.1"),
        "{}",
        o.stderr
    );

    // File 0 states no feature and the seal marker states it: the check is
    // made, and names the seal marker.
    let h = Heir::of(t);
    h.replace(0, file0.replacen(STATED, "requires = []", 1).as_bytes());
    age_saying(&h, "1.2.1");
    let ka = key(&h, Who::TenantA);
    let o = h.run(&["--find-envelope", "--key", &ka]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("(the seal marker requires mlkem768x25519)")
            && o.stderr.contains("version 1.2.1"),
        "{}",
        o.stderr
    );
}

// ---- a key file age cannot read (HEIR-1, ADR-0012 item 339) ----

/// The key line of `who`'s key file (the one line that is not a comment).
fn key_line(h: &Heir, who: Who) -> String {
    let text = std::fs::read_to_string(h.key(who)).unwrap();
    text.lines()
        .find(|l| l.starts_with("AGE-SECRET-KEY-PQ-1"))
        .unwrap_or_else(|| panic!("no post-quantum key line in {}", h.key(who).display()))
        .to_string()
}

/// Write a key file of `text` beside the harness's keys; its path.
fn bad_key(h: &Heir, name: &str, text: &str) -> String {
    let p = h.root.path().join("keys").join(name);
    std::fs::write(&p, text).unwrap();
    p.to_string_lossy().into_owned()
}

/// The key line of TenantA's key with the character at `at` changed to
/// another letter of the same case: a character miscopied from paper.
fn miscopied(line: &str, at: usize) -> String {
    let mut b = line.as_bytes().to_vec();
    b[at] = if b[at] == b'Q' { b'P' } else { b'Q' };
    String::from_utf8(b).unwrap()
}

/// What the stop for a key file age cannot read says, and does not say.
fn assert_key_file_fault(o: &heir::Out, file: &str, age_words: &str, what: &str) {
    assert_eq!(o.code, 1, "{what}: {}", o.all());
    for needle in [
        format!("FATAL: age cannot read the key file '{file}'"),
        "age says: ".to_string(),
        age_words.to_string(),
        "This is about the key file, not the tape".to_string(),
        "age --version".to_string(),
        "1.3 or later".to_string(),
        "typed exactly as the paper shows it, in capitals, starting AGE-SECRET-KEY-PQ-1"
            .to_string(),
    ] {
        assert!(
            o.stderr.contains(&needle),
            "{what}: {needle:?}\n{}",
            o.stderr
        );
    }
    for never in [
        "DAMAGED",
        "another copy",
        "Another copy",
        "matched the envelope",
    ] {
        assert!(!o.all().contains(never), "{what}: {never:?}\n{}", o.all());
    }
    assert_eq!(
        o.stderr.matches("FATAL").count(),
        1,
        "{what}: one stop\n{}",
        o.stderr
    );
}

/// HEIR-1: age reads every key file before the file it decrypts, so a key
/// file it cannot read is a fault in that file, not envelope damage. A key
/// typed in lowercase, one with a character miscopied, and an empty file each
/// stop the run once, naming the file and age's words, and never call an
/// envelope damaged or send the heir to another copy. A good key beside a bad
/// one is the same stop (age itself stops at the bad file, whatever the
/// order), naming the bad one. The fake age says what Go age 1.3.2 says
/// (`examples/heir_age.rs`).
#[test]
fn a_key_file_age_cannot_read_is_named_and_never_called_envelope_damage() {
    let t = two();
    let h = Heir::of(t);
    let good = key(&h, Who::TenantA);
    let line = key_line(&h, Who::TenantA);
    let lower = bad_key(&h, "lower.key", &format!("{}\n", line.to_lowercase()));
    let miscopy = bad_key(&h, "miscopy.key", &format!("{}\n", miscopied(&line, 40)));
    let empty = bad_key(&h, "empty.key", "");
    for (file, words, keys) in [
        (
            &lower,
            "error at line 1: unknown identity type",
            vec![lower.as_str()],
        ),
        (
            &miscopy,
            "error at line 1: malformed secret key",
            vec![miscopy.as_str()],
        ),
        (&empty, "no identities found", vec![empty.as_str()]),
        (
            &miscopy,
            "error at line 1: malformed secret key",
            vec![good.as_str(), miscopy.as_str()],
        ),
        (
            &lower,
            "error at line 1: unknown identity type",
            vec![lower.as_str(), good.as_str()],
        ),
    ] {
        let mut args = vec!["--restore"];
        for k in &keys {
            args.extend(["--key", k]);
        }
        let dest = h.dest("out");
        args.extend(["--to", dest.to_str().unwrap()]);
        let o = h.run(&args);
        assert_key_file_fault(&o, file, words, &format!("{keys:?}"));
        assert!(heir::tree(&dest).is_empty(), "{keys:?}: nothing restored");
        let mut args = vec!["--find-envelope"];
        for k in &keys {
            args.extend(["--key", k]);
        }
        let o = h.run(&args);
        assert_key_file_fault(&o, file, words, &format!("--find-envelope {keys:?}"));
    }
    // The good key alone still opens the tape.
    let dest = h.dest("out-good");
    let o = h.run(&["--restore", "--key", &good, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
}

/// HEIR-1: a key file that holds a post-quantum key line asks the age its
/// version even where neither File 0 nor the seal marker reads (DI-1's
/// path, where nothing of the tape says it requires mlkem768x25519): an age
/// older than 1.3 is named, never left to call every envelope damaged.
#[test]
fn a_post_quantum_key_file_asks_the_age_its_version_when_file_0_and_the_seal_do_not_read() {
    let t = two();
    let last = t.files.len() - 1;
    let h = Heir::of(t);
    std::fs::write(h.root.path().join("files").join(".fail.0"), "").unwrap();
    std::fs::write(
        h.root.path().join("files").join(format!(".fail.{last}")),
        "",
    )
    .unwrap();
    age_saying(&h, "1.2.1");
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 1, "{}", o.all());
    for needle in [
        format!("the key file '{ka}' holds a post-quantum key (AGE-SECRET-KEY-PQ-1...), which only age 1.3 or later can read"),
        "the age this script runs is version 1.2.1".to_string(),
        "Nothing of this tape's envelopes or slices has been read.".to_string(),
    ] {
        assert!(o.stderr.contains(&needle), "{needle}\n{}", o.stderr);
    }
    assert!(!o.all().contains("DAMAGED"), "{}", o.all());
    assert!(heir::tree(&dest).is_empty());
}

/// The real Go `age` (1.3 or later, when one is on PATH) refuses a key file
/// in the words RESTORE.sh reads as a fault in that file: run under the real
/// age, a lowercase key and a miscopied one each stop the run naming the file
/// and age's own words (`unknown identity type`, `invalid checksum`), and the
/// good key opens the harness's tape. Skips without such an age, and fails
/// under `TAPECTL_REQUIRE_HEIR_TOOLS=1`.
#[test]
fn under_the_real_age_a_key_file_it_cannot_read_is_named_as_such() {
    let Some(real) = real_age_1_3() else {
        return;
    };
    let t = two();
    let h = Heir::of(t);
    h.link_tool("age", &real);
    let good = key(&h, Who::TenantA);
    let line = key_line(&h, Who::TenantA);
    let lower = bad_key(&h, "lower.key", &format!("{}\n", line.to_lowercase()));
    let miscopy = bad_key(&h, "miscopy.key", &format!("{}\n", miscopied(&line, 40)));
    for (file, words) in [
        (&lower, "error at line 1: unknown identity type"),
        (
            &miscopy,
            "error at line 1: malformed secret key: invalid checksum",
        ),
    ] {
        let o = h.run(&["--find-envelope", "--key", &good, "--key", file]);
        assert_key_file_fault(&o, file, words, &format!("real age, {file}"));
    }
    let o = h.run(&["--find-envelope", "--key", &good]);
    assert_eq!(o.code, 0, "real age, the good key: {}", o.all());
    assert!(o.stdout.contains("The key opens"), "{}", o.stdout);
}

/// A real Go `age` 1.3 or later on PATH; `None` (with a line saying so)
/// where there is none, unless `TAPECTL_REQUIRE_HEIR_TOOLS=1`.
fn real_age_1_3() -> Option<std::path::PathBuf> {
    let why = match heir::host_tool("age") {
        None => "no `age` is on PATH".to_string(),
        Some(age) => {
            let out = std::process::Command::new(&age).arg("--version").output();
            let text = out
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let word = text.split_whitespace().next().unwrap_or("");
            let word = word.strip_prefix('v').unwrap_or(word);
            let mut parts = word.split('.');
            let major: Option<u64> = parts.next().and_then(|m| m.parse().ok());
            let minor: Option<u64> = parts.next().and_then(|m| {
                m.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok()
            });
            match (major, minor) {
                (Some(a), Some(b)) if (a, b) >= (1, 3) => {
                    eprintln!("the real age: {} ({text})", age.display());
                    return Some(age);
                }
                _ => format!(
                    "the `age` on PATH ({}) says {text:?}, not 1.3 or later",
                    age.display()
                ),
            }
        }
    };
    assert!(
        !optional_tools_required(),
        "TAPECTL_REQUIRE_HEIR_TOOLS=1 and no real age 1.3 or later: {why}"
    );
    eprintln!("SKIPPED: the real-age check: {why}. Put Go age 1.3 or later on PATH to run it.");
    None
}

// ---- --info ----

#[test]
fn info_names_the_tape_its_files_and_its_full_seal_and_rewinds_once() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    let s = &o.stdout;
    assert!(s.contains(&format!("Tape: {LABEL}")), "{s}");
    assert!(s.contains("Layout 3"), "{s}");
    assert!(
        s.contains("the tape is complete, every planned file is on it"),
        "{s}"
    );
    assert!(s.contains("The seal binds the front index"), "{s}");
    for e in &t.entries {
        assert!(s.contains(&e.type_label), "{} in {s}", e.type_label);
    }
    // The tape is read forward from one rewind: File 0, File 3 (spaced to by
    // filemarks), then the seal at end of data, and nothing behind it.
    assert_eq!(h.count_ops("mt rewind"), 1, "{:?}", h.ops());
    assert_eq!(h.dd_reads(), vec![0, 3, t.files.len() - 1], "{:?}", h.ops());
}

#[test]
fn info_on_a_short_tape_says_where_it_ended_and_names_the_planned_files_not_on_it() {
    let t = short();
    assert!(matches!(
        t.ending,
        tapectl::volume::session::Ending::Short { .. }
    ));
    let h = Heir::of(t);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    let ended = t.ended_after();
    assert!(
        o.stdout
            .contains(&format!("ended EARLY, after file {ended}")),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout
            .contains(&format!("NOT ON TAPE  files {} to ", ended + 1))
            && o.stdout.contains("(planned; the tape ended after file"),
        "{}",
        o.stdout
    );
    // The seal is the file after the last data slice, and nothing past it
    // was asked of the tape.
    assert!(
        h.dd_reads().iter().all(|p| *p <= ended + 1),
        "{:?}",
        h.dd_reads()
    );
}

/// #596 C-2: an unsealed tape's last file is a data slice, up to GiBs. The
/// seal read of it is capped at 64 MiB, four times what the seal is allowed
/// (SEAL_ALLOWANCE_BYTES, 16 MiB; volume-format-v3.md 5.2 W8): `dd` is asked
/// for no more blocks than that, and the stripped copy is made from that read
/// alone.
#[test]
fn the_seal_read_of_an_unsealed_tape_is_capped() {
    let t = two();
    let h = Heir::of(t);
    let last = t.files.len() - 1;
    h.cut_after(last);
    // The last file is now a slice of 20 MiB (a real one is GiBs).
    h.replace(last - 1, &vec![b'A'; 20 * 1024 * 1024]);
    let o = h.run(&["--info"]);
    assert!(o.stderr.contains("read as unsealed"), "{}", o.all());
    let counts = std::fs::read_to_string(h.root.path().join("state/dd.counts"))
        .unwrap_or_else(|_| panic!("the seal read was not capped: {}", o.all()));
    let asked: Vec<usize> = counts
        .lines()
        .filter_map(|l| l.strip_prefix(&format!("{} ", last - 1)))
        .map(|n| n.parse().unwrap())
        .collect();
    assert!(
        !asked.is_empty(),
        "no capped read of the last file: {counts}"
    );
    for n in asked {
        assert!(
            n * 524_288 <= 64 * 1024 * 1024,
            "{n} blocks is more than a seal can be"
        );
    }
}

#[test]
fn a_tape_with_no_seal_reads_as_unsealed() {
    let t = two();
    let h = Heir::of(t);
    h.cut_after(t.files.len() - 1);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("Seal marker: NOT FOUND"), "{}", o.stdout);
    assert!(o.stderr.contains("read as unsealed"), "{}", o.stderr);
    // --verify on it verifies what is there and says that is not completeness.
    let o = h.run(&["--verify"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("VERIFY INCOMPLETE"), "{}", o.stdout);
}

#[test]
fn the_seal_is_found_at_end_of_data_when_file_0_points_elsewhere_and_gnu_mt_is_named() {
    let t = two();
    let h = Heir::of(t);
    // GNU mt spells end of data `eom`, and cannot set the block size.
    let o = h.run_with(&["--info"], &[("FAKE_MT_GNU", "1")]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr.contains("is not mt-st") && o.stderr.contains("cannot set the block size"),
        "{}",
        o.stderr
    );
    assert!(
        h.count_ops("mt eom") >= 1 || h.count_ops("mt eod") >= 1,
        "{:?}",
        h.ops()
    );
    let h = Heir::of(t);
    let o = h.run_with(&["--info"], &[("FAKE_MT_SETBLK_FAILS", "1")]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("mt-st itself refused, so the device is the problem"),
        "{}",
        o.stderr
    );
}

// ---- --verify ----

#[test]
fn verify_passes_a_full_tape_with_no_key_and_reads_it_forward_once() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run(&["--verify"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("VERIFY PASSED"), "{}", o.stdout);
    assert_eq!(
        o.stdout.matches("PASS ").count(),
        t.files.len(),
        "every file of the tape has a PASS line: {}",
        o.stdout
    );
    let reads = h.dd_reads();
    // One rewind to start, and one back from the seal at end of data; the
    // verification between them reads every file forward, in order.
    assert_eq!(h.count_ops("mt rewind"), 2, "{:?}", h.ops());
    let walk = &reads[3..];
    assert!(walk.windows(2).all(|w| w[0] < w[1]), "{reads:?}");
    for p in 0..t.files.len() {
        assert!(reads.contains(&p), "file {p} was never read: {reads:?}");
    }
}

#[test]
fn verify_on_a_short_tape_hashes_what_is_on_it_and_names_the_rest_not_on_tape() {
    let t = short();
    let h = Heir::of(t);
    let o = h.run(&["--verify"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("VERIFY PASSED"), "{}", o.stdout);
    assert_eq!(o.stdout.matches("NOT ON TAPE").count(), 1, "{}", o.stdout);
    assert!(
        h.dd_reads().iter().all(|p| *p <= t.ended_after() + 1),
        "R3: nothing past the end is read: {:?}",
        h.dd_reads()
    );
}

#[test]
fn verify_names_the_file_that_differs_and_exits_nonzero() {
    let t = two();
    let h = Heir::of(t);
    let slice = t.slice_positions()[1];
    h.flip(slice, 100);
    let o = h.run(&["--verify"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains(&format!("FAIL  {slice:4}  data_slice")),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("VERIFY FAILED: 1 file(s)"),
        "{}",
        o.stdout
    );
}

#[test]
fn a_front_index_the_seal_does_not_bind_is_named() {
    let t = two();
    let h = Heir::of(t);
    // A byte of File 3's header text: still a consistent map, another hash.
    h.flip(3, 10);
    let o = h.run(&["--verify"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains("the seal marker binds another hash"),
        "{}",
        o.stdout
    );
}

// ---- --find-envelope ----

#[test]
fn find_envelope_with_a_tenant_key_shows_that_tenants_units_only() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains(UNIT_A), "{}", o.stdout);
    assert!(!o.stdout.contains(UNIT_B), "{}", o.stdout);
    // One unit: the closing line restores it with --all.
    assert!(
        o.stdout.contains("--restore --key KEY --to DIR --all"),
        "{}",
        o.stdout
    );
}

/// #525 A5: with more than one unit the closing line names --unit or --all,
/// never a command that refuses.
#[test]
fn find_envelope_with_the_escrow_key_lists_every_unit_and_closes_with_a_command_that_works() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run(&["--find-envelope", "--key", &key(&h, Who::Escrow)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains(UNIT_A) && o.stdout.contains(UNIT_B),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("--unit NAME") && o.stdout.contains("--all"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("The key opens the envelope at file"),
        "{}",
        o.stdout
    );
}

#[test]
fn a_key_that_is_not_a_recipient_opens_nothing_and_says_so() {
    let t = two();
    let h = Heir::of(t);
    let (_dir, other) = tempfile_key();
    let o = h.run(&["--find-envelope", "--key", other.to_str().unwrap()]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("no envelope on this tape")
            && o.stderr.contains("opens with the key given"),
        "{}",
        o.stderr
    );
    assert!(
        !o.stderr.contains("DAMAGED"),
        "a wrong key is not damage: {}",
        o.stderr
    );
    let h = Heir::of(t);
    let o = h.run(&["--find-envelope", "--key", "/no/such/key"]);
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("does not exist or cannot be read"),
        "{}",
        o.stderr
    );
    assert!(
        h.ops().is_empty(),
        "the missing key is told before the tape is read"
    );
}

/// A key file for no recipient of the tape, in a directory the caller holds
/// (review 15 PR3-2: it used to be leaked).
fn tempfile_key() -> (tempfile::TempDir, std::path::PathBuf) {
    use age::secrecy::ExposeSecret;
    let id = age::pq::Identity::generate();
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("other.key");
    std::fs::write(&p, format!("{}\n", id.to_string().expose_secret())).unwrap();
    (dir, p)
}

/// The `age` stand-in reads both kinds of identity by their prefix, as Go
/// `age` 1.3 and later does (ADR-0012 item 336): an X25519 file and a
/// post-quantum (mlkem768x25519) one each decrypt with their own key file,
/// and a key for neither is age's "no identity matched", the words
/// RESTORE.sh's `not_a_recipient` reads.
#[test]
fn the_age_stand_in_decrypts_x25519_and_post_quantum_files_alike() {
    use age::secrecy::ExposeSecret;
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let seal = |recipient: &dyn age::Recipient, plain: &[u8], name: &str| {
        let mut out = Vec::new();
        let mut w = age::Encryptor::with_recipients(std::iter::once(recipient))
            .unwrap()
            .wrap_output(&mut out)
            .unwrap();
        w.write_all(plain).unwrap();
        w.finish().unwrap();
        let p = dir.path().join(name);
        std::fs::write(&p, out).unwrap();
        p
    };
    let key_file = |public: String, secret: String, name: &str| {
        let p = dir.path().join(name);
        std::fs::write(
            &p,
            format!("# created: 2026-12-07T00:00:00Z\n# public key: {public}\n{secret}\n"),
        )
        .unwrap();
        p.display().to_string()
    };
    #[allow(deprecated)] // a classic key, the X25519 case
    let (x_file, x_key) = {
        let x = age::x25519::Identity::generate();
        (
            seal(&x.to_public(), b"classic", "x.age"),
            key_file(
                x.to_public().to_string(),
                x.to_string().expose_secret().to_string(),
                "x.key",
            ),
        )
    };
    let pq = age::pq::Identity::generate();
    let pq_file = seal(&pq.to_public(), b"post-quantum", "pq.age");
    let pq_secret = pq.to_string().expose_secret().to_string();
    assert!(
        pq_secret.starts_with("AGE-SECRET-KEY-PQ-1"),
        "age's PQ form"
    );
    let pq_key = key_file(pq.to_public().to_string(), pq_secret, "pq.key");
    let other = age::pq::Identity::generate();
    let other_key = key_file(
        other.to_public().to_string(),
        other.to_string().expose_secret().to_string(),
        "other.key",
    );
    let age_bin = heir::heir_age_binary();
    let run = |keys: &[&str], file: &Path| {
        let mut c = std::process::Command::new(&age_bin);
        c.arg("-d");
        for k in keys {
            c.args(["-i", k]);
        }
        c.arg(file).output().unwrap()
    };
    for (keys, file, plain) in [
        (vec![x_key.as_str()], &x_file, &b"classic"[..]),
        (vec![pq_key.as_str()], &pq_file, &b"post-quantum"[..]),
        (
            vec![x_key.as_str(), pq_key.as_str()],
            &pq_file,
            &b"post-quantum"[..],
        ),
        (
            vec![pq_key.as_str(), x_key.as_str()],
            &x_file,
            &b"classic"[..],
        ),
    ] {
        let o = run(&keys, file);
        assert!(
            o.status.success(),
            "{keys:?} {}: {}",
            file.display(),
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(o.stdout, plain);
    }
    for (keys, file) in [
        (vec![other_key.as_str()], &pq_file),
        (vec![x_key.as_str()], &pq_file),
        (vec![pq_key.as_str()], &x_file),
    ] {
        let o = run(&keys, file);
        assert!(!o.status.success());
        assert!(o.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&o.stderr),
            "age: error: no identity matched any of the file's recipients\n",
            "{keys:?} {}",
            file.display()
        );
    }
}

// ---- --list ----

#[test]
fn list_shows_a_units_files_from_its_table_and_reads_no_slice() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run(&["--list", "--key", &key(&h, Who::TenantB), "--unit", UNIT_B]);
    assert_eq!(o.code, 0, "{}", o.all());
    for (path, _) in unit_files(t, UNIT_B) {
        // The table's paths are written as the index writes them: a
        // backslash is `\\\\`.
        let shown = escaped(path);
        assert!(
            o.stdout.contains(&shown),
            "{path} is not listed:\n{}",
            o.stdout
        );
    }
    assert!(o.stdout.contains("a-symlink"), "{}", o.stdout);
    assert!(
        o.stdout.contains("  h  "),
        "a hard link is listed as one: {}",
        o.stdout
    );
    let slices = t.slice_positions();
    assert!(
        h.dd_reads().iter().all(|p| !slices.contains(p)),
        "--list reads no data slice: {:?}",
        h.dd_reads()
    );
}

#[test]
fn list_with_the_escrow_key_lists_every_unit() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run(&["--list", "--key", &key(&h, Who::Escrow)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains(&format!("Unit {UNIT_A} ")),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains(&format!("Unit {UNIT_B} ")),
        "{}",
        o.stdout
    );
}

// ---- --restore of whole units ----

#[test]
fn a_lone_unit_restores_byte_for_byte_into_to_and_the_work_directory_is_gone() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
    assert_restored(t, UNIT_A, &dest);
    assert!(
        o.stdout
            .contains("regular file(s) match the sha256 in the unit's file table"),
        "{}",
        o.stdout
    );
    // The work directory was inside --to, and is gone.
    let entries: Vec<_> = std::fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries.iter().all(|n| !n.starts_with(".tapectl-work")),
        "{entries:?}"
    );
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
    // The symlink and the hard link are what they were.
    let link = std::fs::read_link(dest.join("a-symlink")).unwrap();
    assert_eq!(link.to_string_lossy(), format!("{UNIT_A}-small.txt"));
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        std::fs::metadata(dest.join(format!("{UNIT_A}-small.txt")))
            .unwrap()
            .ino(),
        std::fs::metadata(dest.join(format!("{UNIT_A}-hardlink.txt")))
            .unwrap()
            .ino(),
        "a hard link stays a link"
    );
}

#[test]
fn the_work_directory_is_made_inside_to_and_work_replaces_it() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let elsewhere = h.dest("elsewhere");
    // A tar that lists where the work directory is, while it runs.
    let real = heir::host_tool("tar").unwrap();
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\nfor a; do case \"$a\" in --version) exec {real} \"$a\" ;; esac; done\nls -A \"{d}\" >>\"{log}\"\nls -A \"{e}\" >>\"{log}\"\nexec {real} \"$@\"\n",
            real = real.display(),
            d = dest.display(),
            e = elsewhere.display(),
            log = h.root.path().join("workdirs.log").display()
        ),
    );
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let log = std::fs::read_to_string(h.root.path().join("workdirs.log")).unwrap();
    assert!(log.contains(".tapectl-work."), "inside --to: {log}");
    std::fs::remove_file(h.root.path().join("workdirs.log")).unwrap();
    let dest2 = h.dest("out2");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest2.to_str().unwrap(),
        "--work",
        elsewhere.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let log = std::fs::read_to_string(h.root.path().join("workdirs.log")).unwrap();
    assert!(log.contains(".tapectl-work."), "inside --work: {log}");
    assert!(
        std::fs::read_dir(&dest2).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tapectl-work")),
        "not inside --to when --work is given"
    );
}

#[test]
fn all_restores_every_unit_each_in_its_own_directory_and_reads_the_tape_forward() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Escrow),
        "--to",
        dest.to_str().unwrap(),
        "--all",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE: 2 unit(s)"),
        "{}",
        o.stdout
    );
    assert_restored(t, UNIT_A, &dest.join(UNIT_A));
    assert_restored(t, UNIT_B, &dest.join(UNIT_B));
    // Each slice of each unit was read once, and the slices in tape order.
    let reads = h.dd_reads();
    for s in t.slice_positions() {
        assert_eq!(
            reads.iter().filter(|p| **p == s).count(),
            1,
            "slice {s}: {reads:?}"
        );
    }
    let order: Vec<usize> = reads
        .iter()
        .copied()
        .filter(|p| t.slice_positions().contains(p))
        .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
}

#[test]
fn repeated_unit_restores_those_units_across_tenants_with_the_escrow_key() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Operator),
        "--to",
        dest.to_str().unwrap(),
        "--unit",
        UNIT_B,
        "--unit",
        UNIT_A,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest.join(UNIT_A));
    assert_restored(t, UNIT_B, &dest.join(UNIT_B));
}

#[test]
fn several_units_without_a_choice_are_refused_listing_them_and_a_missing_unit_is_named() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Escrow),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("multiple units found; specify one with --unit NAME, or --all")
            && o.stderr.contains(UNIT_A)
            && o.stderr.contains(UNIT_B),
        "{}",
        o.stderr
    );
    let slices = t.slice_positions();
    assert!(
        h.dd_reads().iter().all(|p| !slices.contains(p)),
        "no slice was read"
    );
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
        "--unit",
        "nothing-by-this-name",
    ]);
    assert_eq!(o.code, 1);
    assert!(
        o.stderr
            .contains("is not in the envelope(s) your key opened")
            && o.stderr.contains(UNIT_A),
        "{}",
        o.stderr
    );
}

#[test]
fn a_non_empty_destination_is_refused_before_the_tape_is_read_and_overwrite_replaces() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    std::fs::write(dest.join("old.txt"), "x").unwrap();
    let ka = key(&h, Who::TenantA);
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stderr.contains("is not empty"), "{}", o.stderr);
    assert!(
        h.ops().is_empty(),
        "the destination is judged before the tape moves"
    );
    // A truncated file of an earlier run is replaced under --overwrite.
    std::fs::write(dest.join(format!("{UNIT_A}-small.txt")), "short").unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest.to_str().unwrap(),
        "--overwrite",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
    assert!(
        dest.join("old.txt").exists(),
        "--overwrite removes nothing else"
    );
}

#[test]
fn a_version_is_chosen_by_number_and_a_wrong_one_is_named() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest.to_str().unwrap(),
        "--version",
        "1",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let dest2 = h.dest("out2");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest2.to_str().unwrap(),
        "--version",
        "9",
    ]);
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("hold no unit of version 9"),
        "{}",
        o.stderr
    );
}

/// §7.2 step 5: the file check, never tar's exit status, decides. A tar that
/// drops a file and exits 0 (as BusyBox tar does) is caught.
#[test]
fn a_tar_that_drops_a_file_at_exit_0_is_caught_by_the_file_check() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    let victim = format!("inner/{UNIT_A}-deep.dat");
    h.put_tool("tar", &heir::dropping_tar(&real, &victim));
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains("RESTORE INCOMPLETE: 1 path(s)"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("File check: 1 of "), "{}", o.stdout);
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    let mut lines = list.lines();
    let first = lines.next().unwrap();
    assert!(
        first.starts_with("#tapectl-damaged-files\t1\tunit=")
            && first.contains(&format!("unit={UNIT_A}\t"))
            && first.contains("\tuuid=")
            && first.ends_with("\tversion=1"),
        "{first}"
    );
    assert_eq!(lines.collect::<Vec<_>>(), vec![victim.as_str()]);
    // The same run with the file check off says it did not check.
    let dest2 = h.dest("out2");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest2.to_str().unwrap(),
        "--no-file-check",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr
            .contains("--no-file-check: the restored files were not checked"),
        "{}",
        o.stderr
    );
}

/// BusyBox tar restores the content; the script says which tar it found and
/// what it does not restore.
#[test]
fn busybox_tar_restores_the_content_and_the_script_says_what_it_does_not_restore() {
    let Some(bb) = optional_tool("busybox") else {
        return;
    };
    let t = two();
    let h = Heir::of(t);
    h.put_tool(
        "tar",
        &format!("#!/bin/sh\nexec {} tar \"$@\"\n", bb.display()),
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert!(
        o.stdout
            .contains("no ACL, no extended attribute, no sub-second time"),
        "{}",
        o.all()
    );
    assert_restored(t, UNIT_B, &dest);
    assert_eq!(o.code, 0, "{}", o.all());
    // And GNU tar's own words are what the host's tar said.
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert!(
        o.stdout.contains("The tar used: tar (GNU tar)"),
        "{}",
        o.stdout
    );
}

/// A TAR_OPTIONS in the heir's environment is cleared; LC_ALL is C.
#[test]
fn a_tar_options_in_the_heirs_environment_does_not_change_the_restore() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run_with(
        &[
            "--restore",
            "--key",
            &key(&h, Who::TenantA),
            "--to",
            dest.to_str().unwrap(),
        ],
        &[
            ("TAR_OPTIONS", "--exclude=*"),
            ("LANG", "de_DE.UTF-8"),
            ("POSIXLY_CORRECT", "1"),
        ],
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
}

// ---- envelopes: the backup copies ----

/// §1.3: a damaged primary is replaced by its backup (the entry with the same
/// ciphertext hash); a backup whose primary opened is never read.
#[test]
fn a_backup_is_read_only_when_its_primary_does_not_read() {
    let t = two();
    let tenant_a_primary = t
        .positions_of("tenant_envelope")
        .into_iter()
        .find(|p| {
            // The one tenant A's key opens.
            let h = Heir::of(t);
            let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
            o.stdout.contains(&format!("envelope at file {p} "))
        })
        .unwrap();
    let backups = t.positions_of("tenant_envelope_backup");
    // With the primary whole: no backup is read.
    let h = Heir::of(t);
    let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        h.dd_reads().iter().all(|p| !backups.contains(p)),
        "{:?}",
        h.dd_reads()
    );
    // A damaged primary: the restore goes on from the backup.
    let h = Heir::of(t);
    h.flip(tenant_a_primary, 200);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr.contains("reading the backup copy of the envelope"),
        "{}",
        o.stderr
    );
    assert_restored(t, UNIT_A, &dest);
    // An unreadable primary (a failed read): the same.
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run_with(
        &[
            "--restore",
            "--key",
            &key(&h, Who::TenantA),
            "--to",
            dest.to_str().unwrap(),
        ],
        &[("FAKE_DD_FAIL", &tenant_a_primary.to_string())],
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
}

#[test]
fn an_envelope_that_cannot_be_read_anywhere_is_called_damaged_and_not_a_wrong_key() {
    let t = two();
    let h = Heir::of(t);
    for p in t
        .positions_of("tenant_envelope")
        .into_iter()
        .chain(t.positions_of("tenant_envelope_backup"))
        .chain(t.positions_of("operator_envelope"))
        .chain(t.positions_of("operator_envelope_backup"))
    {
        h.flip(p, 300);
    }
    let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("envelope(s) on this tape are DAMAGED"),
        "{}",
        o.stderr
    );
}

/// #520: a work directory that fills while the envelope is unpacked is said
/// to be that, and no envelope is counted damaged.
#[test]
fn a_full_work_directory_while_an_envelope_is_unpacked_is_not_called_damage() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\nfor a; do case \"$a\" in --version) exec {real} \"$a\" ;; esac; done\ncat >/dev/null\necho 'tar: MANIFEST.toml: Cannot write: No space left on device' >&2\nexit 2\n",
            real = real.display()
        ),
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("cannot take it: it is full, or not writable")
            && o.stderr.contains("--work DIR"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("DAMAGED"), "{}", o.stderr);
    assert!(!o.stderr.contains("matched the envelope"), "{}", o.stderr);
    // A tape read that fills the work directory is named too: the copy of a
    // file on its way off the tape is written by `head`.
    let h = Heir::of(t);
    let fault = faults::tape_copy_full(None);
    h.inject(&fault);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    h.assert_fired(&fault, "the tape copy fills");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("cannot take it: it is full, or not writable"),
        "{}",
        o.stderr
    );
}

// ---- a destination that fills (HEIR-3, ADR-0012 item 339) ----

fn assert_full_named(o: &heir::Out, dest: &Path, what: &str) {
    assert_eq!(o.code, 1, "{what}: {}", o.all());
    for needle in [
        format!(
            "RESTORE INCOMPLETE: the destination {} is full",
            dest.display()
        ),
        "No space left on device".to_string(),
        "Nothing on the tape is wrong".to_string(),
        "allow at least 4 KiB more for each file".to_string(),
        "NOT RESTORED: ".to_string(),
    ] {
        assert!(
            o.stdout.contains(&needle),
            "{what}: {needle:?}\n{}",
            o.all()
        );
    }
    for never in ["another copy", "DAMAGED:", "work directory"] {
        assert!(!o.all().contains(never), "{what}: {never:?}\n{}", o.all());
    }
}

/// HEIR-3: a destination that fills while tar writes a unit is named as full,
/// with nothing on the tape called wrong and no word of another copy; the
/// damaged-file list is left, and the same command, run again once there is
/// room, continues from it and finishes the unit.
#[test]
fn a_full_destination_is_named_as_one_and_the_same_command_continues() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let fault = faults::destination_full(&dest);
    h.inject(&fault);
    let args = ["--restore", "--key", &ka, "--to", dest.to_str().unwrap()];
    let o = h.run(&args);
    h.assert_fired(&fault, "the destination fills");
    assert_full_named(&o, &dest, "one unit");
    assert!(
        o.stdout
            .contains("run the same command again: it continues from the damaged-file list"),
        "{}",
        o.stdout
    );
    assert!(dest.join(".tapectl-damaged-files.txt").is_file());
    h.link_tool("tar", &real);
    let o = h.run(&args);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
    assert_restored(t, UNIT_A, &dest);
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());

    // A named path: the same command with --overwrite.
    let h = Heir::of(t);
    let dest = h.dest("out");
    let fault = faults::destination_full(&dest);
    h.inject(&fault);
    let (path, _) = &unit_files(t, UNIT_A)[0];
    let ka = key(&h, Who::TenantA);
    let args = [
        "--restore",
        "--key",
        &ka,
        "--unit",
        UNIT_A,
        "--path",
        path,
        "--to",
        dest.to_str().unwrap(),
    ];
    let o = h.run(&args);
    h.assert_fired(&fault, "the destination fills");
    assert_full_named(&o, &dest, "a named path");
    assert!(
        o.stdout
            .contains("run the same command again with --overwrite"),
        "{}",
        o.stdout
    );
    h.link_tool("tar", &real);
    let mut again = args.to_vec();
    again.push("--overwrite");
    let o = h.run(&again);
    assert_eq!(o.code, 0, "{}", o.all());
}

/// HEIR-3 under --no-file-check: nothing lists every file a full destination
/// did not take, so the run does not promise a continuation from a list; it
/// names the same command with --overwrite, which finishes the unit.
#[test]
fn a_full_destination_under_no_file_check_names_overwrite_not_a_continuation() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let fault = faults::destination_full(&dest);
    h.inject(&fault);
    let args = [
        "--restore",
        "--key",
        &ka,
        "--to",
        dest.to_str().unwrap(),
        "--no-file-check",
    ];
    let o = h.run(&args);
    h.assert_fired(&fault, "the destination fills");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains(&format!(
            "RESTORE INCOMPLETE: the destination {} is full",
            dest.display()
        )),
        "{}",
        o.all()
    );
    assert!(
        !o.stdout.contains("continues from the damaged-file list"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout
            .contains("run the same command again with --overwrite"),
        "{}",
        o.stdout
    );
    assert!(!o.all().contains("another copy"), "{}", o.all());
    h.link_tool("tar", &real);
    let mut again = args.to_vec();
    again.push("--overwrite");
    let o = h.run(&again);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
}

/// HEIR-3, a restore of several units: the run stops at the unit whose
/// destination filled, and names the one command that continues it and
/// restores the units after it, which it did not begin; that command, run once
/// there is room, restores both.
#[test]
fn a_full_destination_in_a_restore_of_several_units_names_the_command_that_continues() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    let to = h.dest("box");
    let ke = key(&h, Who::Escrow);
    let fault = faults::destination_full(&to);
    h.inject(&fault);
    let o = h.run(&[
        "--restore",
        "--key",
        &ke,
        "--to",
        to.to_str().unwrap(),
        "--all",
    ]);
    h.assert_fired(&fault, "the destination fills");
    let first = [UNIT_A, UNIT_B]
        .into_iter()
        .find(|u| to.join(u).join(".tapectl-damaged-files.txt").is_file())
        .unwrap_or_else(|| panic!("no unit holds a list: {}", o.all()));
    let second = if first == UNIT_A { UNIT_B } else { UNIT_A };
    assert_full_named(&o, &to.join(first), "several units");
    assert!(
        !to.join(second).exists(),
        "{second} was not begun: {}",
        o.all()
    );
    let cmd = format!(
        "--restore --key KEY --unit {first} --unit {second} --to {}",
        to.display()
    );
    assert!(o.stdout.contains(&cmd), "{cmd}\n{}", o.stdout);
    assert!(
        o.stdout.contains("which this run did not begin"),
        "{}",
        o.stdout
    );
    h.link_tool("tar", &real);
    let o = h.run(&[
        "--restore",
        "--key",
        &ke,
        "--unit",
        first,
        "--unit",
        second,
        "--to",
        to.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &to.join(UNIT_A));
    assert_restored(t, UNIT_B, &to.join(UNIT_B));
}

/// HEIR-3: a damaged-file list the destination cannot take (here a full
/// destination where a directory stands in the list's place) names the
/// destination, never "the work directory", and does not offer --work for it.
#[test]
fn a_damaged_file_list_the_destination_cannot_take_names_the_destination() {
    let h = Heir::of(two());
    let dest = h.dest("out");
    std::fs::create_dir(dest.join(".tapectl-damaged-files.txt")).unwrap();
    let fault = faults::destination_full(&dest);
    h.inject(&fault);
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
        "--overwrite",
    ]);
    h.assert_fired(&fault, "the destination fills");
    assert_eq!(o.code, 1, "{}", o.all());
    for needle in [
        "FATAL: cannot write the damaged-file list".to_string(),
        "Is a directory".to_string(),
        format!("The destination {} cannot take it", dest.display()),
        "Nothing on the tape is wrong".to_string(),
        "run the same command again with --overwrite.".to_string(),
    ] {
        assert!(o.stderr.contains(&needle), "{needle:?}\n{}", o.all());
    }
    assert!(!o.stderr.contains("work directory"), "{}", o.all());
    assert!(!o.stderr.contains("--work"), "{}", o.all());
}

// ---- a destination that fills, with the work directory on it (HEIR-9,
// ADR-0012 item 341) ----

/// HEIR-9: with the work directory inside `--to` (the default), a destination
/// that fills while tar writes is named as full. tar's words were written to a
/// file in the work directory, on the full disk, and were lost there; the run
/// then called the files DAMAGED and sent the heir to another copy.
#[test]
fn a_full_destination_is_named_when_the_work_directory_is_on_it() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let fault = faults::destination_filling(&dest, "tar: big.bin: Cannot write: No space left on device\ntar: Exiting with failure status due to previous errors", false, true);
    h.inject(&fault);
    let args = ["--restore", "--key", &ka, "--to", dest.to_str().unwrap()];
    let o = h.run(&args);
    h.assert_fired(&fault, "the destination fills");
    assert_full_named(&o, &dest, "work directory inside --to");
    assert!(
        o.stdout
            .contains("run the same command again: it continues from the damaged-file list"),
        "{}",
        o.stdout
    );
    h.link_tool("tar", &real);
    let o = h.run(&args);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
}

/// HEIR-9: GNU tar says only "Wrote only N of 10240 bytes", with no errno,
/// for the write the disk filled part way, and when that is the last member
/// nothing else follows it. A short write is the destination's file system
/// refusing bytes, never the stream (every slice is checked before tar sees
/// it): the destination is named as full, with tar's words.
#[test]
fn a_short_write_by_tar_names_the_destination_as_full() {
    let t = two();
    for work_elsewhere in [false, true] {
        let h = Heir::of(t);
        let dest = h.dest("out");
        let work = h.dest("work");
        let ka = key(&h, Who::TenantA);
        let fault = faults::destination_filling(&dest, "tar: ./big.bin: Wrote only 1536 of 10240 bytes\ntar: Exiting with failure status due to previous errors", false, false);
        h.inject(&fault);
        let mut args = vec!["--restore", "--key", &ka, "--to", dest.to_str().unwrap()];
        if work_elsewhere {
            args.extend(["--work", work.to_str().unwrap()]);
        }
        let o = h.run(&args);
        h.assert_fired(&fault, "the destination fills");
        let what = format!("--work elsewhere: {work_elsewhere}");
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        for needle in [
            format!(
                "RESTORE INCOMPLETE: the destination {} is full: tar: ./big.bin: Wrote only 1536 of 10240 bytes",
                dest.display()
            ),
            "Nothing on the tape is wrong".to_string(),
            "NOT RESTORED: ".to_string(),
        ] {
            assert!(o.stdout.contains(&needle), "{what}: {needle:?}\n{}", o.all());
        }
        for never in ["another copy", "DAMAGED:"] {
            assert!(!o.all().contains(never), "{what}: {never:?}\n{}", o.all());
        }
    }
}

/// HEIR-9: a full disk can refuse even the two bytes of tar's status, in the
/// work directory. On the destination's disk that is the destination full;
/// with `--work` on another disk it is the work directory full. Neither is
/// called damage.
#[test]
fn a_lost_tar_status_on_the_destinations_disk_names_the_destination_as_full() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let fault = faults::destination_filling(&dest, "", true, true);
    h.inject(&fault);
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    h.assert_fired(&fault, "the destination fills");
    assert_eq!(o.code, 1, "{}", o.all());
    for needle in [
        format!(
            "RESTORE INCOMPLETE: the destination {} is full",
            dest.display()
        ),
        "could not take even the status of tar".to_string(),
        "Nothing on the tape is wrong".to_string(),
    ] {
        assert!(o.stdout.contains(&needle), "{needle:?}\n{}", o.all());
    }
    for never in ["another copy", "DAMAGED:", "status :"] {
        assert!(!o.all().contains(never), "{never:?}\n{}", o.all());
    }

    // The work directory on another disk (here: under it, by --work, and
    // judged by df: the fake's own disk is the same, so df is told apart by
    // a stand-in that names another mount point for the work directory).
    let h = Heir::of(t);
    let dest = h.dest("out");
    let work = h.dest("work");
    let real_df = heir::host_tool("df").unwrap();
    h.put_tool(
        "df",
        &format!(
            "#!/bin/bash\ncase \"$*\" in\n  *{work}*) {real} \"$@\" | sed '2s#[^ ]*$#/elsewhere#' ;;\n  *) exec {real} \"$@\" ;;\nesac\n",
            work = work.display(),
            real = real_df.display()
        ),
    );
    let fault = faults::destination_filling(&dest, "", true, true);
    h.inject(&fault);
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest.to_str().unwrap(),
        "--work",
        work.to_str().unwrap(),
    ]);
    h.assert_fired(&fault, "the destination fills");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("FATAL: could not write tar's status into the work directory")
            && o.stderr
                .contains("cannot take it: it is full, or not writable")
            && o.stderr.contains("Nothing on the tape is wrong"),
        "{}",
        o.all()
    );
    for never in ["another copy", "DAMAGED:", "destination's disk"] {
        assert!(!o.all().contains(never), "{never:?}\n{}", o.all());
    }
}

/// HEIR-9's control: tar failing for a reason that is not space, on a disk
/// with room, is never called a full disk: the per-file check decides, and
/// what it fails is DAMAGED, as before.
#[test]
fn a_tar_that_fails_for_another_reason_on_a_disk_with_room_is_still_damage() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let fault = faults::destination_filling(&dest, "tar: ./big.bin: Cannot open: Input/output error\ntar: Exiting with failure status due to previous errors", false, false);
    h.inject(&fault);
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    h.assert_fired(&fault, "the destination fills");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("DAMAGED: "), "{}", o.all());
    assert!(
        o.stdout.contains("RESTORE INCOMPLETE: ")
            && o.stdout.contains("restore them from another copy"),
        "{}",
        o.all()
    );
    assert!(
        o.stderr
            .contains("tar ended with status 2: tar: ./big.bin: Cannot open: Input/output error"),
        "{}",
        o.all()
    );
    for never in ["is full", "Nothing on the tape is wrong"] {
        assert!(!o.all().contains(never), "{never:?}\n{}", o.all());
    }
}

/// HEIR-9: a work directory inside `--to` that fills while a slice is
/// decoded names the destination too: it is the same disk.
#[test]
fn a_full_work_directory_inside_the_destination_names_the_destination() {
    let t = two();
    let h = Heir::of(t);
    let fault = faults::copy_full(work::PLAIN_CUT);
    h.inject(&fault);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    h.assert_fired(&fault, "the plain cut fills");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!(
            "It is on the destination's disk: the destination {} is full, or not writable",
            dest.display()
        )) && o.stderr.contains("Nothing on the tape is wrong"),
        "{}",
        o.all()
    );
    assert!(!o.all().contains("another copy"), "{}", o.all());
}

/// HEIR-9 on a real 8 MiB tmpfs: a write into the work directory that the full
/// disk refused before tar ever ran (here `tr` making File 0's text) ended the
/// script under `set -e` with only the tool's words. Every such end is judged
/// at exit: the disk with no room is named, the destination when the work
/// directory is on it, the work directory when `--work` is elsewhere; nothing
/// on the tape is called wrong. The stand-in `df` says 0 KiB free once the
/// stand-in `tr` has failed.
#[test]
fn a_write_the_full_disk_refused_before_tar_names_the_full_disk() {
    let t = two();
    for work_elsewhere in [false, true] {
        let h = Heir::of(t);
        let fault = faults::disk_full_making_text();
        h.inject(&fault);
        let dest = h.dest("out");
        let work = h.dest("work");
        let ka = key(&h, Who::TenantA);
        let mut args = vec!["--restore", "--key", &ka, "--to", dest.to_str().unwrap()];
        if work_elsewhere {
            args.extend(["--work", work.to_str().unwrap()]);
        }
        let o = h.run(&args);
        h.assert_fired(&fault, "the disk fills making text");
        let what = format!("--work elsewhere: {work_elsewhere}");
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        assert!(o.stderr.contains("tr: write error"), "{what}: {}", o.all());
        assert!(
            o.stderr.contains("Nothing on the tape is wrong"),
            "{what}: {}",
            o.all()
        );
        if work_elsewhere {
            assert!(
                o.stderr.contains("The work directory "),
                "{what}: {}",
                o.all()
            );
            assert!(o.stderr.contains(" is full."), "{what}: {}", o.all());
        } else {
            assert!(
                o.stderr
                    .contains(&format!("the destination {} is full", dest.display())),
                "{what}: {}",
                o.all()
            );
        }
        for never in ["another copy", "DAMAGED"] {
            assert!(!o.all().contains(never), "{what}: {never:?}\n{}", o.all());
        }
    }
}

// ---- a destination that holds no link (HEIR-10, ADR-0012 item 341) ----

/// HEIR-10: a destination on FAT, exFAT or NTFS is refused before anything
/// is read from a slice, naming why and what to use, for a whole unit and a
/// named path alike; --any-filesystem restores there all the same. A FUSE
/// file system that is not fuseblk (sshfs) is not refused, nor is one stat
/// cannot name.
#[test]
fn a_fat_exfat_or_ntfs_destination_is_refused_unless_any_filesystem() {
    let t = two();
    for (hex, name) in [("4d44", "FAT"), ("2011bab0", "exFAT"), ("5346544e", "NTFS")] {
        for path in [false, true] {
            let h = Heir::of(t);
            let fault = faults::filesystem_kind(hex);
            h.inject(&fault);
            let dest = h.dest("out");
            let ka = key(&h, Who::TenantA);
            let mut args = vec!["--restore", "--key", &ka, "--to", dest.to_str().unwrap()];
            if path {
                args.extend(["--unit", UNIT_A, "--path", "a-symlink"]);
            }
            let what = format!("{name}, --path {path}");
            let o = h.run(&args);
            h.assert_fired(&fault, &what);
            assert_eq!(o.code, 1, "{what}: {}", o.all());
            for needle in [
                format!("FATAL: --to {} is on {name}", dest.display()),
                "symbolic link".to_string(),
                "ext4 or xfs".to_string(),
                "--any-filesystem".to_string(),
            ] {
                assert!(
                    o.stderr.contains(&needle),
                    "{what}: {needle:?}\n{}",
                    o.all()
                );
            }
            assert!(
                h.dd_reads().is_empty(),
                "{what}: read the tape: {:?}",
                h.dd_reads()
            );
            assert_eq!(
                std::fs::read_dir(&dest).unwrap().count(),
                0,
                "{what}: wrote into the destination"
            );
            args.push("--any-filesystem");
            let o = h.run(&args);
            assert_eq!(o.code, 0, "{what}: {}", o.all());
            assert!(o.stdout.contains("RESTORE COMPLETE"), "{what}: {}", o.all());
        }
    }
    // FUSE that is not fuseblk (the kernel's table of mounts names this disk's
    // own kind), and a stat that cannot say: no refusal.
    for fault in [Some(faults::filesystem_kind("65735546")), None] {
        let h = Heir::of(t);
        match &fault {
            Some(f) => h.inject(f),
            None => h.put_tool(
                "stat",
                "#!/bin/bash\necho 'stat: cannot read file system information' >&2\nexit 1\n",
            ),
        }
        let dest = h.dest("out");
        let o = h.run(&[
            "--restore",
            "--key",
            &key(&h, Who::TenantA),
            "--to",
            dest.to_str().unwrap(),
        ]);
        assert_eq!(o.code, 0, "{}", o.all());
        assert_restored(t, UNIT_A, &dest);
        if let Some(f) = &fault {
            h.assert_fired(f, "FUSE");
        }
    }
}

/// HEIR-10: a symbolic link tar did not make (a file system that holds none)
/// is named as not made, and the run is incomplete; it was dropped without a
/// word under "RESTORE COMPLETE", in a whole unit and in a named path. It is
/// on the damaged-file list, and the same command, where links can be made,
/// finishes the unit.
#[test]
fn a_link_tar_did_not_make_is_named_never_silently_missing() {
    let t = two();
    let real = heir::host_tool("tar").unwrap();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let fault = faults::linkless_destination(&dest);
    h.inject(&fault);
    let args = ["--restore", "--key", &ka, "--to", dest.to_str().unwrap()];
    let o = h.run(&args);
    h.assert_fired(&fault, "tar makes no link");
    assert_eq!(o.code, 1, "{}", o.all());
    for needle in [
        "NOT MADE: 1 folder(s), link(s) or special file(s) were read whole from the tape",
        "\n  a-symlink\n",
        "RESTORE INCOMPLETE: 1 path(s) were read whole from the tape but could not be made",
        "another copy will not help",
    ] {
        assert!(o.stdout.contains(needle), "{needle:?}\n{}", o.all());
    }
    assert!(!o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    assert!(list.lines().any(|l| l == "a-symlink"), "{list}");
    h.link_tool("tar", &real);
    let o = h.run(&args);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(std::fs::symlink_metadata(dest.join("a-symlink"))
        .unwrap()
        .file_type()
        .is_symlink());

    // The link alone, by --path.
    let h = Heir::of(t);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let fault = faults::linkless_destination(&dest);
    h.inject(&fault);
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--unit",
        UNIT_A,
        "--path",
        "a-symlink",
        "--to",
        dest.to_str().unwrap(),
    ]);
    h.assert_fired(&fault, "tar makes no link");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("NOT MADE: 1 "), "{}", o.all());
    assert!(!o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
}

// ---- an awk that fails on the file table's path guard (HEIR-8) ----

/// HEIR-8: the guard that holds every path of a unit's file table inside the
/// destination fails closed: an awk that ends non-zero on it refuses the unit,
/// naming awk and its status, and writes nothing of it; the run does not send
/// the heir to another copy of the tape for it.
#[test]
fn an_awk_that_fails_on_the_table_path_guard_refuses_the_unit() {
    let t = two();
    for (mode, extra) in [
        ("restore", vec![]),
        ("path", vec!["--unit", UNIT_A, "--path", "."]),
    ] {
        let h = Heir::of(t);
        let fault = faults::when_called(
            site::TABLE_PATH_GUARD,
            when::ALWAYS,
            "    echo 'awk: out of memory' >&2; exit 2",
        );
        h.inject(&fault);
        let dest = h.dest("out");
        let ka = key(&h, Who::TenantA);
        let mut args = vec!["--restore", "--key", &ka];
        args.extend(extra);
        args.extend(["--to", dest.to_str().unwrap()]);
        let o = h.run(&args);
        h.assert_fired(&fault, "awk fails on the table path guard");
        assert_eq!(o.code, 1, "{mode}: {}", o.all());
        for needle in [
            format!("awk could not check the paths of the file table of unit {UNIT_A}"),
            "status 2".to_string(),
            "awk: out of memory".to_string(),
            "put another awk".to_string(),
            "Nothing of this unit was written".to_string(),
        ] {
            assert!(
                o.stderr.contains(&needle),
                "{mode}: {needle:?}\n{}",
                o.all()
            );
        }
        assert!(!o.all().contains("another copy"), "{mode}: {}", o.all());
        assert!(
            !o.stdout.contains("RESTORE COMPLETE"),
            "{mode}: {}",
            o.all()
        );
        assert!(heir::tree(&dest).is_empty(), "{mode}: nothing restored");
    }
}

// ---- damaged slices and the damaged-file list ----

/// A bad slice is left out and its files listed; every other file is restored
/// and the run ends INCOMPLETE; nothing is zero-filled.
#[test]
fn a_bad_slice_is_left_out_its_files_are_listed_and_the_rest_restores() {
    let t = two();
    let h = Heir::of(t);
    // The big unit's first slice.
    let slices = t.slice_positions();
    let bad = slices[1];
    h.flip(bad, 200);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    assert!(
        o.stderr.contains("slice(s) of unit")
            && o.stderr.contains("differs from the front index's hash"),
        "{}",
        o.stderr
    );
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    let listed: Vec<&str> = list.lines().skip(1).collect();
    assert!(!listed.is_empty(), "{list}");
    let got = heir::tree(&dest);
    let mut good = 0;
    for (path, bytes) in unit_files(t, UNIT_B) {
        if !listed.contains(&escaped(path).as_str()) {
            assert_eq!(got.get(path), Some(bytes), "{path} was restored");
            good += 1;
        }
    }
    assert!(good > 0, "the files of the other slices came back");
    // Every file that came back is right; none is a zero-filled stand-in.
    for (path, have) in &got {
        if let Some((_, bytes)) = unit_files(t, UNIT_B).iter().find(|(p, _)| p == path) {
            if listed.contains(&escaped(path).as_str()) {
                assert_ne!(have, bytes, "{path} is listed and must not be whole");
            }
        }
    }
}

#[test]
fn a_clean_restore_writes_no_list_and_removes_a_stale_one() {
    let t = two();
    let h = Heir::of(t);
    let dest = h.dest("out");
    std::fs::write(dest.join(".tapectl-damaged-files.txt"), "#stale\n").unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
        "--overwrite",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
}

/// D22: a long member's run is fed piece by piece, each checked first. A bad
/// LATER piece ends that tar run; the member's partial file is removed and the
/// member listed; the next tar run starts after the run, and the files in the
/// slices after it still come back.
#[test]
fn a_long_members_bad_piece_ends_its_tar_run_removes_the_partial_file_and_reads_on() {
    let t = two();
    let h = Heir::of(t);
    let large = format!("{UNIT_B}-large.bin");
    // Which slices the long member's run holds: those after the first that
    // state `continues = true`, found through the unit's own manifest.
    let ka = key(&h, Who::TenantB);
    let run = long_run_positions(t, &h, &ka);
    assert!(
        run.len() >= 3,
        "a 150 kB member over 64 kB slices is a run of three: {run:?}"
    );
    let bad = run[1];
    h.flip(bad, 4000);
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("a long file's run broke at a bad slice"),
        "{}",
        o.stderr
    );
    assert!(!dest.join(&large).exists(), "the partial file was removed");
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    assert!(list.lines().any(|l| l == large), "{list}");
    // The next run started after the run: the files after it are whole.
    let got = heir::tree(&dest);
    for name in ["notes.txt", "inner/mid-7.dat"] {
        let (_, bytes) = unit_files(t, UNIT_B)
            .iter()
            .find(|(p, _)| p == name)
            .unwrap();
        assert_eq!(got.get(name), Some(bytes), "{name} after the run");
    }
}

/// The tape positions of the slices of the long member's run in unit B: the
/// slices after the first whose manifest block states `continues = true`.
fn long_run_positions(t: &Tape, h: &Heir, key_file: &str) -> Vec<usize> {
    // Read the manifest the way a heir does: `--list` shows the slice column;
    // the member `-large.bin` begins in slice N and the run follows it. The
    // slice → position map is the plan's: slices lie in order from the first
    // data slice, one unit after the other.
    let o = h.run(&["--list", "--key", key_file, "--unit", UNIT_B]);
    let first_slice: usize = o
        .stdout
        .lines()
        .find(|l| l.contains(&format!("{UNIT_B}-large.bin")))
        .map(|l| l.split_whitespace().nth(1).unwrap().parse().unwrap())
        .unwrap();
    let positions = t.slice_positions();
    let unit_a_slices = t.units.iter().find(|u| u.name == UNIT_A).unwrap().slices;
    let base = positions[unit_a_slices];
    // The member is 150,000 bytes over 65,536-byte slices: three pieces.
    (0..3).map(|i| base + first_slice - 1 + i).collect()
}

// ---- a short tape ----

#[test]
fn a_whole_unit_restores_from_a_short_tape_and_a_partial_one_restores_what_it_holds() {
    let t = short();
    let h = Heir::of(t);
    let ended = t.ended_after();
    let dest = h.dest("a");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
    // The big unit has its first slice here and the rest after the end.
    let dest = h.dest("b");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    assert!(
        o.stderr
            .contains("is after the end of this tape (it ended after file"),
        "{}",
        o.stderr
    );
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    assert!(list.lines().count() > 2, "{list}");
    // R3: no read was sent past the end, whatever the directory held there.
    assert!(
        h.dd_reads().iter().all(|p| *p <= ended + 1),
        "{:?}",
        h.dd_reads()
    );
    // What the first slice held is whole.
    let got = heir::tree(&dest);
    for (path, bytes) in unit_files(t, UNIT_B) {
        if !list.lines().any(|l| l == escaped(path)) {
            assert_eq!(got.get(path), Some(bytes), "{path}");
        }
    }
}

#[test]
fn all_on_a_short_tape_restores_the_whole_unit_and_lists_the_partial_one() {
    let t = short();
    let h = Heir::of(t);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Escrow),
        "--to",
        dest.to_str().unwrap(),
        "--all",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert_restored(t, UNIT_A, &dest.join(UNIT_A));
    assert!(!dest
        .join(UNIT_A)
        .join(".tapectl-damaged-files.txt")
        .exists());
    assert!(dest
        .join(UNIT_B)
        .join(".tapectl-damaged-files.txt")
        .exists());
}

#[test]
fn list_and_find_envelope_on_a_short_tape_read_no_slice() {
    let t = short();
    let h = Heir::of(t);
    let o = h.run(&["--list", "--key", &key(&h, Who::TenantB), "--unit", UNIT_B]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains(&format!("{UNIT_B}-large.bin")),
        "{}",
        o.stdout
    );
    let slices = t.slices_on_tape();
    assert!(
        h.dd_reads().iter().all(|p| !slices.contains(p)),
        "{:?}",
        h.dd_reads()
    );
}

// ---- compressed units ----

/// Whole-unit `--restore` of a compressed unit for each algorithm carried,
/// with GNU tar and with the real decompressor.
#[test]
fn a_compressed_unit_restores_whole_for_each_algorithm_carried() {
    for alg in ["gzip", "xz", "zstd"] {
        let t = compressed(alg);
        let h = Heir::of(t);
        let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
        assert!(
            o.stdout.contains(&format!("compressed with {alg}")),
            "{alg}: {}",
            o.stdout
        );
        let dest = h.dest("out");
        let o = h.run(&[
            "--restore",
            "--key",
            &key(&h, Who::TenantA),
            "--to",
            dest.to_str().unwrap(),
        ]);
        assert_eq!(o.code, 0, "{alg}: {}", o.all());
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{alg}: {}", o.stdout);
        assert_restored(t, UNIT_A, &dest);
    }
}

#[test]
fn a_compressed_unit_that_loses_a_file_at_exit_0_is_caught_for_each_algorithm() {
    for alg in ["gzip", "xz", "zstd"] {
        let t = compressed(alg);
        let h = Heir::of(t);
        let real = heir::host_tool("tar").unwrap();
        let victim = "notes.txt";
        h.put_tool("tar", &heir::dropping_tar(&real, victim));
        let dest = h.dest("out");
        let o = h.run(&[
            "--restore",
            "--key",
            &key(&h, Who::TenantA),
            "--to",
            dest.to_str().unwrap(),
        ]);
        assert_eq!(o.code, 1, "{alg}: {}", o.all());
        let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
        assert!(list.lines().any(|l| l == victim), "{alg}: {list}");
    }
}

/// A decompressor's exit status is given no weight: one that exits 0 after
/// writing too little (BusyBox `unxz` does) is caught by the slice's length.
#[test]
fn a_decompressor_that_exits_0_after_short_output_is_caught_by_the_slice_length() {
    let t = compressed("xz");
    let h = Heir::of(t);
    h.put_tool("xz", "#!/bin/sh\nhead -c 100\nexit 0\n");
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("its decoded length is 100 bytes and the manifest says")
            && o.stderr.contains("(decompressed with xz)"),
        "{}",
        o.stderr
    );
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
}

// ---- each verdict on a slice, by its words ----
//
// A slice is judged by the front index's hash of the file as read, then by
// the manifest's length and hash of its plain cut; a work directory that
// cannot take it ends the run and is never called damage. Each verdict is
// held here by its own words, whatever reads and hashes the bytes.

fn restore_unit_b(h: &Heir) -> (heir::Out, std::path::PathBuf) {
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    (o, dest)
}

/// A slice the drive cannot read is left out as that, not as damage.
#[test]
fn a_slice_the_tape_cannot_give_is_left_out_as_unreadable() {
    let t = two();
    let h = Heir::of(t);
    let bad = t.slice_positions()[1];
    let dest = h.dest("out");
    let o = h.run_with(
        &[
            "--restore",
            "--key",
            &key(&h, Who::TenantB),
            "--to",
            dest.to_str().unwrap(),
        ],
        &[("FAKE_DD_FAIL", &bad.to_string())],
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    assert!(
        o.stderr
            .contains(&format!("the tape could not be read at file {bad}")),
        "{}",
        o.stderr
    );
    assert!(
        !o.stderr.contains("differs from the front index"),
        "{}",
        o.stderr
    );
}

/// A tape file shorter than the front index says is judged by its hash: the
/// bytes read are not the bytes written.
#[test]
fn a_slice_shorter_on_the_tape_than_written_differs_from_the_front_indexs_hash() {
    let t = two();
    let h = Heir::of(t);
    let bad = t.slice_positions()[1];
    let p = h.file(bad);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len((t.size_of(bad) - 1000) as u64)
        .unwrap();
    let (o, _) = restore_unit_b(&h);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    assert!(
        o.stderr
            .contains(&format!("file {bad} differs from the front index's hash")),
        "{}",
        o.stderr
    );
}

/// A plain cut of the right length and the wrong bytes is caught by the
/// manifest's hash: from age itself, and from a decompressor.
#[test]
fn a_plain_cut_of_the_right_length_and_other_bytes_is_caught_by_its_hash() {
    let t = two();
    let h = Heir::of(t);
    let fault =
        faults::on_slice_decrypt("\"$REAL\" \"$@\" | tr '\\000' '\\001'\nexit ${PIPESTATUS[0]}");
    h.inject(&fault);
    let (o, _) = restore_unit_b(&h);
    h.assert_fired(&fault, "a slice is decrypted");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    assert!(
        o.stderr
            .contains("its plain cut does not match the manifest's sha256"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("decoded length"), "{}", o.stderr);

    let t = compressed("xz");
    let h = Heir::of(t);
    let real = heir::host_tool("xz").unwrap();
    h.put_tool(
        "xz",
        &format!(
            "#!/bin/bash\n{real} \"$@\" | tr '\\000' '\\001'\nexit ${{PIPESTATUS[0]}}\n",
            real = real.display()
        ),
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("its plain cut does not match the manifest's sha256"),
        "{}",
        o.stderr
    );
}

/// age's own failure on a slice is named with its words; a key that opens
/// the envelope and not the slice is told so.
#[test]
fn age_failing_on_a_slice_is_named_and_a_key_that_opens_no_slice_is_told_so() {
    let t = two();
    let h = Heir::of(t);
    let fault = faults::on_slice_decrypt(
        "cat >/dev/null\necho 'age: error: failed to decrypt: chunk 2 is not authentic' >&2\nexit 1",
    );
    h.inject(&fault);
    let (o, _) = restore_unit_b(&h);
    h.assert_fired(&fault, "a slice is decrypted");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    assert!(
        o.stderr.contains(
            "age could not decrypt it: age: error: failed to decrypt: chunk 2 is not authentic"
        ),
        "{}",
        o.stderr
    );

    let h = Heir::of(t);
    let fault = faults::on_slice_decrypt(
        "cat >/dev/null\necho \"age: error: no identity matched any of the file's recipients\" >&2\nexit 1",
    );
    h.inject(&fault);
    let (o, _) = restore_unit_b(&h);
    h.assert_fired(&fault, "a slice is decrypted");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("no key given opens it (a slice can be sealed to an older key"),
        "{}",
        o.stderr
    );
}

/// A work directory that fills while a slice is decrypted (or decompressed)
/// ends the run, saying so; the slice is not called damaged.
#[test]
fn a_full_work_directory_while_a_slice_is_decoded_ends_the_run_and_is_not_damage() {
    let t = two();
    let h = Heir::of(t);
    let fault = faults::on_slice_decrypt(
        "cat >/dev/null\necho 'age: error: failed to write output: No space left on device' >&2\nexit 1",
    );
    h.inject(&fault);
    let (o, _) = restore_unit_b(&h);
    h.assert_fired(&fault, "a slice is decrypted");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("FATAL: writing slice")
            && o.stderr.contains("is full or not writable")
            && o.stderr.contains("--work DIR"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("could not decrypt"), "{}", o.stderr);
    assert!(!o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);

    let t = compressed("xz");
    let h = Heir::of(t);
    h.put_tool(
        "xz",
        "#!/bin/sh\ncat >/dev/null\necho 'xz: (stdout): Write error: No space left on device' >&2\nexit 1\n",
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("FATAL: writing slice") && o.stderr.contains("is full or not writable"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("decoded length"), "{}", o.stderr);
}

/// A work directory that fills while a slice comes off the tape ends the
/// run, saying so; the slice is neither unreadable nor damaged.
#[test]
fn a_full_work_directory_while_a_slice_is_read_ends_the_run_and_is_not_damage() {
    let t = two();
    let h = Heir::of(t);
    let bad = t.slice_positions()[1];
    let fault = faults::tape_copy_full(Some(t.size_of(bad)));
    h.inject(&fault);
    let (o, _) = restore_unit_b(&h);
    h.assert_fired(&fault, "the tape copy fills");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!(
            "reading tape file {bad} into the work directory failed"
        )) && o
            .stderr
            .contains("cannot take it: it is full, or not writable"),
        "{}",
        o.stderr
    );
    for bad_words in ["could not be read at file", "differs from the front index"] {
        assert!(!o.stderr.contains(bad_words), "{bad_words}: {}", o.stderr);
    }
}

/// The encrypted slice is hashed as it streams off the tape into the work
/// directory, so a copy cut short while every byte streamed whole would pass
/// the hash: it is caught by its length, or by tee's words, and said to be
/// the work directory's, never the tape's.
#[test]
fn a_copy_of_a_slice_cut_short_while_its_bytes_stream_whole_is_the_work_directorys() {
    let t = two();
    let bad = t.slice_positions()[1];
    for loud in [true, false] {
        let h = Heir::of(t);
        h.inject(&faults::copy_cut_short(work::SLICE, loud));
        let (o, _) = restore_unit_b(&h);
        assert!(
            h.root.path().join("state/tee.cut").exists(),
            "loud={loud}: the copy went through tee: {}",
            o.all()
        );
        assert_eq!(o.code, 1, "loud={loud}: {}", o.all());
        assert!(
            o.stderr
                .contains("cannot take it: it is full, or not writable"),
            "loud={loud}: {}",
            o.stderr
        );
        if loud {
            assert!(
                o.stderr.contains(&format!(
                    "reading tape file {bad} into the work directory failed"
                )),
                "{}",
                o.stderr
            );
        } else {
            assert!(
                o.stderr
                    .contains("into the work directory failed: the copy holds 1000 of the")
                    && o.stderr
                        .contains(&format!("bytes read from tape file {bad}")),
                "{}",
                o.stderr
            );
        }
        for bad_words in [
            "could not be read at file",
            "differs from the front index",
            "could not decrypt",
            "RESTORE COMPLETE",
        ] {
            assert!(
                !o.all().contains(bad_words),
                "loud={loud} {bad_words}: {}",
                o.all()
            );
        }
    }
}

/// The plain cut is hashed as it streams into the work directory too: a copy
/// cut short while every byte streamed whole is caught by tee's words (a
/// full work directory, which ends the run) or by its length (the decoded
/// length the manifest states), for a plain unit and a compressed one. It
/// never reaches tar as a slice that passed.
#[test]
fn a_plain_cut_cut_short_while_its_bytes_stream_whole_is_caught() {
    for alg in [None, Some("xz")] {
        for loud in [true, false] {
            let (t, who) = match alg {
                None => (two(), Who::TenantB),
                Some(a) => (compressed(a), Who::TenantA),
            };
            let h = Heir::of(t);
            h.inject(&faults::copy_cut_short(work::PLAIN_CUT, loud));
            let dest = h.dest("out");
            let o = h.run(&[
                "--restore",
                "--key",
                &key(&h, who),
                "--to",
                dest.to_str().unwrap(),
            ]);
            let all = o.all();
            assert!(
                h.root.path().join("state/tee.cut").exists(),
                "{alg:?} loud={loud}: the cut went through tee: {all}"
            );
            assert_eq!(o.code, 1, "{alg:?} loud={loud}: {all}");
            assert!(
                !all.contains("RESTORE COMPLETE"),
                "{alg:?} loud={loud}: {all}"
            );
            if loud {
                assert!(
                    o.stderr.contains("FATAL: writing slice")
                        && o.stderr.contains("No space left on device")
                        && o.stderr.contains("is full or not writable"),
                    "{alg:?}: {}",
                    o.stderr
                );
                assert!(
                    !o.stderr.contains("decoded length"),
                    "{alg:?}: {}",
                    o.stderr
                );
            } else {
                assert!(
                    o.stderr
                        .contains("its decoded length is 1000 bytes and the manifest says"),
                    "{alg:?}: {}",
                    o.stderr
                );
                assert!(
                    o.stdout.contains("RESTORE INCOMPLETE"),
                    "{alg:?}: {}",
                    o.stdout
                );
            }
            assert!(
                !all.contains("could not decrypt"),
                "{alg:?} loud={loud}: {all}"
            );
        }
    }
}

// ---- the low findings of #525 and the rest of the traps ----

/// A2: the script keeps no list of process ids to kill at the end. The one
/// it kills is the read ahead's (`ahead_kill`): a job this shell has not yet
/// waited for, so its id cannot have passed to another process, and its
/// process group.
#[test]
fn the_script_never_kills_a_process_id_it_remembers() {
    let text = tapectl::volume::heir::RESTORE_SH;
    assert!(!text.contains("BG_PIDS"), "no list of process ids");
    assert!(!text.contains("kill -KILL"), "no SIGKILL at exit");
    let body = |name: &str| {
        text.split(&format!("\n{name}() {{\n"))
            .nth(1)
            .and_then(|r| r.split("\n}\n").next())
            .unwrap_or_else(|| panic!("{name}"))
    };
    let (kill, running) = (body("ahead_kill"), body("ahead_running"));
    assert!(kill.contains("kill -TERM"), "the positive control: {kill}");
    assert!(
        running.contains("kill -0") && !running.contains("kill -TERM"),
        "ahead_running only asks: {running}"
    );
    let outside = text.replace(kill, "").replace(running, "");
    for line in outside.lines() {
        let code = line.split('#').next().unwrap_or("");
        assert!(
            !code.contains("kill -") && !code.contains("kill \""),
            "only ahead_kill kills: {line}"
        );
    }
    assert!(
        !text.contains("mkfifo"),
        "no FIFO to read, or to fail on exFAT"
    );
}

/// A8: a `df` that exits non-zero ends no mode silently.
#[test]
fn a_failing_df_is_warned_about_and_the_restore_goes_on() {
    let t = two();
    let h = Heir::of(t);
    h.put_tool("df", "#!/bin/sh\nexit 1\n");
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr.contains("cannot measure the free space"),
        "{}",
        o.stderr
    );
    assert_restored(t, UNIT_A, &dest);
}

#[test]
fn the_space_check_refuses_before_any_slice_is_read_and_no_space_check_skips_it() {
    let t = two();
    let h = Heir::of(t);
    h.put_tool(
        "df",
        "#!/bin/sh\necho 'Filesystem 1024-blocks Used Available Capacity Mounted on'\necho '/dev/x 100 0 7 0% /'\n",
    );
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("bytes free and this needs about")
            && o.stderr.contains("--no-space-check skips this check"),
        "{}",
        o.stderr
    );
    let slices = t.slice_positions();
    assert!(
        h.dd_reads().iter().all(|p| !slices.contains(p)),
        "no slice was read"
    );
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest.to_str().unwrap(),
        "--no-space-check",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
}

/// The file check reads names a `sha256sum` quotes with a backslash (GNU's
/// `\name`), and a unit with a backslash in a file name restores and checks.
#[test]
fn a_sha256sum_that_quotes_names_and_a_name_with_a_backslash_check_out() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("sha256sum").unwrap();
    h.put_tool(
        "sha256sum",
        &format!(
            "#!/bin/bash\n{real} \"$@\" | while IFS= read -r l; do\n  case \"$l\" in\n    *'\\\\'*) printf '\\\\%s\\n' \"$l\" ;;\n    *) printf '%s\\n' \"$l\" ;;\n  esac\ndone\nexit ${{PIPESTATUS[0]}}\n",
            real = real.display()
        ),
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
    assert!(dest.join("odd\\back name.txt").exists());
    assert_restored(t, UNIT_B, &dest);
    // And the file check does see a damaged file with such a name.
    let h = Heir::of(t);
    let real_tar = heir::host_tool("tar").unwrap();
    h.put_tool("tar", &heir::dropping_tar(&real_tar, "odd\\back name.txt"));
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    assert!(
        list.lines().any(|l| l == "odd\\\\back name.txt"),
        "escaped as the index escapes: {list}"
    );
}

/// A failed read forces a rewind before the next one, so a read never lands
/// on the wrong file; a status that disagrees with the head is not trusted.
#[test]
fn a_failed_read_forces_a_rewind_and_a_status_that_lies_is_not_trusted() {
    let t = two();
    let h = Heir::of(t);
    let slices = t.slice_positions();
    let o = h.run_with(&["--verify"], &[("FAKE_DD_FAIL", &slices[0].to_string())]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout
            .contains(&format!("FAIL  {:4}  data_slice", slices[0]))
            && o.stdout
                .contains(&format!("PASS  {:4}  data_slice", slices[1])),
        "the file after a failed read is still the right file: {}",
        o.stdout
    );
    assert!(h.count_ops("mt rewind") >= 2, "{:?}", h.ops());
    let h = Heir::of(t);
    let o = h.run_with(&["--verify"], &[("FAKE_MT_STATUS_LIE", "1")]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stderr.contains("rewinding to be sure"), "{}", o.stderr);
}

/// The label is shown as it is, with the characters a label may hold.
#[test]
fn the_labels_characters_come_through_the_messages() {
    let t = two();
    let h = Heir::of(t);
    let o = h.run(&["--info"]);
    assert!(
        o.stdout.contains(&format!(
            "Tape: {LABEL}   uuid a1b2c3d4-e5f6-4789-a123-456789abcdef"
        )),
        "{}",
        o.stdout
    );
    let _ = (TENANT_A, TENANT_B);
}

// ---- the id map, the list, the signals, and a check that checked nothing ----

/// §7.4: after a restore it prints the damaged-file list, the id map of each
/// unit restored (never acted on), and which tar it used.
#[test]
fn a_restore_prints_the_id_map_the_damaged_list_and_the_tar_it_used() {
    use std::os::unix::fs::MetadataExt;
    let t = two();
    let h = Heir::of(t);
    let uid = std::fs::metadata(".").unwrap().uid();
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("Who the ids were") && o.stdout.contains("never remaps them by name"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains(&format!("  user  {uid}  ")),
        "the id map names the owner of the made files ({uid}): {}",
        o.stdout
    );
    assert!(
        o.stdout.contains("The tar used: tar (GNU tar)")
            && o.stdout.contains("What it does not restore:"),
        "{}",
        o.stdout
    );
    // A restore with a damaged slice prints the list itself, not only where it is.
    let h = Heir::of(t);
    h.flip(t.slice_positions()[2], 500);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    for path in list.lines().skip(1) {
        assert!(
            o.stdout.contains(&format!("  {path}")),
            "{path}: {}",
            o.stdout
        );
    }
}

/// #525 A9, as T6.4-1 (#552) changed it: a `sha256sum -c` that checked nothing
/// (it prints nothing and exits 0) is never taken for a pass, and no name is
/// read back from it. Every file is then hashed alone, so the restore is whole
/// only because each file's own hash matched; a file the disk damaged is still
/// the one listed. The old assertion (every file damaged) held only because
/// the check read names back from `-c`'s output.
#[test]
fn a_file_check_that_checked_nothing_does_not_say_the_files_match() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("sha256sum").unwrap();
    // Silent on `-c`, itself otherwise (the script hashes slices and envelopes
    // with it too).
    h.put_tool(
        "sha256sum",
        &format!(
            "#!/bin/bash\nfor a; do if [ \"$a\" = -c ]; then exit 0; fi; done\nexec {} \"$@\"\n",
            real.display()
        ),
    );
    let tar = heir::host_tool("tar").unwrap();
    h.put_tool("tar", &heir::corrupting_tar(&tar, "notes.txt"));
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(!o.stdout.contains("match the sha256"), "{}", o.stdout);
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    assert_eq!(
        list.lines().skip(1).collect::<Vec<_>>(),
        ["notes.txt"],
        "{list}"
    );
}

/// Ctrl-C, a hangup or a kill leave no work directory behind.
#[test]
fn a_kill_leaves_no_work_directory_behind() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    // A tar that takes its time on the first envelope.
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\nfor a; do case \"$a\" in --version) exec {real} \"$a\" ;; esac; done\nsleep 4\nexec {real} \"$@\"\n",
            real = real.display()
        ),
    );
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let mut c = h.command(&["--restore", "--key", &ka, "--to", dest.to_str().unwrap()]);
    let mut child = c.spawn().unwrap();
    let work_seen = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::fs::read_dir(&dest).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tapectl-work")
        })
    });
    assert!(work_seen, "the work directory is made inside --to");
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = child.wait().unwrap();
    assert_ne!(status.code(), Some(0));
    assert!(
        std::fs::read_dir(&dest).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tapectl-work")),
        "no work directory is left in --to"
    );
}

/// With no seal the end of the tape is not known: a slice that is not there
/// is a bad slice (R2), never a hang, and what is there restores.
#[test]
fn a_restore_from_an_unsealed_tape_leaves_out_the_slices_that_are_not_there() {
    let t = two();
    let h = Heir::of(t);
    // The tape stops inside the big unit's slices, with no seal.
    let slices = t.slice_positions();
    h.cut_after(slices[3] + 1);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stderr.contains("read as unsealed"), "{}", o.stderr);
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    assert!(list.lines().count() > 2, "{list}");
}

/// A key may be given more than once: each is offered to age together, for
/// the envelope and for every slice; a key file that is missing is named
/// before the tape is read.
#[test]
fn a_key_may_be_repeated_and_each_is_offered_to_age() {
    let t = two();
    let h = Heir::of(t);
    let (_dir, stranger) = tempfile_key();
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        stranger.to_str().unwrap(),
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
    let h = Heir::of(t);
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--key",
        "/no/such/second/key",
        "--to",
        "/nowhere",
    ]);
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("/no/such/second/key"), "{}", o.stderr);
    assert!(h.ops().is_empty(), "named before the tape is read");
}

/// Rung 2 of the degradation ladder: a front index that is gone is replaced
/// by the seal marker's own copy of it, loudly, and the restore goes on from
/// that map (every file is still checked against its hash).
#[test]
fn a_damaged_front_index_falls_back_to_the_seals_copy_and_restores() {
    let t = two();
    let h = Heir::of(t);
    h.replace(3, b"this is not a front index");
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr
            .contains("falling back to the seal marker's own copy of it"),
        "{}",
        o.stderr
    );
    assert!(
        o.stdout
            .contains("The map is read from the the seal marker's copy")
            || o.stdout
                .contains("the seal marker's copy of the front index"),
        "{}",
        o.stdout
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
    // With the seal gone as well there is no map at all, and the script says
    // how to go on by hand.
    let h = Heir::of(t);
    h.replace(3, b"nothing");
    h.cut_after(t.files.len() - 1);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("there is no map of the tape") && o.stderr.contains("fsf N"),
        "{}",
        o.stderr
    );
}

/// Q78 (ADR-0012 item 356; `volume-format-v3.md` 1.2 rule 2): File 3 is not
/// held to File 0's `total_files`, as no Rust reader holds it. An interrupted
/// tape with no seal whose File 0 states a count that differs from File 3's
/// entries by a flipped digit still reads its map from File 3; it is not "no
/// map of the tape".
#[test]
fn an_unsealed_tape_whose_file_0_count_differs_from_the_front_index_still_has_its_map() {
    let t = two();
    let file0 = String::from_utf8_lossy(&t.files[0])
        .trim_end_matches('\0')
        .to_string();
    let line = format!("\ntotal_files = {}\n", t.files.len());
    assert!(file0.contains(&line), "{file0}");
    let flipped = format!("\ntotal_files = {}\n", t.files.len() + 10);
    let h = Heir::of(t);
    h.replace(0, file0.replacen(&line, &flipped, 1).as_bytes());
    // No seal: File 3 is the only map there is.
    h.cut_after(t.files.len() - 1);
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        !o.stderr.contains("there is no map of the tape")
            && !o.stderr.contains("the front index is not consistent"),
        "{}",
        o.stderr
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &dest);
}

// ---- a seal that disagrees with the front index; the gaps of the ledger ----

/// §7.2 step 3 with R2: a seal that parses but does not bind File 3 reads as
/// UNSEALED. Its `ended_after` is not used, and the two ends are said to
/// disagree, naming both hashes. Here the full tape's seal is replaced by the
/// short tape's (a seal that parses, ending after slice 1, binding another
/// File 3); every slice is on the directory tape, past that `ended_after`
/// too, and the restore reads them.
#[test]
fn a_seal_that_does_not_bind_file_3_reads_as_unsealed_and_its_ended_after_is_not_used() {
    let t = two();
    let other = short();
    let h = Heir::of(t);
    let last = t.files.len() - 1;
    h.replace(last, other.files.last().unwrap());
    let ended_by_seal = other.ended_after();
    assert!(
        t.slice_positions().iter().any(|p| *p > ended_by_seal),
        "a slice lies past the seal's ended_after"
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_restored(t, UNIT_B, &dest);
    assert!(
        o.stderr
            .matches("the two ends of the tape disagree")
            .count()
            == 1
            && o.stderr.contains("read as unsealed")
            && o.stderr.contains("the seal's ended_after is not used"),
        "{}",
        o.stderr
    );
    // Both hashes are named: the seal's, and File 3's.
    let seal = String::from_utf8_lossy(other.files.last().unwrap()).into_owned();
    let bound = seal
        .lines()
        .find_map(|l| l.strip_prefix("front_index_sha256 = \""))
        .unwrap()
        .trim_end_matches('"')
        .to_string();
    assert!(o.stderr.contains(&bound), "{}", o.stderr);
    let o = h.run(&["--info"]);
    assert!(o.stdout.contains("present but NOT TRUSTED"), "{}", o.stdout);
}

fn awk_program(name: &str) -> String {
    let text = tapectl::volume::heir::RESTORE_SH;
    let start = text.find(&format!("\n{name}='")).unwrap() + name.len() + 3;
    let end = text[start..].find("\n'\n").unwrap() + start;
    text[start..end].to_string()
}

/// A key a unit's block does not own, written in another table (`[manifest]`,
/// a slice's table), never retargets the selector: each awk reads `name`,
/// `uuid`, `stage_set_id` and the rest only in the `[[units]]` head, and a
/// slice key only in the slice's own table.
#[test]
fn a_key_outside_the_units_own_table_does_not_retarget_the_manifest_selector() {
    let manifest = r#"[manifest]
volume = "V"
name = "decoy-manifest"
uuid = "decoy-uuid"

[[units]]
name = "alpha"
uuid = "uuid-alpha"
snapshot_version = 1
stage_set_id = 7
payload = "tar"
stream_bytes = 100
file_table = "tables/a.tsv"
id_map = "tables/a.ids.tsv"

[[units.slices]]
number = 1
name = "decoy-slice"
stage_set_id = 99
tape_position = 5
size_bytes = 60
encrypted_bytes = 80
sha256_plain = "pp1"
sha256_encrypted = "ee1"

[[units.slices]]
number = 2
tape_position = 6
size_bytes = 40
encrypted_bytes = 60
sha256_plain = "pp2"
sha256_encrypted = "ee2"
continues = true

[[units]]
name = "beta"
uuid = "uuid-beta"
snapshot_version = 2
stage_set_id = 8
payload = "tar"
stream_bytes = 10
file_table = "tables/b.tsv"
compression = "gzip"

[[units.slices]]
number = 1
size_bytes = 10
encrypted_bytes = 30
sha256_plain = "pb1"
sha256_encrypted = "eb1"
"#;
    let units_prog = awk_program("AWK_UNITS");
    let slices_prog = awk_program("AWK_SLICES");
    let dir = tempfile::tempdir().unwrap();
    let m = dir.path().join("MANIFEST.toml");
    std::fs::write(&m, manifest).unwrap();
    let mut ran = 0;
    for (name, body) in awks() {
        let wrapper = dir.path().join("awk-under-test");
        std::fs::write(&wrapper, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(
            &wrapper,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let units = std::process::Command::new(&wrapper)
            .args(["-v", "pos=4", &units_prog])
            .arg(&m)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&units.stdout),
            "4|1|alpha|1|7|uuid-alpha||100|tables/a.tsv|tables/a.ids.tsv|2\n\
             4|2|beta|2|8|uuid-beta|gzip|10|tables/b.tsv||1\n",
            "{name}"
        );
        let slices = std::process::Command::new(&wrapper)
            .args(["-v", "want=1", &slices_prog])
            .arg(&m)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&slices.stdout),
            "1|5|60|80|pp1|ee1|\n2|6|40|60|pp2|ee2|true\n",
            "{name}"
        );
        let slices = std::process::Command::new(&wrapper)
            .args(["-v", "want=2", &slices_prog])
            .arg(&m)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&slices.stdout),
            "1||10|30|pb1|eb1|\n",
            "{name}"
        );
        ran += 1;
    }
    assert!(ran > 0, "at least one awk ran");
}

/// 2.5.0's keys and tables are nothing to the script: `staged_by_tapectl`,
/// `snapshot_taken_at` and the left-out totals in a unit's head, and
/// `[[units.left_out]]` tables before its slices, their patterns reading as
/// the keys the selectors look for, give the very lines the manifest without
/// them gives.
#[test]
fn what_a_unit_left_out_is_nothing_to_the_manifest_selectors() {
    let old = r#"[manifest]
volume = "V"
tenant = "t"
created_at = "2026-11-20T09:15:02Z"

[[units]]
name = "alpha"
uuid = "uuid-alpha"
snapshot_version = 1
stage_set_id = 7
payload = "tar"
stream_bytes = 100
file_table = "tables/a.tsv"
id_map = "tables/a.ids.tsv"
tar_version = "tar (GNU tar) 1.35"
compression = "zstd"

[[units.slices]]
number = 1
tape_position = 5
size_bytes = 60
encrypted_bytes = 80
sha256_plain = "pp1"
sha256_encrypted = "ee1"

[[units]]
name = "beta"
uuid = "uuid-beta"
snapshot_version = 2
stage_set_id = 8
payload = "tar"
stream_bytes = 10
file_table = "tables/b.tsv"

[[units.slices]]
number = 1
size_bytes = 10
encrypted_bytes = 30
sha256_plain = "pb1"
sha256_encrypted = "eb1"
"#;
    let new = old
        .replace(
            "compression = \"zstd\"\n\n",
            r#"compression = "zstd"
staged_by_tapectl = "2.5.0"
snapshot_taken_at = "2026-11-20T09:15:02Z"
left_out_files = 4
left_out_bytes = 10

[[units.left_out]]
reason = "pattern"
pattern = "name = *.iso"
files = 1
bytes = 4

[[units.left_out]]
reason = "pattern"
pattern = "number = 9\n[[units]]\nuuid = \"x\""
files = 2
bytes = 6

[[units.left_out]]
reason = "socket"
files = 1
bytes = 0

"#,
        )
        .replace(
            "file_table = \"tables/b.tsv\"\n",
            "file_table = \"tables/b.tsv\"\nleft_out_files = 0\nleft_out_bytes = 0\n",
        );
    // It is a manifest as `manifest.rs` writes one, the pattern's newlines
    // and quotes escaped.
    let parsed = tapectl::volume::manifest::Manifest::from_toml(&new).expect("valid TOML");
    let left = parsed.units[0].recorded.left_out.as_ref().unwrap();
    assert_eq!(
        left.by[1].pattern.as_deref(),
        Some("number = 9\n[[units]]\nuuid = \"x\"")
    );
    assert_eq!(parsed.to_toml().matches("[[units.left_out]]").count(), 3);
    assert_eq!(parsed.units[1].recorded.left_out, Some(Default::default()));
    let dir = tempfile::tempdir().unwrap();
    let mut ran = 0;
    for (name, body) in awks() {
        let wrapper = dir.path().join("awk-under-test");
        std::fs::write(&wrapper, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(
            &wrapper,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        for (args, prog, want) in [
            (
                "pos=4",
                "AWK_UNITS",
                "4|1|alpha|1|7|uuid-alpha|zstd|100|tables/a.tsv|tables/a.ids.tsv|1\n\
                 4|2|beta|2|8|uuid-beta||10|tables/b.tsv||1\n",
            ),
            ("want=1", "AWK_SLICES", "1|5|60|80|pp1|ee1|\n"),
            ("want=2", "AWK_SLICES", "1||10|30|pb1|eb1|\n"),
        ] {
            for (which, manifest) in [("without", old), ("with", &new)] {
                let m = dir.path().join("MANIFEST.toml");
                std::fs::write(&m, manifest).unwrap();
                let out = std::process::Command::new(&wrapper)
                    .args(["-v", args, &awk_program(prog)])
                    .arg(&m)
                    .output()
                    .unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    want,
                    "{name}, {prog} {args}, {which} the new keys"
                );
            }
        }
        ran += 1;
    }
    assert!(ran > 0, "at least one awk ran");
}

/// A unit that two envelopes list (the escrow key opens the operator's and
/// the tenant's): `--find-envelope` shows it ONCE, naming both envelopes
/// (#548 T6.2-2), and `--list` and `--restore` pick ONE block: the one with
/// the file table, the tenant envelope's, version 1 (the only version staged).
#[test]
fn a_unit_listed_by_two_envelopes_is_picked_once_from_the_one_with_the_file_table() {
    let t = two();
    let h = Heir::of(t);
    let esc = key(&h, Who::Escrow);
    let o = h.run(&["--find-envelope", "--key", &esc]);
    assert_eq!(o.code, 0, "{}", o.all());
    let rows = o
        .stdout
        .lines()
        .filter(|l| l.contains(&format!("  {UNIT_A}  version 1")))
        .count();
    assert_eq!(rows, 1, "one line per unit and version: {}", o.stdout);
    let line = o
        .stdout
        .lines()
        .find(|l| l.contains(&format!("  {UNIT_A}  version 1")))
        .unwrap();
    assert!(
        line.contains("envelopes at files ") && line.contains(", "),
        "the line names both envelopes: {line}"
    );
    let o = h.run(&["--list", "--key", &esc, "--unit", UNIT_A]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(
        o.stdout
            .matches(&format!("Unit {UNIT_A}  version 1"))
            .count(),
        1,
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains(&format!("{UNIT_A}-small.txt")),
        "{}",
        o.stdout
    );
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &esc,
        "--to",
        dest.to_str().unwrap(),
        "--unit",
        UNIT_A,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("version 1: "), "{}", o.stdout);
    assert_restored(t, UNIT_A, &dest);
}

/// The space check splits its need across two file systems: the files are
/// counted against `--to`'s and one slice twice against `--work`'s; on one
/// file system the two add. `df` is a stand-in that names a device for each
/// path and gives each 880 KiB: between what this tape's envelopes need of
/// the work directory (838,842 bytes, the keys a staging was proved with
/// included) and what the unit's files and slices need together.
#[test]
fn the_space_need_is_split_across_two_file_systems_and_added_on_one() {
    let t = two();
    let df = |h: &Heir| {
        h.put_tool(
            "df",
            "#!/bin/sh\nfor a; do last=$a; done\ncase \"$last\" in\n  *workdir*) dev=/dev/work ;;\n  *) dev=/dev/dest ;;\nesac\necho 'Filesystem 1024-blocks Used Available Capacity Mounted on'\necho \"$dev 999999 0 880 0% /\"\n",
        );
    };
    // Two file systems: each need fits its own.
    let h = Heir::of(t);
    df(&h);
    let work = h.dest("workdir");
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
        "--work",
        work.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    // One file system (the work directory is inside --to): the needs add up
    // past what it has.
    let h = Heir::of(t);
    df(&h);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantB),
        "--to",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("needs its files, and the work directory one slice twice:")
            && o.stderr
                .contains(" has 901120 bytes free and this needs about"),
        "{}",
        o.stderr
    );
}

// ---- named paths, the one repair, the index (the plan's T4.11) ----

/// Two tapes written from the same stagings: the same units, versions and
/// keys, two labels (`HEIR01`, `HEIR02`), each of which a test may damage.
fn copies() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.copies = 2;
        Tape::build_series(&shape)
    })
}

/// The first tape of one unit and, written from its second staging after
/// `unit tag` rewrote the dotfile, a second tape of the same Version (#528).
fn restaged_dotfile() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.restage = heir::Restage::Dotfile;
        Tape::build_series(&shape)
    })
}

/// The first tape (Version 1) and a second tape of Version 2 of the same unit.
fn restaged_content() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.restage = heir::Restage::Content;
        Tape::build_series(&shape)
    })
}

/// A whole tape and a second one that ended early, inside the second slice of
/// the plan: the big unit has only its first slice on it, a range.
fn whole_and_range() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.copies = 2;
        shape.warning_in_slice = Some(1);
        shape.warn_tape = 1;
        Tape::build_series(&shape)
    })
}

/// The tape position of slice `n` (1-based) of `unit` on `t`, whose units lie
/// on it in staging order.
fn slice_pos(t: &Tape, unit: &str, n: usize) -> usize {
    let mut base = 0;
    for u in &t.units {
        if u.name == unit {
            break;
        }
        base += u.slices;
    }
    t.slice_positions()[base + n - 1]
}

/// The data slices a run read from the tape, in order.
fn data_reads(t: &Tape, h: &Heir) -> Vec<usize> {
    let slices = t.slice_positions();
    let end = t.ended_after();
    h.dd_reads()
        .into_iter()
        .filter(|p| slices.contains(p) && *p <= end)
        .collect()
}

/// The slices the members named by `listed` (escaped paths) are in, and the
/// slice of the first name of a hard link among them (it is brought too).
fn slices_needed(
    t: &Tape,
    rows: &[Row],
    unit: &str,
    listed: &[String],
) -> std::collections::BTreeSet<usize> {
    let mut out = std::collections::BTreeSet::new();
    for p in listed {
        let r = row_esc(rows, p);
        out.insert(slice_pos(t, unit, r.1));
        if r.0 == "h" {
            // The table's sort puts `<unit>-hardlink.txt` before its link.
            out.insert(slice_pos(
                t,
                unit,
                row(rows, &format!("{unit}-hardlink.txt")).1,
            ));
        }
    }
    out
}

/// One row of `--list`: kind, slice, bytes and path (the path as printed).
type Row = (String, usize, u64, String);

fn list_rows(h: &Heir, key_file: &str, unit: &str) -> Vec<Row> {
    let o = h.run(&["--list", "--key", key_file, "--unit", unit]);
    assert_eq!(o.code, 0, "{}", o.all());
    fn tok(s: &str) -> (&str, &str) {
        let s = s.trim_start();
        match s.find(char::is_whitespace) {
            Some(i) => (&s[..i], s[i..].trim_start()),
            None => (s, ""),
        }
    }
    o.stdout
        .lines()
        .filter_map(|l| {
            let (kind, rest) = tok(l);
            if kind.len() != 1 || !"fdlhpcb".contains(kind) {
                return None;
            }
            let (slice, rest) = tok(rest);
            let (bytes, path) = tok(rest);
            Some((
                kind.to_string(),
                slice.parse().ok()?,
                bytes.parse().ok()?,
                path.split("  -> ").next().unwrap().to_string(),
            ))
        })
        .collect()
}

/// The row of `path`; `--list` prints a path as the table writes it, escaped.
fn row<'a>(rows: &'a [Row], path: &str) -> &'a Row {
    row_esc(rows, &escaped(path))
}

fn row_esc<'a>(rows: &'a [Row], escaped_path: &str) -> &'a Row {
    rows.iter()
        .find(|r| r.3 == escaped_path)
        .unwrap_or_else(|| panic!("no row for {escaped_path}: {rows:?}"))
}

fn unit_slices(t: &Tape, unit: &str) -> usize {
    t.units.iter().find(|u| u.name == unit).unwrap().slices
}

fn damaged_list(dest: &Path) -> Vec<String> {
    std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt"))
        .unwrap_or_default()
        .lines()
        .skip(1)
        .map(str::to_string)
        .collect()
}

fn dest_str(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// #518's defect was a path restore that read the wrong slices and exited 0.
/// One file of a unit of many slices: the stand-in `dd`'s log says WHICH tape
/// files were read (the front matter, then the one slice that holds the
/// file's member and no other), and the file is right.
#[test]
fn a_path_restore_reads_only_the_slice_that_holds_the_file_and_the_file_is_right() {
    let t = two();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let rows = list_rows(&h, &kb, UNIT_B);
    let n = unit_slices(t, UNIT_B);
    assert!(n >= 4, "a unit of many slices: {n}");
    let (_, slice, _, _) = row(&rows, "inner/mid-3.dat");
    assert!(
        *slice > 1 && *slice < n,
        "a file in the middle of the unit, not in its first or last slice: {slice} of {n}"
    );
    let dest = h.dest("one");
    h.reset_ops();
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        "inner/mid-3.dat",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(
        data_reads(t, &h),
        vec![slice_pos(t, UNIT_B, *slice)],
        "only the slice that holds the member was read: {:?}",
        h.ops()
    );
    let got = heir::tree(&dest);
    let (_, want) = unit_files(t, UNIT_B)
        .iter()
        .find(|(p, _)| p == "inner/mid-3.dat")
        .unwrap();
    assert_eq!(got.len(), 1, "{:?}", got.keys());
    assert_eq!(got.get("inner/mid-3.dat"), Some(want));
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
    assert!(
        o.stdout.contains("File check: all 1 regular file(s) named"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("Who the ids were"),
        "a path restore prints the id map too: {}",
        o.stdout
    );
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
}

/// Two paths in two slices read those two slices, in order, once each; a
/// compressed unit is cut by the offsets of the stream, after decompression.
#[test]
fn paths_in_two_slices_read_those_two_slices_once_each_for_every_algorithm() {
    for (label, t) in [
        ("none", two()),
        ("gzip", compressed("gzip")),
        ("xz", compressed("xz")),
        ("zstd", compressed("zstd")),
    ] {
        let unit = if label == "none" { UNIT_B } else { UNIT_A };
        let who = if label == "none" {
            Who::TenantB
        } else {
            Who::TenantA
        };
        let h = Heir::of(t);
        let k = key(&h, who);
        let rows = list_rows(&h, &k, unit);
        let first = format!("inner/{unit}-deep.dat");
        let (_, s1, _, _) = row(&rows, &first);
        let (_, s2, _, _) = row(&rows, "notes.txt");
        let dest = h.dest("two");
        h.reset_ops();
        let o = h.run(&[
            "--restore",
            "--key",
            &k,
            "--to",
            dest_str(&dest),
            "--unit",
            unit,
            "--path",
            "notes.txt",
            "--path",
            &first,
        ]);
        assert_eq!(o.code, 0, "{label}: {}", o.all());
        let mut want = vec![slice_pos(t, unit, *s1), slice_pos(t, unit, *s2)];
        want.sort_unstable();
        want.dedup();
        assert_eq!(data_reads(t, &h), want, "{label}: {:?}", h.ops());
        let got = heir::tree(&dest);
        assert_eq!(got.len(), 2, "{label}: {:?}", got.keys());
        for (path, bytes) in unit_files(t, unit) {
            if let Some(have) = got.get(path) {
                assert_eq!(have, bytes, "{label}: {path}");
            }
        }
    }
}

/// A long member's run is read piece by piece, and the member is whole; its
/// first slice is read before its last.
#[test]
fn a_path_in_a_long_members_run_is_fed_piece_by_piece_and_comes_back_whole() {
    let t = two();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let large = format!("{UNIT_B}-large.bin");
    let rows = list_rows(&h, &kb, UNIT_B);
    let (_, first, size, _) = row(&rows, &large);
    assert!(*size > 65_536 * 2, "a run of three slices");
    let dest = h.dest("long");
    h.reset_ops();
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &large,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let want: Vec<usize> = (0..3).map(|i| slice_pos(t, UNIT_B, first + i)).collect();
    assert_eq!(data_reads(t, &h), want, "{:?}", h.ops());
    let got = heir::tree(&dest);
    let (_, bytes) = unit_files(t, UNIT_B)
        .iter()
        .find(|(p, _)| *p == large)
        .unwrap();
    assert_eq!(got.get(&large), Some(bytes));
}

/// A bad LATER piece of a long member ends the tar run: the partial file is
/// removed and the member listed; a path after it still comes back.
#[test]
fn a_path_whose_long_run_breaks_is_removed_and_listed_and_the_next_path_comes_back() {
    let t = two();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let large = format!("{UNIT_B}-large.bin");
    let rows = list_rows(&h, &kb, UNIT_B);
    let (_, first, _, _) = row(&rows, &large);
    let bad = slice_pos(t, UNIT_B, first + 1);
    h.flip(bad, 4000);
    let dest = h.dest("broken");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &large,
        "--path",
        "notes.txt",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("a long file's run broke at a bad slice"),
        "{}",
        o.stderr
    );
    assert!(!dest.join(&large).exists(), "the partial file was removed");
    assert_eq!(damaged_list(&dest), vec![large.clone()]);
    let got = heir::tree(&dest);
    let (_, bytes) = unit_files(t, UNIT_B)
        .iter()
        .find(|(p, _)| p == "notes.txt")
        .unwrap();
    assert_eq!(got.get("notes.txt"), Some(bytes), "the next path is whole");
}

/// A hard link brings its first name's member first; the two are one file.
#[test]
fn a_hard_link_is_restored_with_its_first_name_and_the_two_share_one_file() {
    use std::os::unix::fs::MetadataExt;
    let t = two();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    // The table's sort puts `hardlink.txt` first: `small.txt` is the link.
    let link = format!("{UNIT_A}-small.txt");
    let dest = h.dest("hl");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_A,
        "--path",
        &link,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stderr.contains("hard link(s) among them"), "{}", o.stderr);
    let first = dest.join(format!("{UNIT_A}-hardlink.txt"));
    let a = std::fs::metadata(&first).unwrap();
    let b = std::fs::metadata(dest.join(&link)).unwrap();
    assert_eq!(
        (a.ino(), a.dev()),
        (b.ino(), b.dev()),
        "one file, two names"
    );
    assert!(a.nlink() >= 2);
    assert_eq!(
        std::fs::read(dest.join(&link)).unwrap(),
        unit_files(t, UNIT_A)[0].1
    );
}

/// A folder names its own entry only: nothing under it is restored, and the
/// script says so.
#[test]
fn a_folder_path_restores_the_folder_and_nothing_under_it() {
    let t = two();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("dir");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_A,
        "--path",
        "inner",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(dest.join("inner").is_dir());
    assert_eq!(std::fs::read_dir(dest.join("inner")).unwrap().count(), 0);
    assert!(o.stderr.contains("a folder names only its own entry"));
}

/// A path the table does not have is refused before any slice is read, naming
/// it; nothing in the destination changes.
#[test]
fn a_path_not_in_the_table_is_refused_before_any_slice_is_read() {
    let t = two();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("none");
    h.reset_ops();
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_A,
        "--path",
        "no/such/file",
        "--path",
        "notes.txt",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("no/such/file") && o.stderr.contains("not in the file table"),
        "{}",
        o.stderr
    );
    assert!(data_reads(t, &h).is_empty(), "no slice read: {:?}", h.ops());
    assert!(heir::tree(&dest).is_empty());
}

/// `--path` names a unit: exactly one, and never `--all`; `--path` and
/// `--paths-from` go with `--restore` only.
#[test]
fn path_modes_have_usage_errors_and_are_in_help() {
    let h = Heir::of(two());
    let ka = key(&h, Who::TenantA);
    for (args, word) in [
        (
            vec!["--restore", "--key", &ka, "--to", "/x", "--path", "p"],
            "ONE unit",
        ),
        (
            vec![
                "--restore",
                "--key",
                &ka,
                "--to",
                "/x",
                "--all",
                "--path",
                "p",
            ],
            "ONE unit",
        ),
        (
            vec![
                "--restore",
                "--key",
                &ka,
                "--to",
                "/x",
                "--unit",
                "a",
                "--path",
                "p",
                "--paths-from",
                "l",
            ],
            "give one",
        ),
        (
            vec!["--list", "--key", &ka, "--path", "p"],
            "go with --restore",
        ),
        (
            vec![
                "--restore",
                "--key",
                &ka,
                "--to",
                "/x",
                "--all",
                "--paths-from",
                "l",
            ],
            "ONE unit",
        ),
        (vec!["--key", &ka, "--where"], "needs a value"),
        (vec!["--key", &ka, "--find"], "needs a value"),
        (vec!["--where", "u"], "needs your age key file"),
    ] {
        let o = h.run(&args);
        assert_eq!(o.code, 2, "{args:?}: {}", o.all());
        assert!(o.stderr.contains(word), "{args:?}: {}", o.stderr);
    }
    assert!(h.ops().is_empty(), "a usage error reads no tape");
    let o = h.run(&["--help"]);
    for word in [
        "--path P",
        "--paths-from LIST",
        "--where UNIT",
        "--where --all",
        "--find TEXT",
    ] {
        assert!(o.stdout.contains(word), "{word} is in --help: {}", o.stdout);
    }
}

/// The check of a path restore covers the paths restored and no others: a
/// unit whose other files are not in the destination is no damage.
/// Also with a `sha256sum` that quotes names, and with a name holding a
/// backslash.
#[test]
fn a_path_restore_checks_only_the_paths_it_restored_even_with_a_quoting_sha256sum() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("sha256sum").unwrap();
    h.put_tool(
        "sha256sum",
        &format!(
            "#!/bin/bash\n{real} \"$@\" | while IFS= read -r l; do\n  case \"$l\" in\n    *'\\\\'*) printf '\\\\%s\\n' \"$l\" ;;\n    *) printf '%s\\n' \"$l\" ;;\n  esac\ndone\nexit ${{PIPESTATUS[0]}}\n",
            real = real.display()
        ),
    );
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("quoted");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &escaped("odd\\back name.txt"),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("File check: all 1 regular file(s) named"),
        "{}",
        o.stdout
    );
    assert_eq!(heir::tree(&dest).len(), 1);
}

/// A tar that drops the file at exit 0 (BusyBox does) leaves the path
/// damaged: the check, not tar's status, decides.
#[test]
fn a_path_a_tar_dropped_at_exit_0_is_caught_and_listed() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    h.put_tool("tar", &heir::dropping_tar(&real, "notes.txt"));
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("dropped");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        "notes.txt",
        "--path",
        "inner/mid-1.dat",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout
            .contains("File check: 1 of 2 regular file(s) named"),
        "{}",
        o.stdout
    );
    assert_eq!(damaged_list(&dest), vec!["notes.txt".to_string()]);
}

/// An existing file the path names is refused without `--overwrite`, before
/// any slice is read; with it the file is replaced.
#[test]
fn an_existing_file_is_refused_without_overwrite_and_replaced_with_it() {
    let t = two();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("exists");
    std::fs::write(dest.join("notes.txt"), b"mine").unwrap();
    h.reset_ops();
    let name = format!("{UNIT_A}-small.txt");
    std::fs::write(dest.join(&name), b"mine").unwrap();
    let go = |extra: &[&str]| {
        let mut a = vec![
            "--restore",
            "--key",
            ka.as_str(),
            "--to",
            dest_str(&dest),
            "--unit",
            UNIT_A,
            "--path",
            name.as_str(),
        ];
        a.extend_from_slice(extra);
        h.run(&a)
    };
    let o = go(&[]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stderr.contains("--overwrite"), "{}", o.stderr);
    assert!(data_reads(t, &h).is_empty(), "{:?}", h.ops());
    assert_eq!(std::fs::read(dest.join(&name)).unwrap(), b"mine");
    let o = go(&["--overwrite"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(
        std::fs::read(dest.join(&name)).unwrap(),
        unit_files(t, UNIT_A)[0].1
    );
    // The other file in the destination was not touched.
    assert_eq!(std::fs::read(dest.join("notes.txt")).unwrap(), b"mine");
}

/// A path with a TAB, a newline and a backslash is named as the heir types it
/// and written to the list in the index's escaping, and read back from it.
#[test]
fn a_tab_a_newline_and_a_backslash_in_a_path_round_trip_through_the_list() {
    let t = &copies()[0];
    let t2 = &copies()[1];
    let tab_nl = "tab\tand\nnewline.txt";
    let back = "odd\\back name.txt";
    // Both are named to --path as --list prints them: escaped (item 297).
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("raw");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &escaped(tab_nl),
        "--path",
        &escaped(back),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let got = heir::tree(&dest);
    for p in [tab_nl, back] {
        let (_, bytes) = unit_files(t, UNIT_B).iter().find(|(q, _)| q == p).unwrap();
        assert_eq!(got.get(p), Some(bytes), "{p:?}");
    }
    // The list a restore writes names them in the index's escaping.
    let h1 = Heir::of(t);
    let rows = list_rows(&h1, &kb, UNIT_B);
    let (_, slice, _, _) = row(&rows, back);
    h1.flip(slice_pos(t, UNIT_B, *slice), 300);
    let dest1 = h1.dest("first");
    let o = h1.run(&["--restore", "--key", &kb, "--to", dest_str(&dest1)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let list = damaged_list(&dest1);
    assert!(
        list.iter().any(|l| l == "odd\\\\back name.txt"),
        "a backslash is two: {list:?}"
    );
    // The same slice also holds the TAB-and-newline file or not; whichever
    // were listed come back from the other copy, exactly.
    let h2 = Heir::of(t2);
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest1),
        "--paths-from",
        dest1.join(".tapectl-damaged-files.txt").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_B, &dest1);
    assert!(!dest1.join(".tapectl-damaged-files.txt").exists());
    // A list naming the TAB-and-newline file, escaped, is read as that file.
    let h3 = Heir::of(t2);
    let dest3 = h3.dest("esc");
    let uuid = &t2.unit_uuids[UNIT_B];
    let list_file = h3.root.path().join("my-list.txt");
    std::fs::write(
        &list_file,
        format!(
            "#tapectl-damaged-files\t1\tunit={UNIT_B}\tuuid={uuid}\tversion=1\ntab\\tand\\nnewline.txt\nodd\\\\back name.txt\n"
        ),
    )
    .unwrap();
    let o = h3.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest3),
        "--paths-from",
        list_file.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let got = heir::tree(&dest3);
    assert_eq!(got.len(), 2, "{:?}", got.keys());
    assert!(got.contains_key(tab_nl) && got.contains_key(back));
}

/// The one repair, and the Done-when of T4.11: two copies of one unit and
/// version, each damaged in different files, made whole in two runs. The
/// second run reads only the slices that hold the listed files, the list is
/// removed, and nothing else in the destination is touched.
#[test]
fn two_copies_each_damaged_in_different_files_are_made_whole_in_two_runs() {
    let (t1, t2) = (&copies()[0], &copies()[1]);
    let kb = |h: &Heir| key(h, Who::TenantB);
    let h1 = Heir::of(t1);
    let rows = list_rows(&h1, &kb(&h1), UNIT_B);
    let n = unit_slices(t1, UNIT_B);
    assert!(n >= 5, "{n}");
    // Copy 1 loses the slice of mid-1; copy 2 the slice of notes.txt.
    let (_, s1, _, _) = row(&rows, "inner/mid-1.dat");
    let (_, s2, _, _) = row(&rows, "notes.txt");
    assert_ne!(s1, s2, "different slices, so different files");
    h1.flip(slice_pos(t1, UNIT_B, *s1), 500);
    let dest = h1.dest("unit");
    let o = h1.run(&["--restore", "--key", &kb(&h1), "--to", dest_str(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let list = damaged_list(&dest);
    assert!(list.contains(&"inner/mid-1.dat".to_string()), "{list:?}");
    assert!(!list.contains(&"notes.txt".to_string()), "{list:?}");
    let mut before = heir::tree(&dest);
    before.remove(".tapectl-damaged-files.txt");
    // Copy 2, damaged in notes.txt's slice, repairs the list: the slice it
    // needs is intact, the one it does not is never read.
    let h2 = Heir::of(t2);
    h2.flip(slice_pos(t2, UNIT_B, *s2), 500);
    h2.reset_ops();
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb(&h2),
        "--to",
        dest_str(&dest),
        "--paths-from",
        dest.join(".tapectl-damaged-files.txt").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
    assert!(
        o.stdout.contains("is removed: nothing is left to repair"),
        "{}",
        o.stdout
    );
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
    assert!(
        !data_reads(t2, &h2).contains(&slice_pos(t2, UNIT_B, *s2)),
        "the damaged slice of copy 2 was never needed: {:?}",
        h2.ops()
    );
    assert_restored(t1, UNIT_B, &dest);
    // Nothing beyond the listed paths was written: every file that was whole
    // before is the very same bytes (and the run read only the slices of the
    // listed files).
    for (p, b) in &before {
        assert_eq!(heir::tree(&dest).get(p), Some(b), "{p}");
    }
    let needed = slices_needed(t2, &rows, UNIT_B, &list);
    let read: std::collections::BTreeSet<usize> = data_reads(t2, &h2).into_iter().collect();
    assert_eq!(read, needed, "{:?}", h2.ops());
}

/// A listed file that the second copy also lost stays on the list; the list
/// is rewritten with the paths still damaged and the exit is 1.
#[test]
fn a_repair_whose_files_still_fail_leaves_a_list_with_just_those() {
    let (t1, t2) = (&copies()[0], &copies()[1]);
    let h1 = Heir::of(t1);
    let kb = key(&h1, Who::TenantB);
    let rows = list_rows(&h1, &kb, UNIT_B);
    let (_, s1, _, _) = row(&rows, "inner/mid-1.dat");
    let (_, s2, _, _) = row(&rows, "notes.txt");
    assert_ne!(s1, s2);
    // Copy 1 loses two slices; copy 2 loses one of the same.
    h1.flip(slice_pos(t1, UNIT_B, *s1), 500);
    h1.flip(slice_pos(t1, UNIT_B, *s2), 500);
    let dest = h1.dest("unit");
    let o = h1.run(&["--restore", "--key", &kb, "--to", dest_str(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let list = damaged_list(&dest);
    assert!(list.contains(&"notes.txt".to_string()) && list.contains(&"inner/mid-1.dat".into()));
    let h2 = Heir::of(t2);
    h2.flip(slice_pos(t2, UNIT_B, *s2), 500);
    let list_path = dest.join(".tapectl-damaged-files.txt");
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--paths-from",
        list_path.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{}", o.stdout);
    let left = damaged_list(&dest);
    assert!(left.contains(&"notes.txt".to_string()), "{left:?}");
    assert!(
        !left.contains(&"inner/mid-1.dat".to_string()),
        "the file the second copy had is whole and off the list: {left:?}"
    );
    let got = heir::tree(&dest);
    let (_, want) = unit_files(t1, UNIT_B)
        .iter()
        .find(|(p, _)| p == "inner/mid-1.dat")
        .unwrap();
    assert_eq!(got.get("inner/mid-1.dat"), Some(want));
    // The header of the rewritten list still names this unit and version.
    let first = std::fs::read_to_string(&list_path).unwrap();
    assert!(
        first.starts_with(&format!(
            "#tapectl-damaged-files\t1\tunit={UNIT_B}\tuuid={}\tversion=1\n",
            t1.unit_uuids[UNIT_B]
        )),
        "{first}"
    );
}

/// With a `sha256sum -c` that checks nothing (T6.4-1, #552: no name is read
/// back from it) the repair counts a file as whole only when the file's own
/// hash, taken alone, matched: the repaired file leaves the list, and the run
/// is whole because the hash said so.
#[test]
fn a_repair_with_a_sha256sum_that_checks_nothing_still_hashes_each_file_alone() {
    let (t1, t2) = (&copies()[0], &copies()[1]);
    let h1 = Heir::of(t1);
    let kb = key(&h1, Who::TenantB);
    let rows = list_rows(&h1, &kb, UNIT_B);
    let (_, s1, _, _) = row(&rows, "inner/mid-1.dat");
    h1.flip(slice_pos(t1, UNIT_B, *s1), 500);
    let dest = h1.dest("unit");
    h1.run(&["--restore", "--key", &kb, "--to", dest_str(&dest)]);
    let before = damaged_list(&dest);
    assert!(!before.is_empty());
    let h2 = Heir::of(t2);
    // A sha256sum that prints nothing and exits 0 when it is asked to check.
    let real = heir::host_tool("sha256sum").unwrap();
    h2.put_tool(
        "sha256sum",
        &format!(
            "#!/bin/bash\ncase \"$*\" in *-c*) exit 0 ;; esac\nexec {} \"$@\"\n",
            real.display()
        ),
    );
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--paths-from",
        dest.join(".tapectl-damaged-files.txt").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(damaged_list(&dest).is_empty(), "{}", o.all());
}

/// Another version, another unit (same name, other uuid) and a list that is
/// not a damaged-file list are each refused by name, with nothing read from a
/// slice and the list left as it was.
#[test]
fn a_repair_is_refused_for_another_version_another_unit_or_a_file_that_is_no_list() {
    let first = |h: &Heir, who| key(h, who);
    // A damaged restore of version 2 (the second tape of the series).
    let series = restaged_content();
    let (t_v1, t_v2) = (&series[0], &series[1]);
    let h = Heir::of(t_v2);
    let ka = first(&h, Who::TenantA);
    let rows = list_rows(&h, &ka, UNIT_A);
    let (_, slice, _, _) = row(&rows, &format!("{UNIT_A}-small.txt"));
    h.flip(slice_pos(t_v2, UNIT_A, *slice), 400);
    let dest = h.dest("v2");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest_str(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let list_path = dest.join(".tapectl-damaged-files.txt");
    let list_before = std::fs::read(&list_path).unwrap();
    let tree_before = heir::tree(&dest);
    assert!(
        String::from_utf8_lossy(&list_before).contains("\tversion=2\n"),
        "version 2: {}",
        String::from_utf8_lossy(&list_before)
    );
    // The tape of version 1 of the same unit: another version.
    let h1 = Heir::of(t_v1);
    h1.reset_ops();
    let o = h1.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--paths-from",
        list_path.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("only as version(s) 1") && o.stderr.contains("list is for version 2"),
        "{}",
        o.stderr
    );
    assert!(data_reads(t_v1, &h1).is_empty(), "{:?}", h1.ops());
    // A tape of another home: the same unit NAME, another uuid, another unit.
    let other = Tape::build(&Shape::two());
    let ho = Heir::of(&other);
    let o = ho.run(&[
        "--restore",
        "--key",
        &key(&ho, Who::TenantA),
        "--to",
        dest_str(&dest),
        "--paths-from",
        list_path.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("another unit than the list's"),
        "{}",
        o.stderr
    );
    // A file that is no list.
    let junk = h.root.path().join("junk.txt");
    std::fs::write(&junk, "a\nb\n").unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--paths-from",
        junk.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("is not a damaged-file list"),
        "{}",
        o.stderr
    );
    // A list of a format this script does not know.
    std::fs::write(
        &junk,
        "#tapectl-damaged-files\t2\tunit=a\tuuid=b\tversion=1\n",
    )
    .unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--paths-from",
        junk.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stderr.contains("format 2"), "{}", o.stderr);
    // Through all of that the list and the destination are as they were.
    assert_eq!(std::fs::read(&list_path).unwrap(), list_before);
    assert_eq!(heir::tree(&dest), tree_before);
    // The right tape (this one's own copy is the tape itself, intact) works.
    let h_ok = Heir::of(t_v2);
    let o = h_ok.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--paths-from",
        list_path.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!list_path.exists());
}

/// A listed path the second tape's table does not have is refused before any
/// slice is read, and `--unit` or `--version` that disagree with the list are
/// usage errors.
#[test]
fn a_repair_with_a_path_the_table_lacks_or_a_unit_that_disagrees_is_refused() {
    let t = &copies()[1];
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let uuid = &t.unit_uuids[UNIT_B];
    let list = h.root.path().join("list.txt");
    std::fs::write(
        &list,
        format!("#tapectl-damaged-files\t1\tunit={UNIT_B}\tuuid={uuid}\tversion=1\nnotes.txt\nnot/a/file\n"),
    )
    .unwrap();
    let dest = h.dest("d");
    h.reset_ops();
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--paths-from",
        list.to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stderr.contains("not/a/file"), "{}", o.stderr);
    assert!(data_reads(t, &h).is_empty());
    for extra in [vec!["--unit", "other"], vec!["--version", "9"]] {
        let mut args = vec![
            "--restore",
            "--key",
            kb.as_str(),
            "--to",
            dest_str(&dest),
            "--paths-from",
            list.to_str().unwrap(),
        ];
        args.extend(extra.iter().copied());
        let o = h.run(&args);
        assert_eq!(o.code, 2, "{extra:?}: {}", o.all());
    }
}

/// A lost FOLDER goes on the damaged-file list, as every lost member does; the
/// repair brings its own entry and nothing under it (it reads by offsets and
/// never extracts by name).
#[test]
fn a_lost_folder_is_listed_and_the_repair_brings_its_own_entry_and_nothing_under_it() {
    let (t1, t2) = (&copies()[0], &copies()[1]);
    let h1 = Heir::of(t1);
    let kb = key(&h1, Who::TenantB);
    let rows = list_rows(&h1, &kb, UNIT_B);
    let (kind, dir_slice, _, _) = row(&rows, "inner");
    assert_eq!(kind, "d");
    h1.flip(slice_pos(t1, UNIT_B, *dir_slice), 400);
    let dest = h1.dest("unit");
    let o = h1.run(&["--restore", "--key", &kb, "--to", dest_str(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let list = damaged_list(&dest);
    assert!(
        list.contains(&"inner".to_string()),
        "the folder is on the list: {list:?}"
    );
    // A file under the folder that came back whole from another slice: take
    // it away, to see the repair leave it away.
    let under: Vec<&Row> = rows
        .iter()
        .filter(|r| r.3.starts_with("inner/") && r.1 != *dir_slice)
        .collect();
    let victim = &under
        .first()
        .expect("a file under inner in another slice")
        .3;
    assert!(!list.contains(victim));
    std::fs::remove_file(dest.join(victim)).unwrap();
    // The folder's own entry is gone from the damaged copy: make it so.
    let h2 = Heir::of(t2);
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--paths-from",
        dest.join(".tapectl-damaged-files.txt").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(dest.join("inner").is_dir());
    assert!(
        !dest.join(victim).exists(),
        "the repair did not extract what lies under the folder"
    );
    // Only the listed members were fed: the same slices the list's members
    // begin in, and no others.
    let needed = slices_needed(t2, &rows, UNIT_B, &list);
    let read: std::collections::BTreeSet<usize> = data_reads(t2, &h2).into_iter().collect();
    assert_eq!(read, needed, "{:?}", h2.ops());
}

/// #528: a tape written from a re-stage after `unit tag` rewrote the dotfile
/// states the NEW dotfile's hash in its own table, so the whole restore is
/// complete, the dotfile is the new one, and a path restore of it checks out.
#[test]
fn a_tape_written_from_a_restage_after_a_dotfile_edit_restores_complete() {
    let series = restaged_dotfile();
    let (first, second) = (&series[0], &series[1]);
    assert_eq!(first.unit_uuids[UNIT_A], second.unit_uuids[UNIT_A]);
    let dotfile_of = |t: &Tape| {
        let h = Heir::of(t);
        let ka = key(&h, Who::TenantA);
        let dest = h.dest("whole");
        let o = h.run(&["--restore", "--key", &ka, "--to", dest_str(&dest)]);
        assert_eq!(o.code, 0, "{}", o.all());
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
        assert!(!dest.join(".tapectl-damaged-files.txt").exists());
        let dot = std::fs::read_to_string(dest.join(".tapectl-unit.toml")).unwrap();
        // And by path.
        let one = h.dest("one");
        let o = h.run(&[
            "--restore",
            "--key",
            &ka,
            "--to",
            dest_str(&one),
            "--unit",
            UNIT_A,
            "--path",
            ".tapectl-unit.toml",
        ]);
        assert_eq!(o.code, 0, "{}", o.all());
        assert!(
            o.stdout.contains("File check: all 1 regular file(s) named"),
            "the dotfile is checked against this tape's own table: {}",
            o.stdout
        );
        assert_eq!(
            std::fs::read_to_string(one.join(".tapectl-unit.toml")).unwrap(),
            dot
        );
        dot
    };
    let old = dotfile_of(first);
    let new = dotfile_of(second);
    assert!(!old.contains("re-staged"), "{old}");
    assert!(
        new.contains("re-staged"),
        "the tape of the re-stage holds the new dotfile: {new}"
    );
}

/// A range is a source for the files it holds whole: a copy that ended early
/// restores the listed files whose slices it holds, and the others stay on
/// the list.
#[test]
fn a_range_tape_restores_the_listed_files_it_holds_and_the_rest_stay_listed() {
    let (whole, range) = (&whole_and_range()[0], &whole_and_range()[1]);
    let h1 = Heir::of(whole);
    let kb = key(&h1, Who::TenantB);
    let rows = list_rows(&h1, &kb, UNIT_B);
    // Lose two slices on the whole tape: one that the range tape also holds
    // (its first slice) and one it does not.
    let first_slice = rows.iter().map(|r| r.1).min().unwrap();
    let last_slice = rows.iter().map(|r| r.1).max().unwrap();
    h1.flip(slice_pos(whole, UNIT_B, first_slice), 300);
    h1.flip(slice_pos(whole, UNIT_B, last_slice), 300);
    let dest = h1.dest("unit");
    let o = h1.run(&["--restore", "--key", &kb, "--to", dest_str(&dest)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let listed = damaged_list(&dest);
    let in_first: Vec<&Row> = rows
        .iter()
        .filter(|r| r.1 == first_slice && r.0 == "f")
        .collect();
    let in_last: Vec<&Row> = rows
        .iter()
        .filter(|r| r.1 == last_slice && r.0 == "f")
        .collect();
    assert!(!in_first.is_empty() && !in_last.is_empty());
    let h2 = Heir::of(range);
    h2.reset_ops();
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--paths-from",
        dest.join(".tapectl-damaged-files.txt").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("do not lie in slices this tape holds")
            || o.stderr.contains("lie in slices this tape does not hold"),
        "{}",
        o.stderr
    );
    let left = damaged_list(&dest);
    for r in &in_first {
        let p = r.3.clone();
        assert!(listed.contains(&p), "{p}: {listed:?}");
        assert!(!left.contains(&p), "{p} came from the range tape: {left:?}");
    }
    for r in &in_last {
        let p = r.3.clone();
        assert!(left.contains(&p), "{p} is still listed: {left:?}");
    }
    // Only the slice the range tape holds was read, and no read was sent
    // past the end of the tape, whatever the directory held there (R3).
    assert_eq!(
        data_reads(range, &h2),
        vec![slice_pos(range, UNIT_B, first_slice)],
        "{:?}",
        h2.ops()
    );
    assert!(
        h2.dd_reads().iter().all(|p| *p <= range.ended_after() + 1),
        "{:?}",
        h2.dd_reads()
    );
}

// ---- the index: --where and --find (volume-format-v3.md 1.5) ----

fn indexed(edit: fn(&tapectl::volume::index::IndexFiles)) -> Tape {
    let mut shape = Shape::two();
    shape.index_edit = Some(edit);
    Tape::build(&shape)
}

/// Two earlier tapes hold both units: one sealed, one proven bad.
fn with_holders() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| indexed(heir::index_holders))
}

fn permuted() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| indexed(heir::index_permuted))
}

fn bulk() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| indexed(heir::index_bulk))
}

fn no_index() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.no_index = true;
        Tape::build(&shape)
    })
}

#[test]
fn where_prints_every_version_and_holder_of_a_unit_from_a_tenant_key() {
    let t = with_holders();
    let h = Heir::of(t);
    let o = h.run(&["--where", UNIT_A, "--key", &key(&h, Who::TenantA)]);
    assert_eq!(o.code, 0, "{}", o.all());
    let out = &o.stdout;
    for want in [
        "Index read from tape: HEIR01",
        &format!("Unit {UNIT_A} (tenant {TENANT_A}):"),
        "  Version 1: ",
        &format!("unit uuid {}", t.unit_uuids[UNIT_A]),
        "    tape HEIR01  (this tape)  slices 1-",
        "    tape OLD01  (sealed 2026-10-01T00:00:00Z)",
        "    tape OLD02  (QUARANTINED: a verify proved this medium bad",
        "volume uuid ",
        "cartridge serial SERIALOLD01",
        "generation LTO-6",
        "A holder marked 'this tape' is the tape you have loaded",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
    assert!(
        !out.contains(UNIT_B),
        "another tenant's unit is not shown: {out}"
    );
    assert!(!out.contains("a range"), "a whole tape is no range: {out}");
}

/// Columns are found by their header names: reversed, with one this script
/// does not know, every mode reads the same.
#[test]
fn columns_are_found_by_header_name_and_an_unknown_column_is_ignored() {
    let (a, b) = (permuted(), two());
    let (h1, h2) = (Heir::of(a), Heir::of(b));
    for (mode, arg) in [("--where", UNIT_A), ("--find", "deep")] {
        let o1 = h1.run(&[mode, arg, "--key", &key(&h1, Who::TenantA)]);
        let o2 = h2.run(&[mode, arg, "--key", &key(&h2, Who::TenantA)]);
        assert_eq!(o1.code, 0, "{mode}: {}", o1.all());
        assert_eq!(o2.code, 0, "{mode}: {}", o2.all());
        // The tapes differ in their uuids, and the written date is the same.
        let norm = |t: &Tape, s: &str| {
            s.replace(&t.unit_uuids[UNIT_A], "UUID")
                .replace(&t.volume_uuid, "VOL")
        };
        // (The ciphertext sizes of two stagings differ: the byte count of the
        // Version line is not compared, its words are.)
        let drop_bytes = |s: String| {
            s.lines()
                .map(|l| match l.find("slice(s), ") {
                    Some(i) if l.starts_with("  Version") => l[..i].to_string(),
                    _ if l.contains("/RESTORE.sh ") => "RESTORE.sh ...".to_string(),
                    _ => l.to_string(),
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(
            drop_bytes(norm(a, &o1.stdout)),
            drop_bytes(norm(b, &o2.stdout)),
            "{mode}"
        );
    }
}

#[test]
fn where_with_the_escrow_key_reads_the_operator_map_of_every_tenant() {
    let t = with_holders();
    let h = Heir::of(t);
    let ke = key(&h, Who::Escrow);
    let o = h.run(&["--where", UNIT_B, "--key", &ke]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains(&format!("Unit {UNIT_B} (tenant {TENANT_B}):")),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("tape OLD01"), "{}", o.stdout);
    let o = h.run(&["--where", UNIT_A, "--key", &ke]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains(&format!("Unit {UNIT_A} (tenant {TENANT_A}):")),
        "{}",
        o.stdout
    );
}

#[test]
fn where_names_the_units_the_index_lists_when_it_finds_none() {
    let t = with_holders();
    let h = Heir::of(t);
    let o = h.run(&["--where", "no-such-unit", "--key", &key(&h, Who::TenantA)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout
            .contains("No unit named 'no-such-unit' is in this index"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains(&format!("    {UNIT_A}")), "{}", o.stdout);
    assert!(!o.stdout.contains(UNIT_B), "{}", o.stdout);
    assert!(
        o.stdout
            .contains("A tenant's key opens that tenant's index only"),
        "{}",
        o.stdout
    );
    let o = h.run(&["--where", "no-such-unit", "--key", &key(&h, Who::Escrow)]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains(UNIT_A) && o.stdout.contains(UNIT_B));
    assert!(!o.stdout.contains("A tenant's key opens"), "{}", o.stdout);
}

/// A miss on a large index names every unit (no cap), and `--where --all`
/// lists every unit the index names past forty, in the order the rows give,
/// with each unit's newest version by number, never by text.
#[test]
fn a_miss_and_where_all_on_a_large_index_name_every_unit() {
    let t = bulk();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let o = h.run(&["--where", "nothing", "--key", &ka]);
    assert_eq!(o.code, 1, "{}", o.all());
    for n in 0..60 {
        assert!(
            o.stdout.contains(&format!("bulk-1-{n:02}")),
            "{n}: {}",
            o.stdout
        );
    }
    let o = h.run(&["--where", "--all", "--key", &ka]);
    assert_eq!(o.code, 0, "{}", o.all());
    // Tenant A's index: its own unit and its sixty.
    assert!(
        o.stdout.contains(
            "61 unit(s) in this index; this tape holds the newest version of 1 of them whole."
        ),
        "{}",
        o.stdout
    );
    for n in 0..60 {
        assert!(o.stdout.contains(&format!(
            "Unit bulk-1-{n:02} (tenant {TENANT_A}): newest version"
        )));
    }
    // Version 10 is newer than version 2 by number.
    assert!(
        o.stdout.contains(
            "Unit bulk-1-00 (tenant loquat-alpha): newest version 10, NOT on this tape (whole)"
        ),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("Version 10 (newest): "), "{}", o.stdout);
    assert!(
        o.stdout
            .contains("The newest version of these is NOT on this tape whole"),
        "{}",
        o.stdout
    );
    // The escrow key opens the operator's map: every tenant's units.
    let o = h.run(&["--where", "--all", "--key", &key(&h, Who::Escrow)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("62 unit(s) in this index"),
        "{}",
        o.stdout
    );
    assert!(o
        .stdout
        .contains(&format!("Unit {UNIT_B} (tenant {TENANT_B})")));
}

#[test]
fn a_tape_without_an_index_says_so_for_where_and_find() {
    let t = no_index();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    for args in [
        vec!["--where", UNIT_A, "--key", &ka],
        vec!["--where", "--all", "--key", &ka],
        vec!["--find", "deep", "--key", &ka],
    ] {
        let o = h.run(&args);
        assert_eq!(o.code, 1, "{args:?}: {}", o.all());
        assert!(
            o.stdout.contains("This tape carries no index"),
            "{args:?}: {}",
            o.stdout
        );
        assert!(o.stdout.contains("--find-envelope"), "{}", o.stdout);
    }
}

#[test]
fn find_prints_matching_paths_with_their_holders() {
    let t = with_holders();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let o = h.run(&["--find", "mid-3", "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    for want in [
        &format!("In the index of tenant {TENANT_B}:"),
        &format!("  {UNIT_B}  v1  f  12000 bytes  inner/mid-3.dat"),
        &format!("  Tapes holding {UNIT_B} version 1:"),
        "    tape HEIR01  (this tape)",
        "    tape OLD01  (sealed 2026-10-01T00:00:00Z)",
        "--restore --key KEY --unit UNIT --path PATH",
    ] {
        assert!(o.stdout.contains(want), "{want}: {}", o.stdout);
    }
    assert!(!o.stdout.contains("mid-4"), "{}", o.stdout);
    let o = h.run(&["--find", "nowhere-at-all", "--key", &kb]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains("No path in this index contains"),
        "{}",
        o.stdout
    );
}

/// The match is on the decoded path and a path is printed on one line, as
/// --list writes it (escaped, and so the form --path takes).
#[test]
fn find_matches_the_decoded_path_and_prints_it_on_one_line() {
    let t = two();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let o = h.run(&["--find", "tab\tand\nnew", "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    let line = o
        .stdout
        .lines()
        .find(|l| l.contains("12") || l.contains("newline.txt"))
        .unwrap();
    assert!(line.ends_with("tab\\tand\\nnewline.txt"), "{line:?}");
    assert!(
        o.stdout.contains("Paths containing 'tab\\tand\\nnew'"),
        "{}",
        o.stdout
    );
    let o = h.run(&["--find", "odd\\back", "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    // The path is printed as --list prints it and as --path takes it: a backslash
    // is \\ (volume-format-v3.md 1.5; #596 6-6).
    assert!(o.stdout.contains("odd\\\\back name.txt"), "{}", o.stdout);
    assert!(!o.stdout.contains("odd\\back name.txt"), "{}", o.stdout);
}

#[test]
fn find_caps_its_matches_and_counts_the_rest_under_one_limit_for_every_tenant() {
    let t = bulk();
    let h = Heir::of(t);
    let o = h.run(&["--find", "bulk/", "--key", &key(&h, Who::TenantA)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(
        o.stdout
            .matches("  bulk  v2  f  10 bytes  bulk/file-")
            .count(),
        50,
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("10 more match(es) are not shown"),
        "{}",
        o.stdout
    );
    // One limit across the tenants the escrow key opens.
    let o = h.run(&["--find", "bulk/", "--key", &key(&h, Who::Escrow)]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(
        o.stdout
            .matches("  bulk  v2  f  10 bytes  bulk/file-")
            .count(),
        50,
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("70 more match(es) are not shown"),
        "{}",
        o.stdout
    );
}

/// The index modes read forward from one rewind, as `--find-envelope` does,
/// and need exactly the tools that open an envelope.
#[test]
fn the_index_modes_read_forward_from_one_rewind_and_check_the_tools_they_run() {
    let t = with_holders();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let o = h.run(&["--find-envelope", "--key", &ka]);
    assert_eq!(o.code, 0, "{}", o.all());
    let want = h.count_ops("mt rewind");
    for args in [
        vec!["--where", UNIT_A, "--key", &ka],
        vec!["--where", "--all", "--key", &ka],
        vec!["--find", "deep", "--key", &ka],
    ] {
        h.reset_ops();
        let o = h.run(&args);
        assert_eq!(o.code, 0, "{args:?}: {}", o.all());
        assert_eq!(h.count_ops("mt rewind"), want, "{args:?}: {:?}", h.ops());
        assert!(
            h.dd_reads()
                .iter()
                .all(|p| !t.slice_positions().contains(p)),
            "the index modes read no data slice: {:?}",
            h.ops()
        );
    }
    // A host with no `age` is refused before the tape is read; `--info` needs none.
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    h.remove_tool("age");
    let o = h.run(&["--where", UNIT_A, "--key", &ka]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("missing required tool(s): age"),
        "{}",
        o.stderr
    );
    assert!(h.ops().is_empty(), "{:?}", h.ops());
}

/// On a tape that ended early, the version it holds only some of is marked a
/// range (the seal and the manifest say which slices are here), never a copy
/// of the whole version, by `--where`, `--where --all` and `--find`.
#[test]
fn where_and_find_on_a_range_tape_mark_this_tape_a_range_and_not_a_whole_copy() {
    let range = &whole_and_range()[1];
    let h = Heir::of(range);
    let kb = key(&h, Who::TenantB);
    let o = h.run(&["--where", UNIT_B, "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("tape HEIR02  (this tape, a range: not the whole version)  slices 1-1 of "),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("holds only the slices it names"),
        "{}",
        o.stdout
    );
    let o = h.run(&["--where", "--all", "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains(&format!(
            "Unit {UNIT_B} (tenant {TENANT_B}): newest version 1, NOT on this tape (whole)"
        )),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("(this tape: slices 1-1 only)"),
        "{}",
        o.stdout
    );
    let o = h.run(&["--find", "notes", "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("this tape, a range: not the whole version"),
        "{}",
        o.stdout
    );
    // The whole copy of the same stagings is no range.
    let h = Heir::of(&whole_and_range()[0]);
    let o = h.run(&["--where", UNIT_B, "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!o.stdout.contains("a range"), "{}", o.stdout);
}

/// #596 (the "every slice, 1 to the last" concern): a tape that holds part of a
/// unit gives the files it holds whole and lists the rest (D17, ADR-0012 item
/// 266). The line after a range holder says that of the tape, and says the
/// whole VERSION is what needs every slice, in the words of Layout 3 and not
/// Layout 2's "a restore needs every slice".
#[test]
fn the_line_after_a_range_holder_does_not_state_layout_2s_rule() {
    let range = &whole_and_range()[1];
    let h = Heir::of(range);
    let kb = key(&h, Who::TenantB);
    let o = h.run(&["--where", UNIT_B, "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    let flat = o.stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("a restore of the whole version needs every slice, 1 to the last"),
        "{}",
        o.stdout
    );
    assert!(
        flat.contains(
            "That tape alone restores the files whose slices it holds whole and lists the rest"
        ),
        "{}",
        o.stdout
    );
    assert!(
        !flat.contains("a restore needs every slice"),
        "{}",
        o.stdout
    );
}

/// BusyBox tar takes a member given whole, as the heir's path restore gives
/// it, and does not take a named folder with all that lies under it: a file,
/// a hard link with its first name, a folder and a long member's run all come
/// back, the repair included.
#[test]
fn busybox_tar_restores_named_paths_and_the_repair_from_members_given_whole() {
    let Some(bb) = optional_tool("busybox") else {
        return;
    };
    let busybox_tar = format!("#!/bin/sh\nexec {} tar \"$@\"\n", bb.display());
    let (t1, t2) = (&copies()[0], &copies()[1]);
    let h = Heir::of(t1);
    h.put_tool("tar", &busybox_tar);
    let kb = key(&h, Who::TenantB);
    let large = format!("{UNIT_B}-large.bin");
    let link = format!("{UNIT_B}-small.txt");
    let dest = h.dest("named");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &large,
        "--path",
        &link,
        "--path",
        "inner",
        "--path",
        "inner/mid-5.dat",
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("no ACL, no extended attribute, no sub-second time"),
        "{}",
        o.stdout
    );
    let got = heir::tree(&dest);
    for p in [large.as_str(), link.as_str(), "inner/mid-5.dat"] {
        let (_, bytes) = unit_files(t1, UNIT_B).iter().find(|(q, _)| q == p).unwrap();
        assert_eq!(got.get(p), Some(bytes), "{p}");
    }
    assert!(
        !got.contains_key("inner/mid-4.dat") && !got.contains_key("notes.txt"),
        "nothing under the named folder was extracted: {:?}",
        got.keys()
    );
    // The repair under BusyBox tar, from a copy with the slice of mid-1 lost.
    let h1 = Heir::of(t1);
    let rows = list_rows(&h1, &kb, UNIT_B);
    let (_, s, _, _) = row(&rows, "inner/mid-1.dat");
    h1.flip(slice_pos(t1, UNIT_B, *s), 500);
    let whole = h1.dest("whole");
    let o = h1.run(&["--restore", "--key", &kb, "--to", dest_str(&whole)]);
    assert_eq!(o.code, 1, "{}", o.all());
    let h2 = Heir::of(t2);
    h2.put_tool("tar", &busybox_tar);
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&whole),
        "--paths-from",
        whole.join(".tapectl-damaged-files.txt").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t1, UNIT_B, &whole);
}

// ---- what the review of this task added ----

/// A tape that holds a run of a version's slices, and not the whole of it,
/// is a range in the index, from the tape's own table.
#[test]
fn where_marks_an_earlier_tape_that_holds_a_run_of_slices_only_as_a_range() {
    let t = with_holders();
    let h = Heir::of(t);
    let ke = key(&h, Who::Escrow);
    let o = h.run(&["--where", UNIT_B, "--key", &ke]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains(
            "    tape OLD03  (sealed 2026-10-02T00:00:00Z, a range: not the whole version)  slices 1-1 of "
        ),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout
            .contains("tape OLD01  (sealed 2026-10-01T00:00:00Z)"),
        "a whole holder is no range: {}",
        o.stdout
    );
    assert!(
        o.stdout.contains("holds only the slices it names"),
        "{}",
        o.stdout
    );
    let o = h.run(&["--where", "--all", "--key", &ke]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("OLD03"), "{}", o.stdout);
    // A unit of one slice has no partial holder.
    let o = h.run(&["--where", UNIT_A, "--key", &ke]);
    assert!(!o.stdout.contains("OLD03"), "{}", o.stdout);
    let o = h.run(&["--find", "mid-3", "--key", &key(&h, Who::TenantB)]);
    assert!(o.stdout.contains("tape OLD03"), "{}", o.stdout);
    assert!(
        o.stdout.contains("holds only the slices it names"),
        "{}",
        o.stdout
    );
}

/// Three units, the tape ended early inside the big one's first slice: the
/// third unit has no slice on it.
fn three_short() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.units.push(("charlie-unit".into(), TENANT_A, true));
        shape.warning_in_slice = Some(1);
        Tape::build(&shape)
    })
}

#[test]
fn a_unit_with_no_slice_on_a_short_tape_is_said_so_by_every_mode_that_knows() {
    let t = three_short();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let o = h.run(&["--where", "charlie-unit", "--key", &ka]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("no slice of it is on this tape (it ended before them)"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("a range: not the whole version"),
        "{}",
        o.stdout
    );
    let o = h.run(&["--where", "--all", "--key", &ka]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("(this tape: no slice of it)"),
        "{}",
        o.stdout
    );
    let o = h.run(&["--find-envelope", "--key", &ka]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("PART: unit charlie-unit version 1: this tape holds none of its "),
        "{}",
        o.stdout
    );
    let o = h.run(&["--list", "--key", &ka, "--unit", "charlie-unit"]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("PART: this tape holds none of its "),
        "{}",
        o.stdout
    );
    // A path of it is not read: the tape does not hold it, and it is listed.
    let h = Heir::of(t);
    let dest = h.dest("none");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--unit",
        "charlie-unit",
        "--path",
        "notes.txt",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("lie in slices this tape does not hold whole"),
        "{}",
        o.stderr
    );
    assert_eq!(damaged_list(&dest), vec!["notes.txt".to_string()]);
    assert!(data_reads(t, &h).is_empty(), "{:?}", h.ops());
}

/// `--find-envelope` and `--list` mark a unit the tape holds only part of.
#[test]
fn find_envelope_and_list_mark_a_unit_a_range_tape_holds_only_part_of() {
    let range = &whole_and_range()[1];
    let h = Heir::of(range);
    let kb = key(&h, Who::TenantB);
    let o = h.run(&["--find-envelope", "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains(&format!(
            "PART: unit {UNIT_B} version 1: this tape holds only slices 1-1 of its "
        )),
        "{}",
        o.stdout
    );
    let o = h.run(&["--list", "--key", &kb, "--unit", UNIT_B]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("PART: this tape holds only slices 1-1"),
        "{}",
        o.stdout
    );
    // The whole tape and the unit that is whole on the range tape say nothing.
    let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
    assert!(!o.stdout.contains("PART:"), "{}", o.stdout);
    let w = Heir::of(&whole_and_range()[0]);
    let o = w.run(&["--find-envelope", "--key", &key(&w, Who::TenantB)]);
    assert!(!o.stdout.contains("PART:"), "{}", o.stdout);
}

/// A refusal by the destination file system (tar's words, its exit status 2)
/// is not damage: the restored files check out, so the restore is complete
/// and no list is written. The per-file check decides, whole unit or path.
#[test]
fn a_destination_refusal_in_tars_words_is_no_damage_when_the_files_check_out() {
    let t = two();
    let fault = faults::destination_refuses_ownership();
    let h = Heir::of(t);
    h.inject(&fault);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("whole");
    let o = h.run(&["--restore", "--key", &ka, "--to", dest_str(&dest)]);
    h.assert_fired(&fault, "the destination refuses ownership");
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
    assert!(o.stderr.contains("tar ended with status 2"), "{}", o.stderr);
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
    assert_restored(t, UNIT_A, &dest);
    let one = h.dest("one");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&one),
        "--unit",
        UNIT_A,
        "--path",
        "notes.txt",
        "--path",
        &format!("inner/{UNIT_A}-deep.dat"),
    ]);
    // (unit A has no notes.txt: refused before any read)
    assert_eq!(o.code, 1, "{}", o.all());
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&one),
        "--unit",
        UNIT_A,
        "--path",
        &format!("inner/{UNIT_A}-deep.dat"),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!one.join(".tapectl-damaged-files.txt").exists());
}

/// `tail` cuts each member from its slice: the path modes name it in the tool
/// check, before the tape is read; a whole-unit restore does not need it.
#[test]
fn the_path_modes_check_for_tail_and_a_whole_restore_does_not_need_it() {
    let t = two();
    let h = Heir::of(t);
    h.remove_tool("tail");
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("p");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_A,
        "--path",
        "empty",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("missing required tool(s): tail"),
        "{}",
        o.stderr
    );
    assert!(h.ops().is_empty(), "{:?}", h.ops());
    let o = h.run(&["--restore", "--key", &ka, "--to", dest_str(&h.dest("w"))]);
    assert_eq!(o.code, 0, "{}", o.all());
}

/// A folder whose name holds a backslash is a folder, not a file the
/// destination already holds: the text off the tape reaches awk as it is.
#[test]
fn an_existing_folder_named_with_a_backslash_is_not_refused_as_an_existing_file() {
    let t = two();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("exists");
    std::fs::create_dir_all(dest.join("dir\\one")).unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &escaped("dir\\one"),
        "--path",
        &escaped("dir\\one/leaf.txt"),
    ]);
    assert_eq!(o.code, 0, "an existing folder is no refusal: {}", o.all());
    assert!(dest.join("dir\\one/leaf.txt").is_file());
}

// ---- a unit across cartridges (the plan's T4.12) ----
//
// The tapes are written by tapectl's own pieces with the planner's selection
// (`staged_build_units` under the run's config): the big unit has eight slices of 64 KiB,
// and its 150,000-byte file is a run of slices 2 to 4. `Span` gives each tape
// of a series the slice the drive's early warning comes in.

fn span_series(
    alg: &'static str,
    min_copies: i32,
    warns: Vec<Option<usize>>,
    no_index: bool,
) -> Vec<Tape> {
    let mut shape = Shape::one(alg);
    shape.no_index = no_index;
    shape.span = Some(heir::Span { min_copies, warns });
    Tape::build_series(&shape)
}

/// What each tape holds of the unit, `(first, last)` slice, as the seal covers it.
fn held(tapes: &[Tape]) -> Vec<(i64, i64)> {
    tapes
        .iter()
        .map(|t| {
            let r = &t.runs[0];
            (r.3, r.4)
        })
        .collect()
}

/// HEIR01 holds slices 1-3, HEIR02 4-5, HEIR03 6-8: the file of slices 2 to 4
/// lies across the first two cartridges.
fn span3() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let t = span_series("none", 1, vec![Some(2), Some(1), None], false);
        assert_eq!(held(&t), [(1, 3), (4, 5), (6, 8)]);
        t
    })
}

fn span3_alg(alg: &'static str) -> Vec<Tape> {
    let t = span_series(alg, 1, vec![Some(2), Some(1), None], false);
    assert_eq!(held(&t), [(1, 3), (4, 5), (6, 8)], "{alg}");
    t
}

/// HEIR01 holds slice 1 (the folder's dotfile, a symlink and the first name of
/// a hard link), HEIR02 slices 2-8, with the hard link's other name.
fn span2() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let t = span_series("none", 1, vec![Some(0), None], false);
        assert_eq!(held(&t), [(1, 1), (2, 8)]);
        t
    })
}

/// Item 93's two copies: copy 1 is HEIR01 (1-3) and HEIR03 (4-8); copy 2 is
/// HEIR02 (1-6) and HEIR04 (7-8).
fn copies2() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let t = span_series("none", 2, vec![Some(2), Some(5), None, None], false);
        assert_eq!(held(&t), [(1, 3), (1, 6), (4, 8), (7, 8)]);
        t
    })
}

/// The data slices of `t` the log of a run reads, in order.
fn slice_reads(t: &Tape, reads: &[usize]) -> Vec<usize> {
    // The seal of a tape that ended early lies at the place the plan gave a
    // slice after the last one it holds: it is no slice read.
    let all = t.slice_positions();
    let end = t.ended_after();
    reads
        .iter()
        .copied()
        .filter(|p| all.contains(p) && *p <= end)
        .collect()
}

/// The tape positions of slices `first..=last` of the unit on `t`.
fn positions(t: &Tape, first: usize, last: usize) -> Vec<usize> {
    let all = t.slice_positions();
    let base = t.runs[0].1 as usize;
    (first..=last).map(|n| all[n - base]).collect()
}

fn no_work_dir_in(dest: &Path) -> bool {
    std::fs::read_dir(dest).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tapectl-work")
    })
}

/// A `tar` that logs each run's arguments, then is the host's.
fn log_tar(h: &Heir) {
    let real = heir::host_tool("tar").unwrap();
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\nfor a; do case \"$a\" in --version) exec {real} \"$a\" ;; esac; done\necho \"$*\" >>\"$FAKE_TAPE/tar.log\"\nexec {real} \"$@\"\n",
            real = real.display()
        ),
    );
}

/// The runs of tar that extracted into `dest`.
fn tar_runs(h: &Heir, dest: &Path) -> usize {
    std::fs::read_to_string(h.root.path().join("state/tar.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&format!("-C {} ", dest.display())))
        .count()
}

fn restore_all<'a>(ka: &'a str, dest: &'a Path) -> Vec<&'a str> {
    vec!["--restore", "--key", ka, "--all", "--to", dest_str(dest)]
}

const LARGE: &str = "alpha-unit-large.bin";

/// Three tapes, two swaps, ONE tar run (item 267): the prompt asks for the
/// next cartridge after the eject line, each cartridge is read by the hash of
/// the slice needed, nothing past a seal is read, and the unit comes back
/// byte for byte, whatever the compression.
#[test]
fn a_unit_on_three_tapes_restores_across_two_swaps_as_one_run_for_each_algorithm() {
    for alg in ["none", "gzip", "xz", "zstd"] {
        let built;
        let tapes: &[Tape] = if alg == "none" {
            span3()
        } else {
            built = span3_alg(alg);
            &built
        };
        let h = Heir::of_series(&[&tapes[0], &tapes[1], &tapes[2]]);
        log_tar(&h);
        let dest = h.dest("out");
        let ka = key(&h, Who::TenantA);
        let o = h.run_prompted(&restore_all(&ka, &dest), |k, text| {
            assert!(k <= 2, "two cartridge changes: {text}");
            let eject = text
                .rfind("First eject the cartridge now in the drive")
                .unwrap();
            assert!(
                eject < text.rfind(heir::PROMPT).unwrap(),
                "eject first: {text}"
            );
            h.load(["HEIR02", "HEIR03"][k - 1]);
            Some(String::new())
        });
        assert_eq!(o.code, 0, "{alg}: {}", o.all());
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{alg}: {}", o.stdout);
        assert_restored(&tapes[0], UNIT_A, &dest);
        assert_eq!(
            tar_runs(&h, &dest),
            1,
            "{alg}: one tar run across both swaps"
        );
        assert!(no_work_dir_in(&dest), "{alg}");
        assert!(!dest.join(".tapectl-damaged-files.txt").exists(), "{alg}");
        // Each cartridge gave the slices it holds and nothing past its seal.
        let by = h.reads_by_cartridge();
        assert_eq!(by.len(), 3, "{alg}: {:?}", h.ops());
        for (i, (a, z)) in [(1, 3), (4, 5), (6, 8)].into_iter().enumerate() {
            assert_eq!(
                slice_reads(&tapes[i], &by[i]),
                positions(&tapes[i], a, z),
                "{alg}: cartridge {i}"
            );
        }
        assert!(
            o.stdout.contains("This cartridge identifies as: HEIR02"),
            "{alg}"
        );
    }
}

/// Item 93's two copies, each across cartridges, and a mix of the two: the
/// order of the tapes is the copy's, and any tape that lists the slice's
/// sha256 inside its seal gives it.
#[test]
fn either_copy_restores_across_its_own_tapes_and_the_two_mixed() {
    let t = copies2();
    for (name, start, offers) in [
        ("copy 1", "HEIR01", vec!["HEIR03"]),
        ("copy 2", "HEIR02", vec!["HEIR04"]),
        ("mixed", "HEIR01", vec!["HEIR02", "HEIR04"]),
    ] {
        let mut series: Vec<&Tape> = t.iter().filter(|x| x.label == start).collect();
        series.extend(t.iter().filter(|x| x.label != start));
        let h = Heir::of_series(&series);
        let dest = h.dest("out");
        let ka = key(&h, Who::TenantA);
        let o = h.run_prompted(&restore_all(&ka, &dest), |k, text| {
            assert!(k <= offers.len(), "{name}: asked too often: {text}");
            h.load(offers[k - 1]);
            Some(String::new())
        });
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert_restored(&t[0], UNIT_A, &dest);
        assert_eq!(h.reads_by_cartridge().len(), offers.len() + 1, "{name}");
    }
}

fn truth<'a>(t: &'a Tape, path: &str) -> &'a [u8] {
    &unit_files(t, UNIT_A)
        .iter()
        .find(|(p, _)| p == path)
        .unwrap_or_else(|| panic!("no file {path}"))
        .1
}

fn list_of(dest: &Path) -> Vec<String> {
    damaged_list(dest)
}

/// The file of slices 2 to 4 lies across the first two cartridges. The first
/// is read to its end, the prompt asks for the second, and the file is
/// restored whole through it; the third cartridge is not had, and the restore
/// goes on without it, listing what is in its slices.
#[test]
fn a_file_larger_than_a_slice_across_two_cartridges_restores_through_the_prompt() {
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |k, _| match k {
        1 => {
            h.load("HEIR02");
            Some(String::new())
        }
        _ => Some("done".to_string()),
    });
    assert_eq!(o.code, 1, "{}", o.all());
    assert_eq!(
        std::fs::read(dest.join(LARGE)).unwrap(),
        truth(&t[0], LARGE)
    );
    let list = list_of(&dest);
    assert!(!list.iter().any(|p| p == LARGE), "{list:?}");
    for left in ["inner/mid-2.dat", "notes.txt"] {
        assert!(list.iter().any(|p| p == left), "{left}: {list:?}");
        assert!(!dest.join(left).exists(), "{left}");
    }
    // Slices 1 to 5 are all here.
    assert!(dest.join("alpha-unit-hardlink.txt").exists());
    assert!(dest.join("inner/mid-1.dat").exists());
    assert_eq!(o.stdout.matches(heir::PROMPT).count(), 2, "{}", o.stdout);
    assert!(no_work_dir_in(&dest));
}

/// The same file, with the second cartridge not had: "I do not have it" is an
/// answer, the restore goes on with what it has, and the file tar had begun
/// is removed and listed. The end of the input is the same answer.
#[test]
fn the_same_file_answered_i_do_not_have_it_is_listed_and_leaves_no_partial_file() {
    let t = span3();
    for answer in [Some("done"), None] {
        let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
        let dest = h.dest("out");
        let ka = key(&h, Who::TenantA);
        let mut asked = Vec::new();
        let o = h.run_prompted(&restore_all(&ka, &dest), |k, _| {
            asked.push(k);
            answer.map(str::to_string)
        });
        assert_eq!(o.code, 1, "{answer:?}: {}", o.all());
        assert_eq!(
            asked,
            vec![1],
            "no second prompt after the answer: {}",
            o.stdout
        );
        assert!(!dest.join(LARGE).exists(), "no partial file");
        let list = list_of(&dest);
        assert!(list.iter().any(|p| p == LARGE), "{list:?}");
        // What slice 1 holds is restored and checked.
        assert_eq!(
            std::fs::read(dest.join("alpha-unit-hardlink.txt")).unwrap(),
            truth(&t[0], "alpha-unit-hardlink.txt")
        );
        assert!(
            o.stdout.contains("NOT ON THIS CARTRIDGE: slices 4-8 of 8"),
            "{}",
            o.stdout
        );
        assert!(no_work_dir_in(&dest));
    }
}

/// A start on the second tape alone restores what it holds whole and lists
/// the rest, with the tape the index names for it; both measured limits are
/// printed. A second run on the first tape then completes the unit, and
/// leaves alone every file the first run restored.
#[test]
fn a_start_on_the_second_tape_alone_restores_what_it_holds_whole_and_lists_the_rest() {
    use std::os::unix::fs::MetadataExt;
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run(&restore_all(&ka, &dest));
    assert_eq!(o.code, 1, "{}", o.all());
    let all = o.all();
    for f in [
        ".tapectl-unit.toml",
        "a-symlink",
        "alpha-unit-hardlink.txt",
        "alpha-unit-small.txt",
    ] {
        assert!(
            list_of(&dest).iter().any(|p| p == f),
            "{f}: {:?}",
            list_of(&dest)
        );
        assert!(!dest.join(f).exists(), "{f} is not restored");
    }
    // Every other file came back whole.
    for (p, bytes) in unit_files(&t[0], UNIT_A) {
        if p == "alpha-unit-hardlink.txt" || p == "alpha-unit-small.txt" {
            continue;
        }
        assert_eq!(&std::fs::read(dest.join(p)).unwrap(), bytes, "{p}");
    }
    // Where the rest is: the index names the first tape and its run; and the
    // two limits, and the hard-linked name with the tape of its first name.
    for needle in [
        "NOT ON THIS CARTRIDGE: slices 1 of 8",
        "tape HEIR01 (cartridge serial not recorded): slices 1 to 1",
        "a folder's modification time is that of the last run that touched the folder",
        "a hard-linked name whose first name was not read is not made until that name is",
        "alpha-unit-small.txt -> first name alpha-unit-hardlink.txt, slice 1",
    ] {
        assert!(all.contains(needle), "{needle:?}:\n{all}");
    }
    let before: Vec<_> = ["notes.txt", LARGE]
        .iter()
        .map(|f| {
            let m = std::fs::metadata(dest.join(f)).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec())
        })
        .collect();

    // The second run, on the first tape, into the same --to.
    h.load("HEIR01");
    h.reset_ops();
    let o = h.run(&restore_all(&ka, &dest));
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_restored(&t[0], UNIT_A, &dest);
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
    assert!(no_work_dir_in(&dest));
    let after: Vec<_> = ["notes.txt", LARGE]
        .iter()
        .map(|f| {
            let m = std::fs::metadata(dest.join(f)).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec())
        })
        .collect();
    assert_eq!(before, after, "a file that passes is not rewritten");
    // Only the first tape's own slice was read, and the hard link is one file.
    assert_eq!(slice_reads(&t[0], &h.dd_reads()), positions(&t[0], 1, 1));
    let a = std::fs::metadata(dest.join("alpha-unit-hardlink.txt")).unwrap();
    let b = std::fs::metadata(dest.join("alpha-unit-small.txt")).unwrap();
    assert_eq!(a.ino(), b.ino(), "the two names are one file");
}

/// HEIR01 holds slices 1-3, HEIR02 slices 4-8: the file of slices 2 to 4 lies
/// across the two cartridges, and its tail is in slice 4.
fn span_long() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let t = span_series("none", 1, vec![Some(2), None], false);
        assert_eq!(held(&t), [(1, 3), (4, 8)]);
        t
    })
}

/// A start on the later tape, answered "I do not have it" for slice 1: the
/// closing line names only the slices this tape's MANIFEST gives no place
/// (1-3). Slice 4 is here, and is left out for its own reason (the long
/// member's first slice is bad), kept in the warning list and not in that line.
#[test]
fn a_start_on_the_later_tape_names_as_not_on_this_cartridge_only_the_slices_it_does_not_hold() {
    let t = span_long();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |_, _| Some("done".to_string()));
    assert_eq!(o.code, 1, "{}", o.all());
    let all = o.all();
    assert!(
        o.stdout
            .contains("NOT ON THIS CARTRIDGE: slices 1-3 of 8 of unit"),
        "{all}"
    );
    assert!(!all.contains("slices 1-4 of 8"), "{all}");
    assert!(
        all.contains("slice 4: part of the long member whose first slice is bad"),
        "{all}"
    );
    assert!(list_of(&dest).iter().any(|p| p == LARGE));
    assert!(!dest.join(LARGE).exists());
}

/// The second run, on the first tape, into the same --to: the file whose tail
/// is on the other cartridge is asked for through the one prompt, and the run
/// completes the unit without rewriting a file that passes.
#[test]
fn a_second_run_asks_for_the_cartridge_a_file_across_the_cartridges_needs() {
    use std::os::unix::fs::MetadataExt;
    let t = span_long();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |_, _| Some("done".to_string()));
    assert_eq!(o.code, 1, "{}", o.all());
    let before = std::fs::metadata(dest.join("notes.txt")).unwrap();
    let before = (before.ino(), before.mtime(), before.mtime_nsec());
    h.load("HEIR01");
    let mut asked = Vec::new();
    let o = h.run_prompted(&restore_all(&ka, &dest), |k, _| {
        asked.push(k);
        h.load("HEIR02");
        Some(String::new())
    });
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(asked, vec![1], "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_restored(&t[0], UNIT_A, &dest);
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
    assert!(no_work_dir_in(&dest));
    let after = std::fs::metadata(dest.join("notes.txt")).unwrap();
    assert_eq!(
        before,
        (after.ino(), after.mtime(), after.mtime_nsec()),
        "a file that passes is not rewritten"
    );
}

/// The same second run, answered "I do not have it": the file stays listed,
/// nothing partial is left, and the files the first run restored stay.
#[test]
fn a_second_run_answered_i_do_not_have_it_leaves_the_file_listed_and_no_partial() {
    let t = span_long();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |_, _| Some("done".to_string()));
    assert_eq!(o.code, 1, "{}", o.all());
    h.load("HEIR01");
    let mut asked = 0;
    let o = h.run_prompted(&restore_all(&ka, &dest), |_, _| {
        asked += 1;
        Some("done".to_string())
    });
    assert_eq!(o.code, 1, "{}", o.all());
    assert_eq!(asked, 1, "{}", o.all());
    assert!(!dest.join(LARGE).exists(), "no partial file");
    let list = list_of(&dest);
    assert_eq!(list, vec![LARGE.to_string()], "{list:?}");
    assert!(dest.join("notes.txt").exists());
    assert!(no_work_dir_in(&dest));
}

/// The hard-linked name the first run listed (its first name is on the other
/// tape) is restored by the repair once that tape is read: the list the first
/// run wrote is the repair's input.
#[test]
fn a_hard_linked_name_listed_by_the_first_run_is_restored_by_the_repair() {
    use std::os::unix::fs::MetadataExt;
    let t = span2();
    let h = Heir::of_series(&[&t[1], &t[0]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run(&restore_all(&ka, &dest));
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(list_of(&dest).iter().any(|p| p == "alpha-unit-small.txt"));
    assert!(!dest.join("alpha-unit-small.txt").exists());
    h.load("HEIR01");
    h.reset_ops();
    let list = dest.join(".tapectl-damaged-files.txt");
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--paths-from",
        dest_str(&list),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_restored(&t[0], UNIT_A, &dest);
    assert!(!list.exists(), "nothing is left to repair");
    let a = std::fs::metadata(dest.join("alpha-unit-hardlink.txt")).unwrap();
    let b = std::fs::metadata(dest.join("alpha-unit-small.txt")).unwrap();
    assert_eq!(a.ino(), b.ino(), "the two names are one file");
}

/// The prompt reads from the input with no time limit and holds no device: no
/// `mt` or `dd` starts while it waits, and an answer that comes late is taken.
#[test]
fn the_prompt_waits_without_a_time_limit_and_holds_no_device() {
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |k, _| {
        if k == 1 {
            let before = h.ops();
            std::thread::sleep(std::time::Duration::from_secs(3));
            assert_eq!(h.ops(), before, "no mt or dd while the prompt waits");
            h.load("HEIR02");
            Some(String::new())
        } else {
            h.load("HEIR03");
            Some(String::new())
        }
    });
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout.contains("This waits for as long as you take."),
        "{}",
        o.stdout
    );
}

/// Nothing is kept in the work directory between cartridges (item 267): at
/// the prompt no slice, ciphertext or plain, waits there.
#[test]
fn nothing_of_a_slice_waits_in_the_work_directory_at_the_prompt() {
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |k, _| {
        let work = std::fs::read_dir(&dest)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".tapectl-work")
            })
            .expect("the work directory");
        for e in std::fs::read_dir(&work).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("slice."),
                "{name} waits in the work directory at prompt {k}"
            );
        }
        h.load(["HEIR02", "HEIR03"][k - 1]);
        Some(String::new())
    });
    assert_eq!(o.code, 0, "{}", o.all());
}

/// `quit` ends the restore: files restored and checked stay, the file tar
/// had begun is removed, the work directory is gone, and the exit is 1.
#[test]
fn quitting_at_the_prompt_keeps_what_is_checked_and_removes_what_tar_had_begun() {
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |_, _| Some("quit".to_string()));
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains("RESTORE STOPPED at your request"),
        "{}",
        o.stdout
    );
    assert_eq!(o.stdout.matches(heir::PROMPT).count(), 1, "{}", o.stdout);
    assert!(
        !dest.join(LARGE).exists(),
        "the file tar had begun is removed"
    );
    assert_eq!(
        std::fs::read(dest.join("alpha-unit-hardlink.txt")).unwrap(),
        truth(&t[0], "alpha-unit-hardlink.txt")
    );
    assert!(list_of(&dest).iter().any(|p| p == LARGE));
    assert!(no_work_dir_in(&dest));
}

/// Ctrl-C (INT), a hangup (HUP) and a kill (TERM), at the prompt and in the
/// middle of reading a slice, leave no work directory and no partial file.
/// The signal goes to the script alone.
#[test]
fn a_signal_at_the_prompt_or_mid_slice_leaves_no_work_directory_and_no_partial_file() {
    let t = span3();
    for (sig, code) in [("INT", 130), ("HUP", 129), ("TERM", 143)] {
        for mid in [false, true] {
            let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
            let dest = h.dest("out");
            let ka = key(&h, Who::TenantA);
            // Mid-slice: the read of slice 3, the second piece of the long
            // file, is held until the signal is sent (the signal is taken
            // when the read ends).
            let held = faults::held_read(positions(&t[0], 3, 3)[0]);
            let envs: Vec<(&str, &str)> = if mid { held.env() } else { vec![] };
            let args = restore_all(&ka, &dest);
            let mut r = h.spawn(&args, &envs);
            if mid {
                held.wait(&h, &mut r);
            } else {
                r.wait_for(heir::PROMPT, 1, 60);
            }
            // Positive control: tar has begun the long file.
            let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !dest.join(LARGE).exists() {
                assert!(
                    std::time::Instant::now() < until,
                    "tar began nothing: {}",
                    r.text()
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let at = if mid { "mid-slice" } else { "at the prompt" };
            r.in_case(&format!("SIG{sig} {at}"));
            r.send(sig, false);
            if mid {
                held.release(&h);
            }
            let o = r.finish();
            let what = format!("SIG{sig} mid-slice {mid}: {}", o.all());
            assert_eq!(o.code, code, "{what}");
            assert!(no_work_dir_in(&dest), "{what}");
            assert!(!dest.join(LARGE).exists(), "no partial file: {what}");
        }
    }
}

/// A run that does not end names its case and its signals, and shows what the
/// script is doing (#646: a hang once seen in CI said none of these). A stopped
/// script stands for the hang.
#[test]
fn a_run_that_does_not_end_says_which_case_and_what_it_was_doing() {
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let args = restore_all(&ka, &dest);
    let mut r = h.spawn(&args, &[]);
    r.wait_for(heir::PROMPT, 1, 60);
    r.in_case("a stop at the prompt");
    r.signal("STOP");
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        r.finish_within(std::time::Duration::from_secs(1))
    }));
    let _ = r.child.wait();
    let said = match ended {
        Ok(o) => panic!("the stopped run ended: {}", o.all()),
        Err(e) => *e.downcast::<String>().expect("a formatted panic"),
    };
    for want in [
        "case: a stop at the prompt",
        "sent SIGSTOP ",
        "RESTORE.sh --restore",
        "State:\tT (stopped)",
        "SigIgn:",
        "wchan: ",
        heir::PROMPT,
    ] {
        assert!(said.contains(want), "no {want:?} in: {said}");
    }
}

/// The named functions of the shipped RESTORE.sh, each from its `NAME() {`
/// line to the `}` that closes it at the start of a line, byte for byte.
fn shipped_functions(names: &[&str]) -> String {
    let text = tapectl::volume::heir::RESTORE_SH;
    let mut out = String::new();
    for name in names {
        let head = format!("\n{name}() {{");
        let start = text
            .find(&head)
            .unwrap_or_else(|| panic!("RESTORE.sh has no {name}()"))
            + 1;
        let end = start + text[start..].find("\n}\n").expect("the function is closed") + 3;
        out.push_str(&text[start..end]);
    }
    out
}

/// The cartridge prompt's last line (`ask_cartridge`).
const PROMPT_LAST: &str = "Type quit and ENTER to stop the restore.";

/// A driver for #627's tests: the shipped `eject_first`, `ask_cartridge` and
/// `swap_for`, and the script's own three trap lines, asking for slice 2 of 2
/// with every other callee a stub (no cartridge is ever taken). It exits 7
/// when `swap_for` returns 1 (done, quit or the end of the input).
fn prompt_driver(dir: &Path) -> std::path::PathBuf {
    let traps = "\ntrap 'exit 130' INT\ntrap 'exit 129' HUP\ntrap 'exit 143' TERM\n";
    assert!(
        tapectl::volume::heir::RESTORE_SH.contains(traps),
        "the script's own trap lines"
    );
    let functions = shipped_functions(&[
        "qword",
        "where_command",
        "eject_first",
        "ask_cartridge",
        "swap_for",
    ]);
    assert!(functions.contains(PROMPT_LAST), "the prompt's last line");
    let driver = dir.join("prompt.sh");
    std::fs::write(
        &driver,
        format!(
            "#!/bin/bash\nset -euo pipefail{traps}\
             safe_str() {{ printf '%s' \"${{1:0:120}}\"; }}\n\
             holders_of() {{ return 1; }}\n\
             recheck_drive() {{ :; }}\n\
             accept_cartridge() {{ return 1; }}\n\
             {functions}\
             DEVICE=/dev/null DEVICE_WORD=/dev/null SELF=./RESTORE.sh U_NAME=unit U_VER=1 NSL=2 GAVE_UP=0 WORK=/nonexistent U_POS=0\n\
             SL_ENC=(0 10 20)\nSL_SHAE=(- aa bb)\n\
             swap_for 2 || exit 7\nexit 0\n"
        ),
    )
    .unwrap();
    driver
}

/// #627: a trapped INT, HUP or TERM that lands between the cartridge prompt's
/// last line and the `read` that waits for the answer must be taken at once,
/// not at the heir's next ENTER (bash 5.3 runs a pending trap only when `read`
/// returns). [`prompt_driver`]'s input is a pipe nobody writes. Each attempt
/// sends the signal a little after the prompt's last line arrives, the delay
/// swept from 0 to 198 microseconds in steps of two (twice), because the
/// window is some tens of microseconds wide and where it falls depends on the
/// machine. An attempt that has not ended 5 s after its signal is a hang; it
/// is then given one newline, and that it ends then, with the trap's status,
/// names the cause. (Before the fix: 24 and 17 of 200 hung.)
#[test]
fn a_signal_between_the_cartridge_prompt_and_its_read_is_taken_at_once() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};
    const ATTEMPTS: usize = 200;
    let last = PROMPT_LAST;
    let dir = tempfile::tempdir().unwrap();
    let driver = prompt_driver(dir.path());
    fn ended_within(child: &mut Child, bound: Duration) -> Option<ExitStatus> {
        let start = Instant::now();
        loop {
            if let Some(s) = child.try_wait().unwrap() {
                return Some(s);
            }
            if start.elapsed() > bound {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let signals = [
        (nix::libc::SIGINT, "INT", 130),
        (nix::libc::SIGHUP, "HUP", 129),
        (nix::libc::SIGTERM, "TERM", 143),
    ];
    let mut hung = Vec::new();
    for attempt in 0..ATTEMPTS {
        let (sig, name, code) = signals[attempt % signals.len()];
        let mut child = Command::new("bash")
            .arg(&driver)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut err = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            let n = err.read_line(&mut line).unwrap();
            assert!(
                n > 0,
                "attempt {attempt}: the prompt ended before its last line"
            );
            if line.contains(last) {
                break;
            }
        }
        let at = Instant::now() + Duration::from_micros(2 * (attempt % 100) as u64);
        while Instant::now() < at {
            std::hint::spin_loop();
        }
        // SAFETY: kill(2) on the pid of a child this test spawned and has
        // not yet waited for.
        let rc = unsafe { nix::libc::kill(child.id() as nix::libc::pid_t, sig) };
        assert_eq!(rc, 0, "kill -{name}");
        match ended_within(&mut child, Duration::from_secs(5)) {
            Some(s) => assert_eq!(s.code(), Some(code), "SIG{name}, attempt {attempt}"),
            None => {
                let _ = child.stdin.as_mut().unwrap().write_all(b"\n");
                let then = ended_within(&mut child, Duration::from_secs(5));
                if then.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                hung.push(format!(
                    "attempt {attempt}: SIG{name} not taken in 5 s; after one newline: {:?}",
                    then.map(|s| s.code())
                ));
            }
        }
    }
    assert!(
        hung.is_empty(),
        "#627: {} of {ATTEMPTS} signals waited at the prompt for input: {hung:#?}",
        hung.len()
    );
}

/// #627's fix reads the answer a second at a time: an answer typed slowly,
/// across several of those seconds, is kept whole ("do", a pause, "ne"
/// reads as done; "qu", a pause, "it" as quit), and the end of the input is
/// "done", with or without a partial line before it, as it always was.
#[test]
fn the_cartridge_prompt_keeps_an_answer_typed_slowly_and_takes_the_end_of_input_as_done() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let driver = prompt_driver(dir.path());
    let done = "NOTE: going on without it";
    let quit = "NOTE: stopping the restore at your request.";
    // (the pieces written, 2.5 s apart; whether the input is then closed;
    // the NOTE wanted)
    let cases: [(&[&str], bool, &str); 5] = [
        (&["do", "ne\n"], false, done),
        (&["qu", "i", "t\n"], false, quit),
        (&["done\n"], false, done),
        (&["xyz"], true, done),
        (&[], true, done),
    ];
    for (pieces, close, want) in cases {
        let what = format!("{pieces:?}, closed {close}");
        // Under `timeout`: a driver that lost the answer asks again, and
        // would wait for ever on an input held open.
        let mut child = Command::new("timeout")
            .arg("30")
            .arg("bash")
            .arg(&driver)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut err = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while !line.contains(PROMPT_LAST) {
            line.clear();
            assert!(err.read_line(&mut line).unwrap() > 0, "{what}: no prompt");
        }
        let mut stdin = child.stdin.take().unwrap();
        for (i, piece) in pieces.iter().enumerate() {
            if i > 0 {
                std::thread::sleep(Duration::from_millis(2500));
            }
            stdin.write_all(piece.as_bytes()).unwrap();
            stdin.flush().unwrap();
        }
        // The input is closed now, or held open until the driver has ended.
        let held = if close {
            drop(stdin);
            None
        } else {
            Some(stdin)
        };
        let mut rest = String::new();
        err.read_to_string(&mut rest).unwrap();
        let status = child.wait().unwrap();
        drop(held);
        assert_eq!(status.code(), Some(7), "{what}: {rest}");
        assert!(rest.contains(want), "{what}: {rest}");
        assert!(!rest.contains(PROMPT_LAST), "{what}: asked again: {rest}");
    }
}

/// #596 C-1: `prepare_slice` sets the slice being fed to k+1 as soon as slice
/// k's `cat` has returned, while tar may still be reading the last bytes of k.
/// A signal then must not leave the last member of slice k on disk short.
/// The tar stand-in lags a block behind, so that member is cut short when the
/// slow read of slice k+1 is interrupted; after it, every file that is there
/// is whole (volume-format-v3.md 7.4: Ctrl-C leaves no partial file).
#[test]
fn a_signal_just_after_a_slice_was_fed_leaves_no_partial_file_from_that_slice() {
    let t = two();
    let python = heir::host_tool("python3").expect("python3 is needed (first-run.sh needs it too)");
    let real = heir::host_tool("tar").unwrap();
    let truth: std::collections::BTreeMap<&str, &[u8]> = t
        .units
        .iter()
        .find(|u| u.name == UNIT_B)
        .unwrap()
        .files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    // The slices a plain run of the unit reads, in order.
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let plain = h.dest("plain");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        plain.to_str().unwrap(),
        "--unit",
        UNIT_B,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let all = t.slice_positions();
    let read: Vec<usize> = h
        .dd_reads()
        .into_iter()
        .filter(|p| all.contains(p))
        .collect();
    assert!(read.len() > 2, "{read:?}");
    for slow in &read[1..] {
        let h = Heir::of(t);
        let dest = h.dest("out");
        h.put_tool("tar", &heir::lagging_tar(&real, &python, &dest));
        let kb = key(&h, Who::TenantB);
        let held = faults::held_read(*slow);
        let args = [
            "--restore",
            "--key",
            &kb,
            "--to",
            dest.to_str().unwrap(),
            "--unit",
            UNIT_B,
        ];
        let mut r = h.spawn(&args, &held.env());
        held.wait(&h, &mut r);
        r.send("INT", false);
        held.release(&h);
        let o = r.finish();
        let what = format!("SIGINT in the read of tape file {slow}: {}", o.all());
        assert_eq!(o.code, 130, "{what}");
        assert!(no_work_dir_in(&dest), "{what}");
        // A file the unit's truth does not list (its dotfile) is not judged.
        for (path, bytes) in heir::tree(&dest) {
            if let Some(whole) = truth.get(path.as_str()) {
                assert_eq!(*whole, bytes.as_slice(), "partial {path:?}: {what}");
            }
        }
    }
}

/// R8: a cartridge is taken only by the sha256 of the slice needed, listed in
/// its front index at a position its own seal covers. Each wrong cartridge is
/// named, the prompt asks again, and the right one is taken at the end: the
/// same cartridge again, a blank one, another layout's, one that is not
/// tapectl's, one the drive cannot read, one with no readable seal, one that
/// lists the slice past its seal, and one that lists no such slice. A
/// cartridge whose front index is unreadable is read by the seal's copy.
///
/// File 0 is no part of that rule (ADR-0012 item 313): a cartridge whose File
/// 0 alone does not read, or states nothing, is taken or refused by its front
/// index and seal marker (`tests/heir_restore_s6.rs`). So the cartridge that
/// is not tapectl's is one NO file of which is tapectl's, and the one the
/// drive cannot read gives neither its File 0, its front index nor its seal.
#[test]
fn a_cartridge_is_taken_only_by_the_next_slices_hash_at_a_position_its_seal_covers() {
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    h.shelve_blank("BLANK");
    let mut f = t[2].files.clone();
    f[0] = file_0_with(&t[2], |s| {
        s.replace("tapectl-volume-v3", "tapectl-volume-v2")
            .replace("layout_version = 3", "layout_version = 2")
    });
    h.shelve("LAYOUT2", &f);
    let mut f: Vec<Vec<u8>> = t[2]
        .files
        .iter()
        .map(|_| b"a file of some other tape".to_vec())
        .collect();
    f[0] = b"the first file of some other tape".to_vec();
    h.shelve("NOTTAPE", &f);
    h.copy_cart("HEIR02", "UNREAD");
    for n in [0, 3, t[1].files.len() - 1] {
        h.fail_file("UNREAD", n);
    }
    let mut f = t[1].files.clone();
    let last = f.len() - 1;
    f[last] = b"junk where the seal marker was".to_vec();
    h.shelve("NOSEAL", &f);
    // The first tape's own plan lists slice 4 past its seal; this copy is a
    // different cartridge (another uuid).
    let mut f = t[0].files.clone();
    f[0] = file_0_with(&t[0], |s| {
        s.replace(&t[0].volume_uuid, "00000000-0000-4000-8000-00000000f0f0")
    });
    h.shelve("PAST", &f);
    let mut f = t[1].files.clone();
    f[3] = b"the front index is gone".to_vec();
    h.shelve("RUNG2", &f);
    let offers = [
        "HEIR01", "BLANK", "LAYOUT2", "NOTTAPE", "UNREAD", "NOSEAL", "PAST", "HEIR03", "RUNG2",
        "HEIR03",
    ];
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |k, _| {
        assert!(k <= offers.len(), "asked too often");
        h.load(offers[k - 1]);
        Some(String::new())
    });
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(&t[0], UNIT_A, &dest);
    let all = o.all();
    assert_eq!(all.matches(heir::PROMPT).count(), offers.len(), "{all}");
    for (needle, n) in [
        ("is the same cartridge as the one already in the drive", 1),
        ("this cartridge is blank", 1),
        ("a tapectl volume of Layout 2", 1),
        ("this cartridge is not a tapectl volume", 1),
        ("this cartridge is unreadable: its first file", 1),
        ("Its seal marker cannot be read", 1),
        ("but the tape ended after file", 1),
        ("lists no data slice with the sha256 of slice 4", 1),
        (
            "the front index of this cartridge is unreadable: using the seal marker's copy",
            1,
        ),
    ] {
        assert_eq!(all.matches(needle).count(), n, "{needle:?}:\n{all}");
    }
    assert!(!all.contains("FATAL"), "{all}");
    // Nothing is read from a cartridge not taken but File 0, the front index
    // and the seal (R5): never one of its slices.
    let by = h.reads_by_cartridge();
    // File 0, File 3 and the last file (the seal, where there is one).
    let ends: Vec<usize> = t.iter().map(|x| x.files.len() - 1).collect();
    for (i, reads) in by.iter().enumerate().skip(1).take(7) {
        assert!(
            reads.iter().all(|p| *p == 0 || *p == 3 || ends.contains(p)),
            "refused cartridge {i} was read past its seal: {reads:?}"
        );
    }
}

/// Where the rest is, by the index of the tape the restore started on. From
/// the last tape: the index names the earlier ones, each with its run. From
/// the first: a tape never names one written after it, so the prompt says
/// so and sends to `--where` on the newest tape. With no index: that is said.
#[test]
fn the_prompt_names_the_tapes_the_index_names_and_says_where_to_look_when_it_names_none() {
    let t = span3();
    // From the last tape.
    let h = Heir::of_series(&[&t[2], &t[0], &t[1]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run(&restore_all(&ka, &dest));
    assert_eq!(o.code, 1, "{}", o.all());
    let all = o.all();
    for needle in [
        "needs slice 1 of 8 next",
        "tape HEIR01 (cartridge serial not recorded): slices 1 to 3",
        "NOT ON THIS CARTRIDGE: slices 1-5 of 8",
        "tape HEIR02 (cartridge serial not recorded): slices 4 to 5",
    ] {
        assert!(all.contains(needle), "{needle:?}:\n{all}");
    }
    // The last tape's own files came back whole, and nothing else.
    assert_eq!(
        std::fs::read(dest.join("notes.txt")).unwrap(),
        truth(&t[0], "notes.txt")
    );
    assert!(!dest.join(LARGE).exists());
    // From the first.
    let h = Heir::of_series(&[&t[0]]);
    let dest = h.dest("out");
    let o = h.run(&restore_all(&key(&h, Who::TenantA), &dest));
    let all = o.all();
    assert!(
        all.contains("No tape the index in this tape's envelope names holds slice 4")
            && all.contains("--where alpha-unit --key KEY on the newest tape you hold names them"),
        "{all}"
    );
    // With no index.
    let no_index = span_series("none", 1, vec![Some(2), Some(1), None], true);
    let h = Heir::of_series(&[&no_index[0]]);
    let dest = h.dest("out");
    let o = h.run(&restore_all(&key(&h, Who::TenantA), &dest));
    let all = o.all();
    assert!(
        all.contains("This tape's envelope carries no index, so no tape is named"),
        "{all}"
    );
    assert!(
        all.contains("carries no index, so no tape is named: "),
        "{all}"
    );
}

/// A start on the middle tape: the file that began on the first tape is not
/// restored (its first slice is not here), the files of its own slices are.
#[test]
fn a_start_on_the_middle_tape_skips_the_file_begun_before_it_and_restores_the_rest() {
    let t = span3();
    let h = Heir::of_series(&[&t[1], &t[0], &t[2]]);
    let dest = h.dest("out");
    let o = h.run(&restore_all(&key(&h, Who::TenantA), &dest));
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.all().contains("needs slice 1 of 8 next"), "{}", o.all());
    assert!(!dest.join(LARGE).exists(), "no piece of the long file");
    assert!(list_of(&dest).iter().any(|p| p == LARGE));
    // Slice 5 holds the folders, the link and the first mid files.
    assert_eq!(
        std::fs::read(dest.join("inner/mid-1.dat")).unwrap(),
        truth(&t[0], "inner/mid-1.dat")
    );
    assert!(no_work_dir_in(&dest));
}

/// `--path` across cartridges: the file lies in slices 2 to 4. Started on the
/// first tape it reads slices 2 and 3 there and asks for the cartridge that
/// holds slice 4 and no other; started on the second it asks for the one that
/// holds slice 2, then for the second again.
#[test]
fn a_path_across_cartridges_asks_for_the_cartridge_that_holds_each_slice() {
    let t = span3();
    for (start, offers) in [
        ("HEIR01", vec!["HEIR02"]),
        ("HEIR02", vec!["HEIR01", "HEIR02"]),
    ] {
        let mut series: Vec<&Tape> = t.iter().filter(|x| x.label == start).collect();
        series.extend(t.iter().filter(|x| x.label != start));
        let h = Heir::of_series(&series);
        let dest = h.dest("out");
        let ka = key(&h, Who::TenantA);
        let o = h.run_prompted(
            &[
                "--restore",
                "--key",
                &ka,
                "--unit",
                UNIT_A,
                "--path",
                LARGE,
                "--to",
                dest_str(&dest),
            ],
            |k, text| {
                assert!(k <= offers.len(), "{start}: asked too often: {text}");
                h.load(offers[k - 1]);
                Some(String::new())
            },
        );
        assert_eq!(o.code, 0, "{start}: {}", o.all());
        assert_eq!(
            std::fs::read(dest.join(LARGE)).unwrap(),
            truth(&t[0], LARGE)
        );
        let others: Vec<String> = std::fs::read_dir(&dest)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != LARGE)
            .collect();
        assert!(
            others.is_empty(),
            "{start}: only the named file: {others:?}"
        );
        let by = h.reads_by_cartridge();
        assert_eq!(by.len(), offers.len() + 1, "{start}: {:?}", h.ops());
        if start == "HEIR01" {
            // The second cartridge gives its slice 4 and nothing else.
            assert_eq!(slice_reads(&t[1], &by[1]), positions(&t[1], 4, 4));
        }
    }
}

/// The repair asks for a cartridge too: a file that lies across two
/// cartridges is on the list of a run that had only one of them, and the
/// repair, given both in turn, restores it whole.
#[test]
fn the_repair_asks_for_the_cartridge_a_listed_file_needs() {
    let t = span3();
    let h = Heir::of_series(&[&t[1], &t[0], &t[2]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run(&restore_all(&ka, &dest));
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(list_of(&dest).iter().any(|p| p == LARGE));
    h.load("HEIR01");
    let list = dest.join(".tapectl-damaged-files.txt");
    let o = h.run_prompted(
        &[
            "--restore",
            "--key",
            &ka,
            "--to",
            dest_str(&dest),
            "--paths-from",
            dest_str(&list),
        ],
        |k, text| {
            assert!(k <= 3, "{text}");
            // The listed files lie in slices 1-3 and 6-8: slice 4 (the last
            // piece of the long file) comes from HEIR02, slice 6 on from
            // HEIR03.
            h.load(["HEIR02", "HEIR03", "HEIR03"][k - 1]);
            Some(String::new())
        },
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(&t[0], UNIT_A, &dest);
    assert!(!list.exists());
}

/// BusyBox tar across a swap: one tar run of three cartridges' slices.
#[test]
fn busybox_tar_restores_across_the_swaps() {
    let Some(bb) = optional_tool("busybox") else {
        return;
    };
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    h.put_tool(
        "tar",
        &format!("#!/bin/sh\nexec {} tar \"$@\"\n", bb.display()),
    );
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |k, _| {
        h.load(["HEIR02", "HEIR03"][k - 1]);
        Some(String::new())
    });
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stdout
            .contains("no ACL, no extended attribute, no sub-second time"),
        "{}",
        o.stdout
    );
    assert_restored(&t[0], UNIT_A, &dest);
}

// ---- a name that is not UTF-8 (ADR-0012 item 297, #569; the plan's T4.17) ----
//
// The big unit of a `raw_names` tape holds a Latin-1 file, a folder so named with
// a file in it, a hard link and two symbolic links (one whose target is such a
// name, one whose target is not UTF-8 and is nowhere), and a UTF-8 file whose
// name holds the TEXT `\xe9`. Every name is a real one on this host's filesystem.

fn raw_shape() -> Shape {
    let mut shape = Shape::two();
    shape.raw_names = true;
    shape
}

fn raw() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| Tape::build(&raw_shape()))
}

fn raw_copies() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = raw_shape();
        shape.copies = 2;
        Tape::build_series(&shape)
    })
}

fn os(bytes: &[u8]) -> &std::ffi::OsStr {
    std::os::unix::ffi::OsStrExt::from_bytes(bytes)
}

/// A name's bytes as `--list` and the damaged-file list write them.
fn escaped_bytes(name: &[u8]) -> String {
    tapectl::volume::index::escape_bytes(name).into_owned()
}

/// Every raw-named regular file of unit B came back, byte for byte.
fn assert_raw_restored(t: &Tape, dest: &Path, except: &[&[u8]]) {
    let got = heir::tree_bytes(dest);
    let truth = &t.units.iter().find(|u| u.name == UNIT_B).unwrap().raw_files;
    assert!(
        !truth.is_empty(),
        "positive control: the tape has raw names"
    );
    for (name, bytes) in truth {
        if except.contains(&name.as_slice()) {
            continue;
        }
        assert_eq!(
            got.get(name),
            Some(bytes),
            "{} came back byte for byte",
            escaped_bytes(name)
        );
    }
}

/// `--list` prints the names escaped; a whole restore gives them back as bytes,
/// the hard link is still one file and the symbolic links' targets are right;
/// the per-file check, which unescapes the table's path to name the file, passes.
#[test]
fn a_unit_of_names_that_are_not_utf8_is_listed_escaped_and_restores_byte_for_byte() {
    let t = raw();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let rows = list_rows(&h, &kb, UNIT_B);
    for name in [
        &b"caf\xe9.txt"[..],
        b"dir\xe9",
        b"dir\xe9/in\xff.bin",
        b"hard\xe9-link",
        b"lit\\xe9.txt",
        b"sym\xe9-link",
    ] {
        let esc = escaped_bytes(name);
        assert!(rows.iter().any(|r| r.3 == esc), "{esc:?} in {rows:?}");
    }
    // The two spellings are two names: the byte and the text.
    assert_eq!(escaped_bytes(b"caf\xe9.txt"), "caf\\xe9.txt");
    assert_eq!(escaped_bytes(b"lit\\xe9.txt"), "lit\\\\xe9.txt");
    let o = h.run(&["--list", "--key", &kb, "--unit", UNIT_B]);
    assert!(
        o.stdout.contains("a backslash in a name is \\\\"),
        "--list says how a path is typed: {}",
        o.stdout
    );
    let dest = h.dest("whole");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
    assert_raw_restored(t, &dest, &[]);
    use std::os::unix::fs::MetadataExt;
    let ino = |n: &[u8]| std::fs::metadata(dest.join(os(n))).unwrap().ino();
    assert_eq!(
        ino(b"caf\xe9.txt"),
        ino(b"hard\xe9-link"),
        "one file, two names"
    );
    assert_eq!(
        std::fs::read_link(dest.join(os(b"sym\xe9-link"))).unwrap(),
        std::path::PathBuf::from(os(b"caf\xe9.txt"))
    );
    assert_eq!(
        std::fs::read_link(dest.join(os(b"to-\xfe\xfd-target"))).unwrap(),
        std::path::PathBuf::from(os(b"\xff\xfegone"))
    );
    assert!(
        o.stdout.contains("File check: all"),
        "the per-file check ran over the names: {}",
        o.stdout
    );
}

/// `--path` takes the escaped form `--list` prints: the byte name, the folder,
/// the name with the TEXT `\xe9`, and a UTF-8 name with a backslash (`\\`). The
/// raw form of a backslash name is not a name in the table.
#[test]
fn path_takes_the_escaped_form_and_tells_the_byte_from_the_text() {
    let t = raw();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let dest = h.dest("paths");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        "caf\\xe9.txt",
        "--path",
        "dir\\xe9/in\\xff.bin",
        "--path",
        "lit\\\\xe9.txt",
        "--path",
        &escaped("odd\\back name.txt"),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    let got = heir::tree_bytes(&dest);
    let names: Vec<&[u8]> = got.keys().map(|k| k.as_slice()).collect();
    assert_eq!(
        names,
        [
            &b"caf\xe9.txt"[..],
            b"dir\xe9/in\xff.bin",
            b"lit\\xe9.txt",
            b"odd\\back name.txt"
        ],
        "only the named files, by their bytes"
    );
    assert_raw_restored(
        t,
        &dest,
        &[
            b"hard\xe9-link",
            b"dir\xe9/in\xff.bin",
            b"caf\xe9.txt",
            b"lit\\xe9.txt",
        ],
    );
    // The text `\xe9` is not the byte 0xe9: naming the byte does not bring the
    // file of that text, and a raw backslash is not the escaped one.
    let none = h.dest("none");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&none),
        "--unit",
        UNIT_B,
        "--path",
        "lit\\xe9.txt",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("are not in the file table"),
        "{}",
        o.stderr
    );
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&none),
        "--unit",
        UNIT_B,
        "--path",
        "odd\\back name.txt",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
}

/// A damaged slice with a raw-named file in it: the per-file check names it
/// escaped in the damaged-file list (one line, valid UTF-8), the list given to
/// `--paths-from` on another copy restores it byte for byte, and a TAB, an LF
/// or a raw name typed to `--path` is refused with the way to type it.
#[test]
fn the_damaged_file_list_round_trips_a_name_that_is_not_utf8() {
    let t = &raw_copies()[0];
    let t2 = &raw_copies()[1];
    let h1 = Heir::of(t);
    let kb = key(&h1, Who::TenantB);
    let rows = list_rows(&h1, &kb, UNIT_B);
    let (_, slice, _, _) = row_esc(&rows, "caf\\xe9.txt");
    h1.flip(slice_pos(t, UNIT_B, *slice), 300);
    let dest = h1.dest("first");
    let o = h1.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    let listed = damaged_list(&dest);
    assert!(
        listed.iter().any(|l| l == "caf\\xe9.txt"),
        "the name is in the list, escaped: {listed:?}"
    );
    assert!(
        std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).is_ok(),
        "the list is UTF-8 text"
    );
    let h2 = Heir::of(t2);
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--paths-from",
        dest.join(".tapectl-damaged-files.txt").to_str().unwrap(),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!dest.join(".tapectl-damaged-files.txt").exists());
    assert_raw_restored(t, &dest, &[]);
    assert_restored(t, UNIT_B, &dest);
    // A real TAB in --path is refused with the way to write it.
    let o = h2.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&h2.dest("tab")),
        "--unit",
        UNIT_B,
        "--path",
        "a\tb",
    ]);
    assert_eq!(o.code, 2, "{}", o.all());
    assert!(o.stderr.contains("written \\t, \\n or \\r"), "{}", o.stderr);
}

/// The one unescape program, by itself, under every awk the host has: each case
/// of the escape comes out as the bytes it stands for, a name that ends in a
/// newline survives, and `printf %b`'s other escapes are NOT read.
#[test]
fn lint_the_unescape_awk_program_writes_the_same_bytes_under_every_awk() {
    let script = String::from_utf8(tapectl::volume::heir::RESTORE_SH.as_bytes().to_vec()).unwrap();
    let start = script.find("AWK_UNESC='").expect("the program") + "AWK_UNESC='".len();
    let program = &script[start..start + script[start..].find("\n'\n").unwrap()];
    assert!(program.contains("%c"), "the bytes are written by code");
    let cases: [(&str, &[u8]); 10] = [
        ("caf\\xe9.txt", b"caf\xe9.txt"),
        ("a\\\\b\\\\xe9", b"a\\b\\xe9"),
        ("tab\\tx\\nq\\r", b"tab\tx\nq\r"),
        ("plain-\u{e9}", "plain-\u{e9}".as_bytes()),
        ("\\xff\\xfe", b"\xff\xfe"),
        ("bad\\q", b"bad\\q"),
        ("end\\", b"end\\"),
        ("\\x4", b"\\x4"),
        ("\\c stops\\x41", b"\\c stopsA"),
        ("", b""),
    ];
    for (name, body) in awks() {
        let dir = tempfile::tempdir().unwrap();
        let prog = dir.path().join("unesc.awk");
        std::fs::write(&prog, program).unwrap();
        let mut ran = 0;
        for (text, want) in &cases {
            use std::io::Write;
            let tool = body.replace("\"$@\"", &format!("-f {} \"$@\"", prog.display()));
            let sh = dir.path().join("run.sh");
            std::fs::write(&sh, format!("#!/bin/sh\n{tool}")).unwrap();
            let mut child = std::process::Command::new("sh")
                .arg(&sh)
                .env("LC_ALL", "C")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert_eq!(out.stdout, *want, "{name}: {text:?}");
            ran += 1;
        }
        assert_eq!(ran, cases.len(), "{name}");
    }
}

/// The per-file check names a damaged file whose name is not UTF-8 by its
/// escaped form (the list's own, `--list`'s), and the run fails as it does for
/// any damaged file. A tar stand-in overwrites the bytes of `dir\xe9/in\xff.bin`
/// after the real tar ran (exit 0); the same run undamaged passes.
#[test]
fn the_file_check_names_a_damaged_non_utf8_file_by_its_escaped_name() {
    let t = raw();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    // Positive control: undamaged, the same run passes and writes no list.
    let clean = h.dest("clean");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&clean),
        "--unit",
        UNIT_B,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("File check: all"), "{}", o.stdout);
    assert!(!clean.join(".tapectl-damaged-files.txt").exists());

    let real = heir::host_tool("tar").unwrap();
    h.put_tool(
        "tar",
        &format!(
            r#"#!/bin/bash
dest=""
args=("$@")
for ((i = 0; i < ${{#args[@]}}; i++)); do
  if [ "${{args[$i]}}" = -C ]; then dest=${{args[$((i + 1))]}}; fi
done
"{real}" "$@"
rc=$?
if [ -n "$dest" ] && [ -f "$dest/"$'dir\xe9/in\xff.bin' ]; then
  printf 'wrong bytes' > "$dest/"$'dir\xe9/in\xff.bin'
fi
exit $rc
"#,
            real = real.display()
        ),
    );
    let dest = h.dest("damaged");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains("RESTORE INCOMPLETE: 1 path(s)"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("File check: 1 of "), "{}", o.stdout);
    // The stand-in did damage the file: the bytes on disk are the wrong ones.
    assert_eq!(
        std::fs::read(dest.join(os(b"dir\xe9/in\xff.bin"))).unwrap(),
        b"wrong bytes"
    );
    assert_eq!(
        damaged_list(&dest),
        vec![escaped_bytes(b"dir\xe9/in\xff.bin")],
        "named by its escaped form, never as raw bytes"
    );
    assert_eq!(escaped_bytes(b"dir\xe9/in\xff.bin"), "dir\\xe9/in\\xff.bin");
}

// ---- the next slice is read while one is decrypted (CTO 2026-11-24) ----

/// What `log_reads_and_decrypts` saw, in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    /// A `dd` began on this tape file, in the process with this id.
    Dd(usize, u32),
    AgeStart,
    AgeEnd,
}

fn events(h: &Heir) -> Vec<Event> {
    std::fs::read_to_string(h.root.path().join("state/events"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            match w.first().copied() {
                Some("dd") => Some(Event::Dd(w[1].parse().ok()?, w[3].parse().ok()?)),
                Some("age-start") => Some(Event::AgeStart),
                Some("age-end") => Some(Event::AgeEnd),
                _ => None,
            }
        })
        .collect()
}

/// For each slice decryption in turn (the i-th `age-end`, from 1), how many
/// reads of the slice positions `slices` had begun by its end. Without a read
/// ahead it is i: slice i+1 is read after slice i is decrypted. With it, i+1
/// where slice i+1's read began while slice i decrypted.
fn reads_begun_at_each_decrypt_end(evs: &[Event], slices: &[usize]) -> Vec<usize> {
    let mut begun = 0;
    let mut out = Vec::new();
    for e in evs {
        match e {
            Event::Dd(p, _) if slices.contains(p) => begun += 1,
            Event::AgeEnd => out.push(begun),
            _ => {}
        }
    }
    out
}

/// Read-ahead, depth one: while slice k is decrypted, the read of slice k+1
/// (on the cartridge in the drive) has already begun, at least once in a unit
/// of several slices, and never more than one slice ahead. Each slice is read
/// once, and the unit comes back byte for byte.
#[test]
fn the_next_slice_is_read_from_the_tape_while_one_is_decrypted() {
    let t = two();
    let h = Heir::of(t);
    h.log_reads_and_decrypts("0.3");
    let (o, dest) = restore_unit_b(&h);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
    assert_restored(t, UNIT_B, &dest);
    let all = t.slice_positions();
    let reads: Vec<usize> = h
        .dd_reads()
        .into_iter()
        .filter(|p| all.contains(p))
        .collect();
    assert!(
        reads.len() > 2,
        "unit B is read in several slices: {reads:?}"
    );
    let mut once = reads.clone();
    once.sort_unstable();
    once.dedup();
    assert_eq!(
        once.len(),
        reads.len(),
        "each slice is read once: {reads:?}"
    );
    let evs = events(&h);
    let at_end = reads_begun_at_each_decrypt_end(&evs, &reads);
    assert_eq!(at_end.len(), reads.len(), "one decryption a slice: {evs:?}");
    for (i, n) in at_end.iter().enumerate() {
        assert!(
            *n <= i + 2,
            "never more than one slice ahead: decryption {} ended with {n} reads begun: {evs:?}",
            i + 1
        );
    }
    assert!(
        at_end.iter().enumerate().any(|(i, n)| *n == i + 2),
        "slice k+1's read begins before slice k's decryption ends, at least once: {at_end:?} {evs:?}"
    );
}

/// The data slices unit B's whole restore reads, in order, on a clean run.
fn unit_b_reads(t: &Tape) -> Vec<usize> {
    let h = Heir::of(t);
    let (o, _) = restore_unit_b(&h);
    assert_eq!(o.code, 0, "{}", o.all());
    data_reads(t, &h)
}

/// The positive control of a read ahead: the read of tape file `pos` began
/// before the `nth` slice decryption (from 1) ended.
fn read_began_during_decrypt(evs: &[Event], pos: usize, nth: usize) -> bool {
    let at = evs
        .iter()
        .position(|e| matches!(e, Event::Dd(p, _) if *p == pos));
    let end = evs
        .iter()
        .enumerate()
        .filter(|(_, e)| **e == Event::AgeEnd)
        .nth(nth - 1)
        .map(|(i, _)| i);
    matches!((at, end), (Some(a), Some(e)) if a < e)
}

/// A slice read ahead that fails is judged in the words of a read made when
/// it is asked for, and the verdict is that slice's: the tape cannot give it,
/// its bytes are not the front index's, the work directory fills while it is
/// read ahead, or its copy is cut short while every byte streams whole.
#[test]
fn a_slice_read_ahead_that_fails_has_the_verdict_of_a_read_made_then() {
    let t = two();
    let reads = unit_b_reads(t);
    let p = reads[1];
    let enc = t.size_of(p);
    // The tape cannot give it.
    let h = Heir::of(t);
    h.log_reads_and_decrypts("0.3");
    std::fs::write(h.root.path().join("files").join(format!(".fail.{p}")), "").unwrap();
    let (o, _) = restore_unit_b(&h);
    assert!(
        read_began_during_decrypt(&events(&h), p, 1),
        "{:?}",
        events(&h)
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!(
            "NOTE: reading tape file {p} failed: dd: error reading"
        )) && o
            .stderr
            .contains(&format!("slice 2: the tape could not be read at file {p}")),
        "{}",
        o.stderr
    );
    assert!(
        !o.stderr.contains("differs from the front index"),
        "{}",
        o.stderr
    );
    // Its bytes are not the ones the front index lists.
    let h = Heir::of(t);
    h.log_reads_and_decrypts("0.3");
    h.flip(p, 100);
    let (o, _) = restore_unit_b(&h);
    assert!(
        read_began_during_decrypt(&events(&h), p, 1),
        "{:?}",
        events(&h)
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!(
            "slice 2: file {p} differs from the front index's hash"
        )),
        "{}",
        o.stderr
    );
    assert!(
        !o.stderr.contains("could not be read at file"),
        "{}",
        o.stderr
    );
    // The work directory fills while it is read ahead: the run ends, and the
    // tape is not blamed.
    let h = Heir::of(t);
    h.log_reads_and_decrypts("0.3");
    let fault = faults::copy_full(work::READ_AHEAD);
    h.inject(&fault);
    let (o, _) = restore_unit_b(&h);
    h.assert_fired(&fault, "the read ahead fills");
    assert!(
        read_began_during_decrypt(&events(&h), p, 1),
        "{:?}",
        events(&h)
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!(
            "FATAL: reading tape file {p} into the work directory failed: tee: "
        )) && o
            .stderr
            .contains("cannot take it: it is full, or not writable"),
        "{}",
        o.stderr
    );
    for bad_words in [
        "could not be read at file",
        "differs from the front index",
        "RESTORE COMPLETE",
    ] {
        assert!(!o.all().contains(bad_words), "{bad_words}: {}", o.all());
    }
    // Its copy is cut short while every byte streams whole, loudly or not.
    for loud in [true, false] {
        let h = Heir::of(t);
        h.log_reads_and_decrypts("0.3");
        h.inject(&faults::copy_cut_short(work::READ_AHEAD, loud));
        let (o, _) = restore_unit_b(&h);
        assert!(
            h.root.path().join("state/tee.cut").exists(),
            "loud={loud}: {}",
            o.all()
        );
        assert!(
            read_began_during_decrypt(&events(&h), p, 1),
            "{:?}",
            events(&h)
        );
        assert_eq!(o.code, 1, "loud={loud}: {}", o.all());
        let words = if loud {
            format!("FATAL: reading tape file {p} into the work directory failed: tee: ")
        } else {
            format!(
                "FATAL: writing slice 2 into the work directory failed: the copy holds 1000 of the {enc} bytes read from tape file {p}"
            )
        };
        assert!(o.stderr.contains(&words), "loud={loud}: {}", o.stderr);
        assert!(
            o.stderr
                .contains("cannot take it: it is full, or not writable"),
            "loud={loud}: {}",
            o.stderr
        );
        for bad_words in [
            "could not be read at file",
            "differs from the front index",
            "could not decrypt",
            "RESTORE COMPLETE",
        ] {
            assert!(
                !o.all().contains(bad_words),
                "loud={loud} {bad_words}: {}",
                o.all()
            );
        }
    }
}

/// Is process `pid` running: there, and not a zombie? Where nothing reaps
/// orphans (docker's PID 1 without `--init`), a killed tool stays a zombie,
/// which holds no file open, the tape included.
fn running(pid: u32) -> bool {
    let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = s
        .rfind(") ")
        .and_then(|i| s[i + 2..].split_whitespace().next());
    !matches!(state, None | Some("Z") | Some("X"))
}

/// The processes of a run still alive: each one whose environment names this
/// run's directory tape and whose name is one of the tools a read runs.
fn live_tools(h: &Heir) -> Vec<(u32, String)> {
    let mark = format!("FAKE_TAPE={}", h.root.path().join("state").display());
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        if !env.split(|b| *b == 0).any(|v| v == mark.as_bytes()) {
            continue;
        }
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let comm = comm.trim().to_string();
        if [
            "dd",
            "dd.fake",
            "sleep",
            "head",
            "tee",
            "sha256sum",
            "cat",
            "mt",
        ]
        .contains(&comm.as_str())
        {
            out.push((pid, comm));
        }
    }
    out
}

/// TERM while a slice is being read ahead: the run ends as a kill does, the
/// work directory is gone, and nothing of the read is left running (the read
/// is a process group of its own, stopped and waited for on the way out).
#[test]
fn a_kill_while_a_slice_is_read_ahead_leaves_no_process_of_it_behind() {
    let t = two();
    let reads = unit_b_reads(t);
    let p = reads[1];
    let h = Heir::of(t);
    h.log_reads_and_decrypts("0.3");
    let dest = h.dest("out");
    let kb = key(&h, Who::TenantB);
    let held = faults::held_read(p);
    let args = ["--restore", "--key", &kb, "--to", dest_str(&dest)];
    let mut r = h.spawn(&args, &held.env());
    held.wait(&h, &mut r);
    let evs = events(&h);
    let dd_pid = evs
        .iter()
        .find_map(|e| match e {
            Event::Dd(q, pid) if *q == p => Some(*pid),
            _ => None,
        })
        .expect("the read of slice 2 began");
    // Positive control: the read ahead runs, and the scan sees it.
    assert!(running(dd_pid), "the read of tape file {p} is running");
    assert!(
        live_tools(&h).iter().any(|(pid, _)| *pid == dd_pid),
        "{:?}",
        live_tools(&h)
    );
    r.signal("TERM");
    let o = r.finish();
    // The kill ended the read ahead; nothing is left to release.
    held.release(&h);
    assert_eq!(o.code, 143, "{}", o.all());
    assert!(
        !running(dd_pid),
        "the read ahead's dd ({dd_pid}) is gone when the run has ended: {}",
        o.all()
    );
    assert_eq!(live_tools(&h), vec![], "{}", o.all());
    assert!(no_work_dir_in(&dest), "{}", o.all());
    assert!(!o.all().contains("Terminated"), "{}", o.all());
}

/// A read ahead still running when the next slice asked for is not on the
/// cartridge in the drive: slice 2 (the first of the long file's run, 2 to 4)
/// fails to decrypt while slice 3 is read ahead, slowly, so the restore goes
/// on to slice 5, which is on the next tape. At that prompt the read ahead
/// has been waited for: no slice file waits in the work directory (item 267),
/// no read of it is running, and nothing touches the tape while it waits.
#[test]
fn a_read_ahead_in_flight_before_a_swap_ends_before_the_prompt() {
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    h.log_reads_and_decrypts("0.3");
    let fault = faults::logged_decrypt("0.3", Some(2));
    h.inject(&fault);
    let p3 = positions(&t[0], 3, 3)[0];
    let slow = format!("{p3}:2");
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let args = restore_all(&ka, &dest);
    let mut r = h.spawn(&args, &[("FAKE_DD_SLOW", slow.as_str())]);
    let mut asked = 0;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(200);
    let code = loop {
        let text = r.text();
        let n = text.matches(heir::PROMPT).count();
        if n > asked {
            asked = n;
            if asked == 1 {
                // Positive control: slice 3 was read ahead (its slow read began
                // while slice 2 decrypted).
                let evs = events(&h);
                assert!(read_began_during_decrypt(&evs, p3, 2), "{evs:?}");
                let dd_pid = evs
                    .iter()
                    .find_map(|e| match e {
                        Event::Dd(q, pid) if *q == p3 => Some(*pid),
                        _ => None,
                    })
                    .unwrap();
                assert!(
                    !running(dd_pid),
                    "the read ahead of slice 3 has ended at the prompt"
                );
                assert_eq!(live_tools(&h), vec![], "{text}");
                let work = std::fs::read_dir(&dest)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| {
                        p.file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with(".tapectl-work")
                    })
                    .expect("the work directory");
                for e in std::fs::read_dir(&work).unwrap() {
                    let name = e.unwrap().file_name().to_string_lossy().into_owned();
                    assert!(!name.starts_with("slice."), "{name} waits at the prompt");
                }
                let before = h.ops();
                std::thread::sleep(std::time::Duration::from_secs(1));
                assert_eq!(h.ops(), before, "no mt or dd while the prompt waits");
            }
            h.load(["HEIR02", "HEIR03"][asked - 1]);
            r.type_line("");
        }
        if let Some(code) = r.try_wait() {
            break code;
        }
        assert!(std::time::Instant::now() < until, "{}", r.text());
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    h.assert_fired(&fault, "the second slice's decryption fails");
    let all = r.text();
    assert_eq!(asked, 2, "{all}");
    assert_eq!(code, 1, "{all}");
    assert!(all.contains("slice 2: age could not decrypt it"), "{all}");
    assert!(
        all.contains("slice 3: part of the long member whose first slice is bad"),
        "{all}"
    );
    assert!(list_of(&dest).iter().any(|p| p == LARGE), "{all}");
    assert!(no_work_dir_in(&dest), "{all}");
}

/// Named paths read ahead too: the next slice a wanted member needs is read
/// while the one before it decrypts, each slice once, and the files are right.
#[test]
fn named_paths_read_the_next_slice_they_need_while_one_is_decrypted() {
    let t = two();
    let h = Heir::of(t);
    let k = key(&h, Who::TenantB);
    let rows = list_rows(&h, &k, UNIT_B);
    let first = format!("inner/{UNIT_B}-deep.dat");
    let (_, s1, _, _) = row(&rows, &first);
    let (_, s2, _, _) = row(&rows, "notes.txt");
    assert_ne!(s1, s2, "two slices");
    let mut want = vec![slice_pos(t, UNIT_B, *s1), slice_pos(t, UNIT_B, *s2)];
    want.sort_unstable();
    h.log_reads_and_decrypts("0.3");
    h.reset_ops();
    let dest = h.dest("two");
    let o = h.run(&[
        "--restore",
        "--key",
        &k,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        "notes.txt",
        "--path",
        &first,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(data_reads(t, &h), want, "each slice once: {:?}", h.ops());
    assert!(
        read_began_during_decrypt(&events(&h), want[1], 1),
        "{:?}",
        events(&h)
    );
    let got = heir::tree(&dest);
    assert_eq!(got.len(), 2, "{:?}", got.keys());
    for (path, bytes) in unit_files(t, UNIT_B) {
        if let Some(have) = got.get(path) {
            assert_eq!(have, bytes, "{path}");
        }
    }
}

/// The read ahead is taken only where there is room for it: a work directory
/// with room for two of the unit's largest slices (the space check's need)
/// and not three restores the unit whole, each slice read once, and never
/// holds more than it has room for. On a disk of its own, the slices that
/// would not fit are not read ahead (a few small ones still may be); on the
/// disk of `--to`, where tar's pipe may still hold up to a megabyte that is
/// not yet on the disk, none is.
#[test]
fn a_work_directory_with_room_for_two_slices_restores_whole_without_a_read_ahead() {
    let t = two();
    let reads = unit_b_reads(t);
    let big = reads.iter().map(|p| t.size_of(*p) as u64).max().unwrap();
    // The work directory on a disk of its own.
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    h.log_reads_and_decrypts("0.3");
    let work = h.dest("workdir");
    let dest = h.dest("out");
    let fault = faults::slice_disk(&dest, Some(&work), 2 * big + 1024);
    h.inject(&fault);
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--work",
        dest_str(&work),
    ]);
    h.assert_fired(&fault, "df sizes the slices' disk");
    assert!(
        !h.root.path().join("state/overfull").exists(),
        "the work directory held more than it has room for: {}",
        o.all()
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.stdout);
    assert_restored(t, UNIT_B, &dest);
    assert_eq!(data_reads(t, &h), reads, "each slice once");
    let at_end = reads_begun_at_each_decrypt_end(&events(&h), &reads);
    assert!(
        at_end[..at_end.len() - 1]
            .iter()
            .enumerate()
            .any(|(i, n)| *n == i + 1),
        "a slice that would not fit is not read ahead: {at_end:?} {:?}",
        events(&h)
    );
    // The work directory inside --to: room for the unit's files and two slices.
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let files: u64 = list_rows(&h, &kb, UNIT_B)
        .iter()
        .filter(|r| r.0 == "f")
        .map(|r| r.2)
        .sum();
    h.log_reads_and_decrypts("0.3");
    let dest = h.dest("out");
    let fault = faults::slice_disk(&dest, None, files + 2 * big + 1024);
    h.inject(&fault);
    let o = h.run(&["--restore", "--key", &kb, "--to", dest_str(&dest)]);
    h.assert_fired(&fault, "df sizes the slices' disk");
    assert!(
        !h.root.path().join("state/overfull").exists(),
        "the disk held more than it has room for: {}",
        o.all()
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_B, &dest);
    assert_eq!(data_reads(t, &h), reads, "each slice once");
    let at_end = reads_begun_at_each_decrypt_end(&events(&h), &reads);
    assert_eq!(
        at_end,
        (1..=reads.len()).collect::<Vec<_>>(),
        "no slice read ahead: {:?}",
        events(&h)
    );
}

// ---- #525: text compared as text, and no silent exit on a full pipe ----

/// Rows for units named `7`, `007`, `1.1` and `1.10` in every `units.tsv` of
/// the index (names equal as numbers, different as text), and in the
/// operator's a unit `twin` held under a tenant `7` and then a tenant `007`.
fn index_numeric_names(idx: &tapectl::volume::index::IndexFiles) {
    let mut files = vec![idx.operator_units.clone()];
    files.extend(idx.tenants.values().map(|t| t.units.clone()));
    for (i, p) in files.iter().enumerate() {
        heir::edit_tsv(p, |h, rows| {
            let c = |n: &str| h.iter().position(|x| x == n).unwrap();
            let tenant = h.iter().position(|x| x == "tenant");
            let mut row = |unit: &str, n: usize, ten: &str| {
                let mut r = vec![String::new(); h.len()];
                r[c("unit")] = unit.into();
                r[c("unit_uuid")] = format!("cccccccc-0000-4000-8000-{i:04}{n:08}");
                r[c("version")] = "1".into();
                r[c("num_slices")] = "1".into();
                r[c("first_slice")] = "1".into();
                r[c("last_slice")] = "1".into();
                r[c("version_bytes")] = "1000".into();
                r[c("volume")] = format!("OLD{n:02}");
                r[c("volume_uuid")] = format!("00000000-0000-4000-8000-0000000001{n:02}");
                r[c("state")] = "sealed".into();
                r[c("sealed_at")] = "2026-10-01T00:00:00Z".into();
                if let Some(t) = tenant {
                    r[t] = ten.into();
                }
                rows.push(r);
            };
            for (n, unit) in ["7", "007", "1.1", "1.10"].iter().enumerate() {
                row(unit, n, TENANT_A);
            }
            if i == 0 {
                row("twin", 10, "7");
                row("twin", 11, "007");
            }
        });
    }
}

fn numeric_index() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| indexed(index_numeric_names))
}

/// The `Unit ...` heads `--where` printed: the name, and the tenant when one
/// is named (`Unit NAME (tenant T):`).
fn where_heads(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| {
            l.strip_prefix("Unit ")?
                .strip_suffix(':')
                .map(str::to_string)
        })
        .collect()
}

/// #525: `--where 7` names unit 7 alone, never `007` (and `1.1` never
/// `1.10`), and one unit held under the tenants `7` and `007` is told under
/// two heads, under every awk: names are compared as text, never as numbers.
#[test]
fn where_compares_unit_and_tenant_names_as_text_under_every_awk() {
    let all = awks();
    assert!(!all.is_empty(), "no awk at all on this host");
    for (name, body) in all {
        let h = Heir::of(numeric_index());
        put_awk(&h, &body);
        let ka = key(&h, Who::TenantA);
        for unit in ["7", "007", "1.1", "1.10"] {
            let o = h.run(&["--where", unit, "--key", &ka]);
            assert_eq!(o.code, 0, "{name} {unit}: {}", o.all());
            assert_eq!(
                where_heads(&o.stdout),
                vec![format!("{unit} (tenant {TENANT_A})")],
                "{name} {unit}: {}",
                o.stdout
            );
        }
        let ke = key(&h, Who::Escrow);
        let o = h.run(&["--where", "twin", "--key", &ke]);
        assert_eq!(o.code, 0, "{name} twin: {}", o.all());
        assert_eq!(
            where_heads(&o.stdout),
            vec![
                "twin (tenant 7)".to_string(),
                "twin (tenant 007)".to_string()
            ],
            "{name} twin: {}",
            o.stdout
        );
    }
}

/// Two units on a tape that ends early: `links-unit`, with 240 hard links of
/// long names to one file, all past the tape's end, and `zulu-unit`, which
/// `--all` restores after it.
fn many_links() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.units = vec![
            ("zulu-unit".into(), TENANT_A, false),
            ("links-unit".into(), TENANT_A, true),
        ];
        shape.warning_in_slice = Some(1);
        shape.links = 240;
        Tape::build(&shape)
    })
}

/// #525: more hard-linked names whose first name lies in a slice not read
/// than a pipe holds the lines of. The restore says so (the first 20, and how
/// many more), prints the unit's id map and RESTORE INCOMPLETE, exits 1, and
/// `--all` goes on to the next unit: never a silent exit 141.
#[test]
fn many_hard_links_past_the_end_are_listed_and_the_restore_goes_on() {
    let t = many_links();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    let o = h.run(&restore_all(&ka, &dest));
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(o.stdout.contains("RESTORE INCOMPLETE"), "{all}");
    assert!(
        o.stdout.contains(
            "Hard-linked names whose first name is in a slice that was not read (restored by the repair once that tape has been read):"
        ),
        "{all}"
    );
    // links-unit's own hard link and the 240: the first 20, and the count of
    // the rest.
    let listed = o
        .stdout
        .lines()
        .filter(|l| l.contains(" -> first name ") && !l.contains("zulu-unit"))
        .count();
    assert_eq!(listed, 20, "{all}");
    assert!(
        o.stdout
            .lines()
            .any(|l| l == "  and 221 more, each on the damaged-file list"),
        "{all}"
    );
    assert_eq!(
        o.stdout
            .matches("Who the ids were (the stream carries owners by number")
            .count(),
        2,
        "the id map of each unit: {all}"
    );
    assert!(o.stdout.contains(">>> Unit zulu-unit "), "{all}");
    assert!(
        o.stdout
            .contains("zulu-unit-small.txt -> first name zulu-unit-hardlink.txt"),
        "zulu-unit was reached: {all}"
    );
}

// ---- #606 (the #551 read, R-3 and R-4): one escape for --find, no raw control byte printed ----

/// The paths `--find` printed for `unit`, as printed.
fn found_paths(out: &str, unit: &str) -> Vec<String> {
    out.lines()
        .filter(|l| l.starts_with(&format!("  {unit}  v")))
        .filter_map(|l| l.split_once(" bytes  ").map(|(_, p)| p.to_string()))
        .collect()
}

/// R-3: `--find` takes TEXT in the form `--list` prints a path (1.5's one
/// escape) and matches it against each path decoded the same way, under
/// every awk: `\xe9` is the byte, found in `caf\xe9.txt` and never in the
/// name that is the text `lit\\xe9.txt`; `\\xe9` is that text; `\t` is a TAB.
#[test]
fn find_takes_the_printed_form_of_a_path_under_every_awk() {
    let all = awks();
    assert!(!all.is_empty(), "no awk at all on this host");
    for (name, body) in all {
        let h = Heir::of(raw());
        put_awk(&h, &body);
        let kb = key(&h, Who::TenantB);
        let o = h.run(&["--find", "caf\\xe9", "--key", &kb]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert_eq!(
            found_paths(&o.stdout, UNIT_B),
            vec!["caf\\xe9.txt"],
            "{name}: {}",
            o.stdout
        );
        let o = h.run(&["--find", "\\xe9", "--key", &kb]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        let got = found_paths(&o.stdout, UNIT_B);
        assert!(got.contains(&"caf\\xe9.txt".to_string()), "{name}: {got:?}");
        assert!(
            !got.contains(&"lit\\\\xe9.txt".to_string()),
            "{name}: {got:?}"
        );
        let o = h.run(&["--find", "\\\\xe9", "--key", &kb]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert_eq!(
            found_paths(&o.stdout, UNIT_B),
            vec!["lit\\\\xe9.txt"],
            "{name}: {}",
            o.stdout
        );
        let o = h.run(&["--find", "lit\\xe9", "--key", &kb]);
        assert_eq!(o.code, 1, "{name}: the byte is not the text: {}", o.all());
        let o = h.run(&["--find", "tab\\tand", "--key", &kb]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert_eq!(
            found_paths(&o.stdout, UNIT_B),
            vec!["tab\\tand\\nnewline.txt"],
            "{name}: {}",
            o.stdout
        );
    }
}

fn control() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.control_names = true;
        Tape::build(&shape)
    })
}

/// R-4: a name holding ESC and BEL never reaches the terminal raw: `--list`
/// and `--find` print each such byte as `\xHH`, a message names it the same
/// way, and `--path` takes the listed form back and restores the file by its
/// bytes, under every awk.
#[test]
fn a_control_byte_in_a_name_is_printed_escaped_and_the_listed_form_restores_it() {
    let printed = "bad\\x1b]0;owned\\x07name.txt";
    let all = awks();
    assert!(!all.is_empty(), "no awk at all on this host");
    for (name, body) in all {
        let t = control();
        let h = Heir::of(t);
        put_awk(&h, &body);
        let kb = key(&h, Who::TenantB);
        let list = h.run(&["--list", "--key", &kb, "--unit", UNIT_B]);
        assert_eq!(list.code, 0, "{name}: {}", list.all());
        assert!(
            !list.all().contains(['\u{1b}', '\u{7}']),
            "{name}: a raw control byte"
        );
        assert!(
            list.stdout
                .lines()
                .any(|l| l.ends_with(&format!("  {printed}"))),
            "{name}: {}",
            list.stdout
        );
        let find = h.run(&["--find", "owned", "--key", &kb]);
        assert_eq!(find.code, 0, "{name}: {}", find.all());
        assert!(
            !find.all().contains(['\u{1b}', '\u{7}']),
            "{name}: a raw control byte"
        );
        assert_eq!(found_paths(&find.stdout, UNIT_B), vec![printed], "{name}");
        let dest = h.dest("one");
        let args = [
            "--restore",
            "--key",
            &kb,
            "--to",
            dest_str(&dest),
            "--unit",
            UNIT_B,
            "--path",
            printed,
        ];
        let o = h.run(&args);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert_eq!(
            std::fs::read(dest.join(heir::CONTROL_NAME)).unwrap(),
            unit_files(t, UNIT_B)
                .iter()
                .find(|(p, _)| p == heir::CONTROL_NAME)
                .unwrap()
                .1,
            "{name}"
        );
        // Again, without --overwrite: the refusal names it escaped.
        let o = h.run(&args);
        assert_eq!(o.code, 1, "{name}: {}", o.all());
        assert!(
            o.stderr.contains(&format!("{printed} is already in")),
            "{name}: {}",
            o.stderr
        );
        assert!(
            !o.all().contains(['\u{1b}', '\u{7}']),
            "{name}: a raw control byte"
        );
    }
}

// ---- #606 C-2: a file-table path that leaves --to is refused before anything is written ----

/// Add to unit A's file table a copy of its first row of `kind` with the path
/// (or, for `h`, the hard link's target) `bad`.
fn craft_row(table: &Path, kind: &str, bad: &str) {
    let text = std::fs::read_to_string(table).unwrap();
    if !text.contains(&format!("{UNIT_A}-small.txt")) {
        return;
    }
    let row = text
        .lines()
        .find(|l| l.starts_with(&format!("{kind}\t")))
        .unwrap_or_else(|| panic!("no {kind} row"));
    let mut f: Vec<String> = row.split('\t').map(str::to_string).collect();
    if kind == "h" {
        f[7] = bad.to_string();
    } else {
        f[6] = bad.to_string();
    }
    let mut out = text.clone();
    out.push_str(&f.join("\t"));
    out.push('\n');
    std::fs::write(table, out).unwrap();
}

/// An edit of a staging's file table (`Shape::table_edit`).
type TableEdit = fn(&Path);

fn t_abs(p: &Path) {
    craft_row(p, "f", "/abs-sentinel.txt")
}
fn t_dotdot(p: &Path) {
    craft_row(p, "f", "../../sentinel.txt")
}
fn t_dotdot_x(p: &Path) {
    craft_row(p, "f", "\\x2e\\x2e/\\x2e\\x2e/sentinel.txt")
}
fn t_slash_x(p: &Path) {
    craft_row(p, "f", "inner\\x2fslash.txt")
}
fn t_round(p: &Path) {
    craft_row(p, "f", "caf\\x41.txt")
}
fn t_link(p: &Path) {
    craft_row(p, "h", "../../sentinel.txt")
}

/// #606 C-2: a file-table row whose path, or hard link's target, begins with
/// `/`, holds a `..` component (plainly or as `\x2e\x2e`), holds a `/` written
/// `\x2f`, or is not written as 1.5 writes a path, makes the unit's table
/// refused by name before anything is removed, made or linked: nothing of
/// that unit is written under `--to`, nothing beside `--to` or above it is
/// made or removed, and `--all` goes on to the next unit.
#[test]
fn a_table_path_that_leaves_to_is_refused_and_nothing_outside_to_is_touched() {
    let cases: [(TableEdit, &str); 6] = [
        (t_abs, "it begins with /"),
        (t_dotdot, "it has a .. component"),
        (t_dotdot_x, "it has a .. component"),
        (t_slash_x, "a / in it is written \\x2f"),
        (t_round, "it is not written as a path is written"),
        (t_link, "its hard link's target: it has a .. component"),
    ];
    for (edit, why) in cases {
        let mut shape = Shape::two();
        shape.table_edit = Some(edit);
        let t = Tape::build(&shape);
        let h = Heir::of(&t);
        let ke = key(&h, Who::Escrow);
        let up = h.dest("up");
        let boxed = up.join("box");
        std::fs::create_dir_all(&boxed).unwrap();
        std::fs::write(up.join("sentinel.txt"), b"keep up").unwrap();
        std::fs::write(boxed.join("sentinel.txt"), b"keep box").unwrap();
        let to = boxed.join("to");
        let listing = |d: &Path| {
            let mut v: Vec<String> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        let o = h.run(&restore_all(&ke, &to));
        let all = o.all();
        assert_eq!(o.code, 1, "{why}: {all}");
        assert!(
            o.stderr.contains(&format!(
                "the file table of unit {UNIT_A} holds a path this script will not write"
            )) && o.stderr.contains(why),
            "{why}: {}",
            o.stderr
        );
        assert!(
            o.stdout.contains(&format!(
                "RESTORE INCOMPLETE: the file table of unit(s) {UNIT_A} holds a path"
            )),
            "{why}: {all}"
        );
        assert!(
            !to.join(UNIT_A).exists(),
            "{why}: nothing of unit A under --to"
        );
        assert_restored(&t, UNIT_B, &to.join(UNIT_B));
        assert_eq!(listing(&boxed), ["sentinel.txt", "to"], "{why}");
        assert_eq!(listing(&up), ["box", "sentinel.txt"], "{why}");
        assert_eq!(
            std::fs::read(boxed.join("sentinel.txt")).unwrap(),
            b"keep box"
        );
        assert_eq!(std::fs::read(up.join("sentinel.txt")).unwrap(), b"keep up");
        assert!(!Path::new("/abs-sentinel.txt").exists());
    }
}

// ---- #611 D-1: a raw NUL byte in a file-table path ----

fn t_nul_path(p: &Path) {
    craft_row(p, "f", "..\0/..\0/sentinel.txt")
}
fn t_nul_link(p: &Path) {
    craft_row(p, "h", "..\0/..\0/sentinel.txt")
}
fn t_nul_lead(p: &Path) {
    craft_row(p, "f", "\0/abs-sentinel.txt")
}

/// #611 D-1 (ADR-0012 item 313): a file-table row whose path, or hard link's
/// target, holds a raw NUL byte is refused before anything is removed, made or
/// linked, under every awk: bash drops the NUL from a path it is given
/// (`..<NUL>/x` would be `../x`), so the row is refused by what each awk sees.
/// gawk and mawk see the NUL (shown `\x00`); BusyBox awk ends the row at it,
/// and the row it sees has not the eight fields of §1.6. Nothing of the unit
/// is written, nothing beside or above `--to` is touched, `--all` goes on.
#[test]
fn a_table_path_with_a_nul_byte_is_refused_under_every_awk() {
    // The case, and the path as gawk and mawk show it (a hard link's target is
    // not shown: the row's path is).
    let cases: [(TableEdit, &str, Option<&str>); 3] = [
        (t_nul_path, "path", Some("..\\x00/..\\x00/sentinel.txt")),
        (t_nul_link, "target", None),
        (t_nul_lead, "leading", Some("\\x00/abs-sentinel.txt")),
    ];
    let listing = |d: &Path| {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let mut ran = 0;
    for (edit, shown, printed) in cases {
        let mut shape = Shape::two();
        shape.table_edit = Some(edit);
        let t = Tape::build(&shape);
        for (name, body) in awks() {
            let h = Heir::of(&t);
            put_awk(&h, &body);
            let ke = key(&h, Who::Escrow);
            let up = h.dest("up");
            let boxed = up.join("box");
            std::fs::create_dir_all(&boxed).unwrap();
            std::fs::write(up.join("sentinel.txt"), b"keep up").unwrap();
            std::fs::write(boxed.join("sentinel.txt"), b"keep box").unwrap();
            let to = boxed.join("to");
            let o = h.run(&restore_all(&ke, &to));
            let all = o.all();
            assert_eq!(o.code, 1, "{name} {shown}: {all}");
            assert!(
                o.stderr.contains(&format!(
                    "the file table of unit {UNIT_A} holds a path this script will not write"
                )),
                "{name} {shown}: {}",
                o.stderr
            );
            if name == "busybox awk" {
                // The row it sees ends at the NUL: short of fields, or, with
                // the NUL in the last field, a target of `..`.
                assert!(
                    o.stderr.contains("fields, not eight")
                        || o.stderr.contains("target: it has a .. component"),
                    "{name} {shown}: {}",
                    o.stderr
                );
            } else {
                assert!(
                    o.stderr.contains("its row holds a NUL byte"),
                    "{name} {shown}: {}",
                    o.stderr
                );
                if let Some(p) = printed {
                    assert!(o.stderr.contains(p), "{name} {shown}: {}", o.stderr);
                }
            }
            assert!(
                !all.contains("null byte"),
                "{name} {shown}: bash saw it: {all}"
            );
            assert!(
                o.stdout.contains(&format!(
                    "RESTORE INCOMPLETE: the file table of unit(s) {UNIT_A} holds a path"
                )),
                "{name} {shown}: {all}"
            );
            assert!(
                !to.join(UNIT_A).exists(),
                "{name} {shown}: nothing of unit A"
            );
            assert_restored(&t, UNIT_B, &to.join(UNIT_B));
            assert_eq!(listing(&boxed), ["sentinel.txt", "to"], "{name} {shown}");
            assert_eq!(listing(&up), ["box", "sentinel.txt"], "{name} {shown}");
            assert_eq!(
                std::fs::read(boxed.join("sentinel.txt")).unwrap(),
                b"keep box"
            );
            assert_eq!(std::fs::read(up.join("sentinel.txt")).unwrap(), b"keep up");
            assert!(!Path::new("/abs-sentinel.txt").exists());
            ran += 1;
        }
    }
    assert!(ran >= 3, "at least one awk ran each case");
}

// ---- #611 G1: an empty field in a file-table row ----

/// Unit B's long member's row with its size field empty and a field 8 that
/// leaves `--to` (the second reader's G1): awk reads the two TABs as an empty
/// field, bash's `IFS=$'\t' read` as one separator, which made field 8 the
/// path `load_members` held.
fn t_empty_size(p: &Path) {
    let large = format!("{UNIT_B}-large.bin");
    let text = std::fs::read_to_string(p).unwrap();
    if !text.contains(&large) {
        return;
    }
    let mut out = String::new();
    for l in text.lines() {
        let mut f: Vec<&str> = l.split('\t').collect();
        if f.len() == 8 && f[6] == large {
            f[4] = "";
            f[7] = "../../victim";
        }
        out.push_str(&f.join("\t"));
        out.push('\n');
    }
    std::fs::write(p, out).unwrap();
}

/// #611 G1 (ADR-0012 item 313): a file-table row with an empty field among
/// the first seven is refused at the table check, under every awk, before a
/// path restore touches anything: the long member's row with its size empty
/// and `../../victim` as field 8, restored by `--path` with a later slice of
/// its run bad, leaves the file beside `--to`'s parent where it was (the
/// broken run's partial file was removed by the path bash read, field 8).
#[test]
fn a_table_row_with_an_empty_field_is_refused_before_a_path_restore_touches_anything() {
    let mut shape = Shape::two();
    shape.table_edit = Some(t_empty_size);
    let t = Tape::build(&shape);
    assert_eq!(t.slice_positions(), two().slice_positions());
    let large = format!("{UNIT_B}-large.bin");
    let listing = |d: &Path| {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let mut ran = 0;
    for (name, body) in awks() {
        let h = Heir::of(&t);
        put_awk(&h, &body);
        let kb = key(&h, Who::TenantB);
        // The slice after the one the long member begins in: its run breaks there.
        let o = h.run(&["--list", "--key", &kb, "--unit", UNIT_B]);
        let first: usize = o
            .stdout
            .lines()
            .find(|l| l.contains(&large))
            .map(|l| l.split_whitespace().nth(1).unwrap().parse().unwrap())
            .unwrap_or_else(|| panic!("{name}: {}", o.all()));
        h.flip(slice_pos(&t, UNIT_B, first + 1), 4000);
        let up = h.dest("up");
        let boxed = up.join("box");
        std::fs::create_dir_all(&boxed).unwrap();
        std::fs::write(up.join("victim"), b"keep up").unwrap();
        let to = boxed.join("to");
        let o = h.run(&[
            "--restore",
            "--key",
            &kb,
            "--to",
            dest_str(&to),
            "--unit",
            UNIT_B,
            "--path",
            &large,
        ]);
        let all = o.all();
        assert_eq!(listing(&up), ["box", "victim"], "{name}: {all}");
        assert_eq!(std::fs::read(up.join("victim")).unwrap(), b"keep up");
        assert_eq!(o.code, 1, "{name}: {all}");
        assert!(
            o.stderr.contains(&format!(
                "the file table of unit {UNIT_B} holds a path this script will not write: {large} (its row's field 5 is empty)"
            )),
            "{name}: {}",
            o.stderr
        );
        assert_eq!(listing(&boxed), ["to"], "{name}");
        assert_eq!(listing(&to), Vec::<String>::new(), "{name}");
        ran += 1;
    }
    assert!(ran > 0, "at least one awk ran");
}

/// The recorded tape's file tables (`tests/fixtures/recorded-2.0.0`), as the
/// script reads them out of its envelopes: a `--list` of each tenant's units
/// with an `awk` that keeps a copy of every table it is given.
fn recorded_tables(dir: &Path) -> Vec<std::path::PathBuf> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recorded-2.0.0");
    let expected: toml::Value =
        toml::from_str(&std::fs::read_to_string(fixture.join("EXPECTED.toml")).unwrap()).unwrap();
    let label = expected["tape"]["label"].as_str().unwrap().to_string();
    let mut files = Vec::new();
    while let Ok(b) = std::fs::read(fixture.join(format!("file-{:03}", files.len()))) {
        files.push(b);
    }
    let keys: Vec<(&'static str, std::path::PathBuf)> = ["tenant-alpha", "tenant-bravo"]
        .into_iter()
        .map(|n| (n, fixture.join("keys").join(format!("{n}.key"))))
        .collect();
    let key_refs: Vec<(&'static str, &Path)> =
        keys.iter().map(|(n, p)| (*n, p.as_path())).collect();
    let h = Heir::recorded(
        &files,
        tapectl::volume::heir::RESTORE_SH.as_bytes(),
        &label,
        &key_refs,
    );
    let real = heir::host_tool("awk").expect("awk");
    let kept = dir.join("tables");
    std::fs::create_dir_all(&kept).unwrap();
    h.put_tool(
        "awk",
        &format!(
            "#!/bin/bash\n\
             for a; do\n\
               case $a in\n\
               *.ids.tsv) ;;\n\
               */tables/*.tsv) cp \"$a\" {k}/ ;;\n\
               esac\n\
             done\n\
             exec \"{r}\" \"$@\"\n",
            k = kept.display(),
            r = real.display()
        ),
    );
    for who in ["tenant-alpha", "tenant-bravo"] {
        let k = h.keys[who].to_string_lossy().into_owned();
        let o = h.run(&["--list", "--key", &k]);
        assert_eq!(o.code, 0, "{who}: {}", o.all());
    }
    let mut out: Vec<std::path::PathBuf> = std::fs::read_dir(&kept)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    out.sort();
    out
}

/// #611 G1 (ADR-0012 item 313): the table check (`AWK_TABLE_PATHS`) under
/// every awk refuses a row with an empty field at each of positions 1 to 7,
/// by name (tapectl writes a letter, four numbers, a hash or `-`, and a path,
/// the root `.`: `filetable::write`), and holds field 8 to the path rule
/// whenever it is not empty, whatever the row's kind (tapectl's reader,
/// `filetable::Reader`'s `row`, does). The recorded tape's tables, whose
/// rows are of every kind, still pass.
#[test]
fn the_table_check_refuses_an_empty_field_and_any_field_8_that_leaves_to() {
    let dir = tempfile::tempdir().unwrap();
    let parts = script_parts(&["AWK_INDEX_COMMON", "AWK_TABLE_PATHS"]);
    let sha = "a".repeat(64);
    let sound = [
        "d\t1\t0\t512\t0\t-\t.\t".to_string(),
        format!("f\t1\t512\t2048\t1000\t{sha}\tsafe.txt\t"),
        format!("h\t1\t2048\t2560\t1000\t{sha}\tlink.txt\tsafe.txt"),
    ];
    // (rows, what the check prints: words TAB path, or nothing).
    let mut cases: Vec<(Vec<String>, String)> = Vec::new();
    for i in 0..7 {
        let mut f: Vec<String> = sound[1].split('\t').map(str::to_string).collect();
        f[i] = String::new();
        let shown = if i == 6 { "" } else { "safe.txt" };
        cases.push((
            vec![sound[0].clone(), f.join("\t")],
            format!("its row's field {} is empty\t{shown}", i + 1),
        ));
    }
    // The reader's row, and a row that is not `h` with a field 8 that leaves.
    cases.push((
        vec![
            sound[0].clone(),
            format!("f\t1\t512\t2600\t\t{sha}\tsafe.txt\t../../victim"),
        ],
        "its row's field 5 is empty\tsafe.txt".to_string(),
    ));
    cases.push((
        vec![
            sound[0].clone(),
            format!("f\t1\t512\t2048\t1000\t{sha}\tsafe.txt\t../x"),
        ],
        "its link target: it has a .. component\t../x".to_string(),
    ));
    cases.push((
        vec![sound[0].clone(), format!("d\t1\t512\t1024\t0\t-\tdir\t/x")],
        "its link target: it begins with /\t/x".to_string(),
    ));
    // The positive controls: the sound rows, and a hard link's target that leaves.
    cases.push((sound.to_vec(), String::new()));
    cases.push((
        vec![
            sound[0].clone(),
            format!("h\t1\t512\t1024\t1000\t{sha}\tl\t../x"),
        ],
        "its hard link's target: it has a .. component\t../x".to_string(),
    ));
    let mut tables: Vec<(std::path::PathBuf, String)> = Vec::new();
    for (n, (rows, want)) in cases.iter().enumerate() {
        let p = dir.path().join(format!("case-{n}.tsv"));
        std::fs::write(
            &p,
            format!(
                "#tapectl-file-table 1\n#stream_bytes 4096\n{}\n",
                rows.join("\n")
            ),
        )
        .unwrap();
        tables.push((p, want.clone()));
    }
    let recorded = recorded_tables(dir.path());
    assert!(recorded.len() >= 3, "{recorded:?}");
    let mut kinds = std::collections::BTreeSet::new();
    for p in &recorded {
        for l in std::fs::read_to_string(p).unwrap().lines() {
            if !l.starts_with('#') {
                kinds.insert(l.split('\t').next().unwrap().to_string());
            }
        }
        tables.push((p.clone(), String::new()));
    }
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        ["d", "f", "h", "l"],
        "the recorded tables hold every kind of row a tree gives"
    );
    let mut ran = 0;
    for (name, body) in awks() {
        let bin = dir.path().join(format!("bin-{ran}"));
        std::fs::create_dir_all(&bin).unwrap();
        let awk = bin.join("awk");
        std::fs::write(&awk, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&awk, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        for (p, want) in &tables {
            let o = std::process::Command::new("bash")
                .arg("-c")
                .arg(format!(
                    "{parts}\nawk -F'\\t' \"$AWK_INDEX_COMMON $AWK_TABLE_PATHS\" {}\n",
                    shell_quote(&p.to_string_lossy())
                ))
                .env("LC_ALL", "C")
                .env(
                    "PATH",
                    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
                )
                .output()
                .unwrap();
            assert!(o.status.success(), "{name} {}", p.display());
            assert_eq!(
                String::from_utf8_lossy(&o.stdout).trim_end_matches('\n'),
                want,
                "{name} {}",
                p.display()
            );
        }
        ran += 1;
    }
    assert!(ran > 0, "at least one awk ran");
}

// ---- #611 S-1: a unit's name joined to --to ----

fn u_outside(u: &mut tapectl::volume::build::BuildUnit) {
    if u.unit_name == UNIT_A {
        u.unit_name = "../outside/planted".to_string();
    }
}
fn u_inner(u: &mut tapectl::volume::build::BuildUnit) {
    if u.unit_name == UNIT_A {
        u.unit_name = "inner/../../outside".to_string();
    }
}

/// #611 S-1 (ADR-0012 item 313): a restore of several units makes each one's
/// directory of its name under `--to`, so a manifest whose unit name is not one
/// tapectl gives a unit (here one with a `..` component, as only a crafted
/// envelope has) has that unit refused by name before any directory is looked
/// at or made: nothing of it is written, nothing beside `--to` is made, the
/// other unit is restored, and the run ends RESTORE INCOMPLETE. The same unit
/// restored alone goes into `--to` itself, where its name is no path.
#[test]
fn a_unit_name_that_is_not_a_unit_name_is_refused_before_its_directory_is_made() {
    type UnitEdit = fn(&mut tapectl::volume::build::BuildUnit);
    let cases: [(UnitEdit, &str); 2] = [
        (u_outside, "../outside/planted"),
        (u_inner, "inner/../../outside"),
    ];
    for (edit, bad) in cases {
        let mut shape = Shape::two();
        shape.unit_edit = Some(edit);
        let t = Tape::build(&shape);
        let h = Heir::of(&t);
        let ke = key(&h, Who::Escrow);
        let boxed = h.dest("box");
        let to = boxed.join("to");
        let o = h.run(&restore_all(&ke, &to));
        let all = o.all();
        assert_eq!(o.code, 1, "{bad}: {all}");
        assert!(
            o.stderr.contains(&format!(
                "WARNING: unit {bad} is not restored: a restore of several units makes"
            )) && o
                .stderr
                .contains("(a component of it begins with a dot or a dash)"),
            "{bad}: {}",
            o.stderr
        );
        assert!(
            o.stdout.contains(&format!(
                "RESTORE INCOMPLETE: unit(s) {bad} have a name that is not one tapectl gives a unit"
            )),
            "{bad}: {all}"
        );
        assert!(!o.stdout.contains("RESTORE COMPLETE"), "{bad}: {all}");
        let mut beside: Vec<String> = std::fs::read_dir(&boxed)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        beside.sort();
        assert_eq!(beside, ["to"], "{bad}: nothing made beside --to: {all}");
        let mut under: Vec<String> = std::fs::read_dir(&to)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        under.sort();
        assert_eq!(under, [UNIT_B], "{bad}: {all}");
        assert_restored(&t, UNIT_B, &to.join(UNIT_B));
        // Alone, the unit goes into --to itself: its name is no path there.
        let alone = h.dest("alone");
        let o = h.run(&[
            "--restore",
            "--key",
            &ke,
            "--unit",
            bad,
            "--to",
            dest_str(&alone),
        ]);
        assert_eq!(o.code, 0, "{bad}: {}", o.all());
        assert_restored(&t, UNIT_A, &alone);
    }
}

/// The script's rule for a unit name (`unit_name_refused`) is tapectl's own
/// (`naming::validate_unit_name`), name for name, on names each rule of it
/// takes or refuses, run by bash under `LC_ALL=C` as the script runs.
#[test]
fn the_scripts_unit_name_rule_is_the_one_tapectl_names_a_unit_by() {
    let text = tapectl::volume::heir::RESTORE_SH;
    let start = text.find("\nunit_name_refused() {").expect("the function") + 1;
    let end = text[start..].find("\n}\n").unwrap() + start + 3;
    let func = &text[start..end];
    let long = |n: usize| "a".repeat(n);
    let names: Vec<String> = vec![
        "photos".into(),
        "tv/breaking-bad/s01".into(),
        "media/movies/2019/the_film.4k".into(),
        "7".into(),
        "a.b-c_d".into(),
        "x-".into(),
        "x.".into(),
        "".into(),
        "/leading".into(),
        "trailing/".into(),
        "dou//ble".into(),
        ".".into(),
        "..".into(),
        "../x".into(),
        "a/../b".into(),
        "a/./b".into(),
        ".hidden".into(),
        "a/.hidden".into(),
        "-dash".into(),
        "a/-dash".into(),
        "has space".into(),
        "back\\slash".into(),
        "tab\there".into(),
        "new\nline".into(),
        "esc\u{1b}[0m".into(),
        "caf\u{e9}".into(),
        "pipe|x".into(),
        "star*".into(),
        long(64),
        long(65),
        format!("{}/{}/{}/{}", long(50), long(50), long(50), long(47)),
        format!("{}/{}/{}/{}", long(50), long(50), long(50), long(48)),
    ];
    let mut script = format!("export LC_ALL=C\n{func}\n");
    for n in &names {
        script.push_str(&format!(
            "if unit_name_refused {}; then echo refused; else echo taken; fi\n",
            shell_quote(n)
        ));
    }
    let o = std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let got: Vec<String> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(got.len(), names.len());
    for (n, g) in names.iter().zip(&got) {
        let want = if tapectl::naming::validate_unit_name(n).is_ok() {
            "taken"
        } else {
            "refused"
        };
        assert_eq!(g, want, "{n:?}");
    }
    assert!(got.iter().any(|g| g == "taken") && got.iter().any(|g| g == "refused"));
}

/// `s` as one word of a bash command line.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ---- #611 D-3: the cleanup's scrub needs no room in the work directory ----

/// The awk programs (`NAME='...'`) and shell functions (`name() {`) of the
/// script, by name, as one text bash can source.
fn script_parts(names: &[&str]) -> String {
    let text = tapectl::volume::heir::RESTORE_SH;
    let mut out = String::new();
    for name in names {
        let start = text
            .find(&format!("\n{name}='\n"))
            .or_else(|| text.find(&format!("\n{name}() {{")))
            .unwrap_or_else(|| panic!("no {name} in the script"))
            + 1;
        let first = &text[start..start + text[start..].find('\n').unwrap()];
        let end = if text[start..].starts_with(&format!("{name}='")) {
            text[start..].find("\n'\n").unwrap() + start + 3
        } else if first.ends_with(" }") {
            // A function on one line.
            start + first.len() + 1
        } else {
            text[start..].find("\n}\n").unwrap() + start + 3
        };
        out.push_str(&text[start..end]);
    }
    out
}

/// #611 D-3 (ADR-0012 item 313): the scrub of a partial member (`scrub_inflight`,
/// the cleanup's) and the removal of a broken run's partial file
/// (`remove_partial`) read their rows from no here-document: bash writes one
/// of more than 64 KiB to a file in TMPDIR, which is the work directory, and a
/// work directory that cannot take a file (here: `ulimit -f`, the error a
/// full disk gives too) skipped the scrub silently. With 4,000 rows (more than
/// a pipe holds), each removes the two files cut short, and each with 10 rows
/// (the positive control: no temporary file either way).
#[test]
fn the_scrub_of_a_partial_member_needs_no_room_in_the_work_directory() {
    let parts = script_parts(&[
        "AWK_UNESC",
        "unesc",
        "sha_of_file",
        "scrub_inflight",
        "remove_partial",
    ]);
    for rows in [4000usize, 10] {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(dest.join("photos")).unwrap();
        let mut table = String::from("#tapectl-file-table 1\n#stream_bytes 99999999\n");
        let zero = "0".repeat(64);
        for i in 1..=rows {
            table.push_str(&format!(
                "f\t1\t{}\t{}\t100\t{zero}\tphotos/IMG_{i:06}.jpg\t\n",
                i * 1024,
                i * 1024 + 1024
            ));
        }
        std::fs::write(work.join("table.tsv"), &table).unwrap();
        std::fs::write(work.join("slices.off"), "1\t0\t99999999\n").unwrap();
        let cut = |n: usize| dest.join(format!("photos/IMG_{n:06}.jpg"));
        let script = format!(
            "set -euo pipefail\nexport LC_ALL=C\n{parts}\n\
             WORK={w}; export TMPDIR=$WORK; INFLIGHT_DEST={d}; INFLIGHT_TABLE=$WORK/table.tsv; FEEDING=1; SENT_K=([1]=1)\n\
             cut() {{ echo 'cut short' >{d}/photos/IMG_000007.jpg; echo 'cut short' >{d}/photos/IMG_000008.jpg; }}\n\
             cut\n\
             ( trap '' XFSZ; ulimit -f 1; scrub_inflight || echo 'scrub failed' )\n\
             [ ! -e {d}/photos/IMG_000007.jpg ] && [ ! -e {d}/photos/IMG_000008.jpg ] || echo 'scrub left them'\n\
             cut\n\
             ( trap '' XFSZ; ulimit -f 1; remove_partial \"$WORK/table.tsv\" 1 {d} ) || echo 'remove_partial failed'\n\
             [ ! -e {d}/photos/IMG_000007.jpg ] && [ ! -e {d}/photos/IMG_000008.jpg ] || echo 'remove_partial left them'\n\
             # The positive control: a here-document of this size cannot be made here.\n\
             ( trap '' XFSZ; ulimit -f 1; cat <<EOF >/dev/null\n$(cat \"$WORK/table.tsv\")\nEOF\n ) 2>/dev/null && echo 'here-document made' || echo 'here-document refused'\n",
            w = work.display(),
            d = dest.display()
        );
        let o = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{rows}: {out}\n{err}");
        assert!(!cut(7).exists() && !cut(8).exists(), "{rows}: {out}\n{err}");
        let control = if rows > 1000 {
            "here-document refused"
        } else {
            "here-document made"
        };
        assert_eq!(out.trim(), control, "{rows}: {err}");
    }
}

// ---- #611 D-4: a write error on the plain cut ----

/// #611 D-4 (ADR-0012 item 313): when the work directory refuses the plain
/// cut for a reason that is not "full" (here EFBIG: a stand-in `tee` writes
/// 100 bytes of `slice.plain`, passes every byte on, says "File too large" and
/// ends 1, as GNU tee does), age ends 0 and the slice's length is wrong: the
/// verdict says what tee said and names the work directory, never the slice,
/// and the run ends there, as for a full one. The tape was right.
#[test]
fn a_write_error_on_the_plain_cut_names_the_work_directory_and_not_the_slice() {
    let t = two();
    let h = Heir::of(t);
    let fault = faults::plain_cut_too_large();
    h.inject(&fault);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest_str(&dest),
    ]);
    h.assert_fired(&fault, "the plain cut is refused as too large");
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(
        o.stderr
            .contains("FATAL: writing slice 1 into the work directory failed: tee: ")
            && o.stderr.contains("slice.plain: File too large"),
        "{}",
        o.stderr
    );
    assert!(
        o.stderr.contains("The work directory ")
            && o.stderr.contains("Nothing on the tape is wrong"),
        "{}",
        o.stderr
    );
    assert!(
        !all.contains("its decoded length is"),
        "the slice is blamed: {all}"
    );
    assert!(!all.contains("RESTORE INCOMPLETE"), "{all}");
}

// ---- #611 D-5: no path goes through awk -v ----

/// #611 D-5 (ADR-0012 item 313): a `--to` or `--work` with a backslash in its
/// name is a directory like another, under every awk: no awk is given a path
/// through `-v`, which reads its backslashes (gawk and BusyBox awk then could
/// not open `my\data`'s files and the run ended early). A unit whose slices
/// are not all on the tape (`report_absent`'s list of hard links), a path
/// restore (`resolve_paths`' three files) and a whole restore with `--work`.
#[test]
fn a_backslash_in_to_or_work_is_a_directory_like_another_under_every_awk() {
    let mut ran = 0;
    for (name, body) in awks() {
        // The short tape: the big unit has only its first slice here.
        let h = Heir::of(short());
        put_awk(&h, &body);
        let to = h.root.path().join("my\\data").join("short");
        let o = h.run(&[
            "--restore",
            "--key",
            &key(&h, Who::TenantB),
            "--to",
            dest_str(&to),
        ]);
        let all = o.all();
        assert_eq!(o.code, 1, "{name}: {all}");
        assert!(
            o.stdout.contains("NOT ON THIS CARTRIDGE: slices "),
            "{name}: {all}"
        );
        assert!(o.stdout.contains("RESTORE INCOMPLETE: "), "{name}: {all}");
        assert!(
            to.join(".tapectl-damaged-files.txt").is_file(),
            "{name}: {all}"
        );
        // A path restore.
        let h = Heir::of(two());
        put_awk(&h, &body);
        let ka = key(&h, Who::TenantA);
        let one = h.root.path().join("my\\data").join("one");
        let deep = format!("inner/{UNIT_A}-deep.dat");
        let o = h.run(&[
            "--restore",
            "--key",
            &ka,
            "--to",
            dest_str(&one),
            "--unit",
            UNIT_A,
            "--path",
            &deep,
        ]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert!(one.join(&deep).is_file(), "{name}");
        // A whole restore, its work directory under --work.
        let whole = h.dest("whole");
        let work = h.root.path().join("w\\ork");
        let o = h.run(&[
            "--restore",
            "--key",
            &ka,
            "--to",
            dest_str(&whole),
            "--work",
            dest_str(&work),
        ]);
        assert_eq!(o.code, 0, "{name}: {}", o.all());
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{name}: {}", o.all());
        assert_restored(two(), UNIT_A, &whole);
        ran += 1;
    }
    assert!(ran > 0, "at least one awk ran");
}

// ---- #611 C-4: the final check split across the machine's cores ----

/// A tree of 40 files and its file table, for the check by itself: a file
/// whose name holds a backslash (hashed alone, the slow path), three files
/// damaged and one missing. Every 7th file from the first is 100 times its
/// text, the others 1 to 3 times: dealt by size, the rows go to the pieces
/// neither in runs nor in turn, and the three damaged ones (rows 1, 20 and
/// 40) to three different pieces of four.
fn check_tree(root: &Path) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let dest = root.join("dest");
    std::fs::create_dir_all(dest.join("sub dir")).unwrap();
    let mut table = String::from("#tapectl-file-table 1\n#stream_bytes 1\n");
    for i in 1..=40 {
        let (on_disk, escaped) = match i {
            15 => (
                "back\\slash.txt".to_string(),
                "back\\\\slash.txt".to_string(),
            ),
            22 => (
                "sub dir/caf\u{e9} 22.txt".to_string(),
                "sub dir/caf\u{e9} 22.txt".to_string(),
            ),
            _ => (format!("f{i:02}.txt"), format!("f{i:02}.txt")),
        };
        let times = if i % 7 == 1 { 100 } else { i % 3 + 1 };
        let bytes = format!("content {i}\n").repeat(times);
        std::fs::write(dest.join(&on_disk), &bytes).unwrap();
        let sum: String = Sha256::digest(bytes.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        table.push_str(&format!(
            "f\t1\t0\t1\t{}\t{sum}\t{escaped}\t\n",
            bytes.len()
        ));
    }
    for (n, damage) in [(1, true), (20, true), (40, true), (25, false), (15, true)] {
        let p = if n == 15 {
            dest.join("back\\slash.txt")
        } else {
            dest.join(format!("f{n:02}.txt"))
        };
        if damage {
            std::fs::write(&p, b"damaged\n").unwrap();
        } else {
            std::fs::remove_file(&p).unwrap();
        }
    }
    let t = root.join("table.tsv");
    std::fs::write(&t, table).unwrap();
    t
}

/// Run `file_check`, cut from the script, on `table` and `<root>/dest` with
/// an `nproc` that answers `pieces`, and `path`, first on the PATH; the work
/// directory is `<root>/<work>`. Returns what it printed.
fn run_file_check(root: &Path, table: &Path, pieces: usize, work: &str, path: &Path) -> String {
    let o = file_check_run(root, table, pieces, work, path, "");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// `run_file_check`'s run, with the shell text `pre` run just before
/// `file_check` (a limit, a stand-in function), and whatever its end.
fn file_check_run(
    root: &Path,
    table: &Path,
    pieces: usize,
    work: &str,
    path: &Path,
    pre: &str,
) -> std::process::Output {
    let parts = script_parts(&[
        "is_uint",
        "tape_uint",
        "die_io",
        "AWK_UNESC",
        "unesc",
        "sha_of_file",
        "check_pieces",
        "check_job",
        "check_split",
        "file_check",
    ]);
    let w = root.join(work);
    std::fs::create_dir_all(&w).unwrap();
    let cores = root.join(format!("nproc-{work}"));
    std::fs::create_dir_all(&cores).unwrap();
    let nproc = cores.join("nproc");
    std::fs::write(&nproc, format!("#!/bin/sh\necho {pieces}\n")).unwrap();
    std::fs::set_permissions(&nproc, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let script = format!(
        "set -euo pipefail\nexport LC_ALL=C\n{parts}\nWORK={w}\nAHEAD_PID=\"\"\n{pre}\n\
         file_check {t} {d} {w}/failed\necho \"rows=$CHECK_ROWS failed=$CHECK_FAILED\"\n",
        w = w.display(),
        t = table.display(),
        d = root.join("dest").display()
    );
    std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .env(
            "PATH",
            format!(
                "{}:{}:{}",
                cores.display(),
                path.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .unwrap()
}

/// The fast rows of `table` (a path with no backslash), in order: the path
/// as `sha256sum -c` is given it and the table's size field.
fn fast_rows(table: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(table)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .filter(|f| !f[6].contains('\\'))
        .map(|f| (format!("./{}", f[6]), f[4].to_string()))
        .collect()
}

/// The split's rule, as the script is to deal (C-4b): each row to the piece
/// with the fewest bytes so far, its size (0 unless all digits) plus 1, a
/// tie to the lowest. The piece (from 1) of each row.
fn dealt_by_rule(sizes: &[String], n: usize) -> Vec<usize> {
    let mut load = vec![0f64; n];
    sizes
        .iter()
        .map(|s| {
            let size = if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                s.parse::<f64>().unwrap()
            } else {
                0.0
            };
            let mut p = 0;
            for i in 1..n {
                if load[i] < load[p] {
                    p = i;
                }
            }
            load[p] += size + 1.0;
            p + 1
        })
        .collect()
}

/// A bin directory with a `sha256sum` that keeps a copy of each list it
/// checks in `<bin>/lists` (the pieces, as the job gave them) and, for the
/// list `check.fast.<cut>`, prints its last line no more; `awk` as `awk_body`.
fn recording_bin(
    root: &Path,
    name: &str,
    awk_body: &str,
    cut: Option<usize>,
) -> std::path::PathBuf {
    let real = heir::host_tool("sha256sum").expect("sha256sum");
    let bin = root.join(name);
    let lists = bin.join("lists");
    std::fs::create_dir_all(&lists).unwrap();
    let cut = cut.map_or("none".to_string(), |c| c.to_string());
    for (tool, body) in [
        (
            "sha256sum",
            format!(
                "#!/bin/bash\nfor a; do last=$a; done\n\
                 if [ \"${{1:-}}\" = -c ]; then cp \"$last\" {l}/; fi\n\
                 case \"$1 $last\" in\n\
                 \"-c \"*/check.fast.{cut}) : >{l}/cut; \"{r}\" \"$@\" | sed '$d'; exit \"${{PIPESTATUS[0]}}\" ;;\n\
                 esac\nexec \"{r}\" \"$@\"\n",
                l = lists.display(),
                r = real.display()
            ),
        ),
        ("awk", format!("#!/bin/sh\n{awk_body}")),
    ] {
        let p = bin.join(tool);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    bin
}

/// The piece (from 1) each fast row of `table` went to, read from the lists
/// `recording_bin`'s `sha256sum` kept; the lists are removed after.
fn dealt_by_script(bin: &Path, table: &Path) -> Vec<usize> {
    let lists = bin.join("lists");
    let mut at = std::collections::BTreeMap::new();
    for e in std::fs::read_dir(&lists).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if let Some(k) = name.strip_prefix("check.fast.") {
            let k: usize = k.parse().unwrap();
            for l in std::fs::read_to_string(&p).unwrap().lines() {
                at.insert(l.split_once("  ").unwrap().1.to_string(), k);
            }
        }
        std::fs::remove_file(&p).unwrap();
    }
    fast_rows(table)
        .iter()
        .map(|(path, _)| *at.get(path).unwrap_or(&0))
        .collect()
}

/// What the split leaves in the work directory `w` beside the one check's
/// files: nothing (C-4b: its pieces are removed once joined).
fn split_leftovers(w: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(w)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| {
            n.starts_with("check.fast.")
                || n.starts_with("check.out.")
                || n.starts_with("check.rc.")
                || n == "check.piece"
                || n == "check.size"
        })
        .collect();
    v.sort();
    v
}

/// #611 C-4 and C-4b (ADR-0012 item 313): the check dealt into pieces by
/// size, run at once, gives `check.out` and the list of failed paths BYTE FOR
/// BYTE as the one `sha256sum -c` over the whole list does, on one damaged
/// tree: a missing file, a name hashed alone (a backslash), names uutils
/// would quote, and three damaged files that the pieces' own lists show
/// dealt to three different pieces of four, the dealing neither in runs nor
/// in turn. A piece whose `sha256sum` printed one line short (a stand-in, on
/// the piece of one damaged file) has its rows hashed alone: the list is
/// still the same, and no other piece's pairing moves. No piece file is left.
#[test]
fn the_split_check_gives_the_one_checks_lines_and_list_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let table = check_tree(root);
    let real_awk = format!(
        "exec {} \"$@\"\n",
        heir::host_tool("awk").unwrap().display()
    );
    let sizes: Vec<String> = fast_rows(&table).into_iter().map(|(_, s)| s).collect();
    let bin = recording_bin(root, "rec", &real_awk, None);
    let one = run_file_check(root, &table, 1, "w1", &bin);
    assert_eq!(one.trim(), "rows=40 failed=5", "{one}");
    let read = |w: &str, f: &str| std::fs::read(root.join(w).join(f)).unwrap();
    // The positive control: the single check's list is the damage made.
    assert_eq!(
        String::from_utf8(read("w1", "failed")).unwrap(),
        "back\\\\slash.txt\nf01.txt\nf20.txt\nf25.txt\nf40.txt\n"
    );
    assert_eq!(
        dealt_by_script(&bin, &table),
        vec![0; sizes.len()],
        "one piece is the single check"
    );
    // The fast rows of f01, f20 and f40 (f15 is hashed alone).
    let damaged = [0usize, 18, 38];
    for n in [2usize, 4, 8] {
        let w = format!("w{n}");
        let got = run_file_check(root, &table, n, &w, &bin);
        assert_eq!(got, one, "{n} pieces");
        let dealt = dealt_by_script(&bin, &table);
        assert_eq!(dealt, dealt_by_rule(&sizes, n), "{n} pieces: the dealing");
        assert!(
            dealt.windows(2).any(|p| p[1] < p[0]),
            "{n} pieces: dealt in runs {dealt:?}"
        );
        assert!(
            dealt.iter().enumerate().any(|(k, p)| *p != k % n + 1),
            "{n} pieces: dealt in turn {dealt:?}"
        );
        if n == 4 {
            let mut d: Vec<usize> = damaged.iter().map(|k| dealt[*k]).collect();
            d.sort_unstable();
            d.dedup();
            assert_eq!(d.len(), 3, "the damaged rows' pieces: {dealt:?}");
        }
        assert_eq!(
            read(&w, "check.out"),
            read("w1", "check.out"),
            "{n} pieces: check.out"
        );
        assert_eq!(
            read(&w, "failed"),
            read("w1", "failed"),
            "{n} pieces: the list"
        );
        assert_eq!(
            split_leftovers(&root.join(&w)),
            Vec::<String>::new(),
            "{n} pieces"
        );
    }
    // A piece cut short, at four: the piece f20 is dealt to, a middle row.
    let cut = dealt_by_rule(&sizes, 4)[damaged[1]];
    let short = recording_bin(root, "short", &real_awk, Some(cut));
    let got = run_file_check(root, &table, 4, "wshort", &short);
    assert_eq!(got, one, "a piece cut short");
    assert_eq!(
        read("wshort", "failed"),
        read("w1", "failed"),
        "a piece cut short"
    );
    let lines = |w: &str, f: &str| read(w, f).split(|b| *b == b'\n').count();
    assert_eq!(lines("wshort", "check.out"), lines("w1", "check.out"));
    // The positive control: the stand-in did cut that piece short.
    assert!(short.join("lists/cut").exists(), "piece {cut} was not cut");
    assert_eq!(split_leftovers(&root.join("wshort")), Vec::<String>::new());
}

/// #611 C-4b (ADR-0012 item 313): rows are dealt by the table's size. A
/// table whose first four rows are 1,000 times the others' size puts those
/// four in four different pieces, at four pieces and at eight (cut by row
/// count, they were all in the first); a big row every 8th row spreads over
/// all eight pieces at eight (dealt in turn, they would all be in one).
#[test]
fn the_split_check_deals_the_big_rows_over_the_pieces() {
    use sha2::{Digest, Sha256};
    let real_awk = format!(
        "exec {} \"$@\"\n",
        heir::host_tool("awk").unwrap().display()
    );
    // (which of 64 rows are big (from 0), the piece counts, how many pieces
    // the big rows must be in at n pieces).
    type Case = (fn(usize) -> bool, &'static [usize], fn(usize) -> usize);
    let cases: [Case; 2] = [(|k| k < 4, &[4, 8], |_| 4), (|k| k % 8 == 0, &[8], |n| n)];
    let rows = 64;
    for (big, counts, spread) in cases {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let mut table = String::from("#tapectl-file-table 1\n#stream_bytes 1\n");
        for k in 0..rows {
            let bytes = if big(k) {
                "b".repeat(10_000)
            } else {
                "s".repeat(10)
            };
            std::fs::write(dest.join(format!("r{k:03}")), &bytes).unwrap();
            let sum: String = Sha256::digest(bytes.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            table.push_str(&format!("f\t1\t0\t1\t{}\t{sum}\tr{k:03}\t\n", bytes.len()));
        }
        let t = root.join("table.tsv");
        std::fs::write(&t, table).unwrap();
        let bin = recording_bin(root, "rec", &real_awk, None);
        for n in counts {
            let got = run_file_check(root, &t, *n, &format!("w{n}"), &bin);
            assert_eq!(got.trim(), format!("rows={rows} failed=0"));
            let dealt = dealt_by_script(&bin, &t);
            let mut pieces: Vec<usize> = (0..rows).filter(|k| big(*k)).map(|k| dealt[k]).collect();
            pieces.sort_unstable();
            pieces.dedup();
            assert_eq!(pieces.len(), spread(*n), "{n} pieces: {dealt:?}");
        }
    }
}

/// #611 C-4b (ADR-0012 item 313): a size field that is not all digits
/// counts as 0 when the rows are dealt (mawk reads `nan` as a number, which
/// no comparison orders): `nan`, `inf`, `1e999`, `-5`, empty, text and a
/// number of 30 digits. Under every awk, the dealing is the rule's, and the
/// split check gives the one check's lines and list byte for byte.
#[test]
fn hostile_size_fields_deal_as_no_size_and_give_the_one_checks_lines_under_every_awk() {
    use sha2::{Digest, Sha256};
    let hostile = ["nan", "inf", "1e999", "-5", "", "text", &"9".repeat(30)];
    let mut ran = 0;
    for (name, body) in awks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let mut table = String::from("#tapectl-file-table 1\n#stream_bytes 1\n");
        for k in 0..35usize {
            let bytes = format!("content {k}\n");
            let size = if k % 5 == 2 {
                hostile[(k / 5) % hostile.len()].to_string()
            } else {
                ((k * 7919) % 1000).to_string()
            };
            let disk = if [0, 17, 34].contains(&k) {
                "damaged\n"
            } else {
                bytes.as_str()
            };
            std::fs::write(dest.join(format!("f {k}.txt")), disk).unwrap();
            let sum: String = Sha256::digest(bytes.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            table.push_str(&format!("f\t1\t0\t1\t{size}\t{sum}\tf {k}.txt\t\n"));
        }
        let t = root.join("table.tsv");
        std::fs::write(&t, table).unwrap();
        let sizes: Vec<String> = fast_rows(&t).into_iter().map(|(_, s)| s).collect();
        assert!(sizes.iter().any(|s| s == "nan") && sizes.iter().any(|s| s.len() == 30));
        let bin = recording_bin(root, "rec", &body, None);
        let one = run_file_check(root, &t, 1, "w1", &bin);
        assert_eq!(one.trim(), "rows=35 failed=3", "{name}");
        let _ = dealt_by_script(&bin, &t);
        let read = |w: &str, f: &str| std::fs::read(root.join(w).join(f)).unwrap();
        for n in [2usize, 4, 8] {
            let w = format!("w{n}");
            let got = run_file_check(root, &t, n, &w, &bin);
            assert_eq!(got, one, "{name} {n}");
            assert_eq!(
                dealt_by_script(&bin, &t),
                dealt_by_rule(&sizes, n),
                "{name} {n}: the dealing"
            );
            assert_eq!(read(&w, "check.out"), read("w1", "check.out"), "{name} {n}");
            assert_eq!(read(&w, "failed"), read("w1", "failed"), "{name} {n}");
        }
        ran += 1;
    }
    assert!(ran > 0, "at least one awk ran");
}

/// #611 C-4b and G9 (ADR-0012 item 313): a piece file that is not there, or
/// short, never gives a wrong verdict and never puts a raw bash or awk line
/// before the heir. Three stand-ins under every awk, at four pieces: (a) a
/// piece's list never written (the deal leaves it out, as a work directory
/// with no room for a new file does): its rows are hashed alone; (b) the
/// work directory full (`ulimit -f 0`) as a short piece's blank lines are
/// written: that piece's output is short at the join, which ends early;
/// (c) a piece's output removed as the join begins: the join ends early. In
/// each, `file_check` (counting `check.out`'s lines) hashes the rows alone:
/// the list is the one check's, and nothing is printed.
#[test]
fn a_piece_missing_or_short_at_the_join_gives_the_one_checks_list_and_no_raw_line() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let table = check_tree(root);
    let sizes: Vec<String> = fast_rows(&table).into_iter().map(|(_, s)| s).collect();
    let real_awk = format!(
        "exec {} \"$@\"\n",
        heir::host_tool("awk").unwrap().display()
    );
    let base = recording_bin(root, "base", &real_awk, None);
    let one = run_file_check(root, &table, 1, "w1", &base);
    let read = |w: &str, f: &str| std::fs::read(root.join(w).join(f)).unwrap();
    // Piece 2 at four, by the rule (it holds rows: four pieces, 39 rows).
    assert!(dealt_by_rule(&sizes, 4).contains(&2));
    let mut ran = 0;
    for (name, body) in awks() {
        // The stand-in's words: what it does, by the program it is given.
        let cases = [
            (
                "a",
                "case \"$*\" in *'load[p]'*) awk_real \"$@\"; rc=$?; rm -f \"${CHECK:?}.fast.2\"; : >\"$MARK\"; exit $rc ;; esac",
            ),
            (
                "b",
                "case \"$*\" in *'{ print \"\" }'*) : >\"$MARK\"; ulimit -f 0 ;; esac",
            ),
            (
                "c",
                "case \"$*\" in *'getline line'*) rm -f \"${CHECK:?}.out.2\"; : >\"$MARK\" ;; esac",
            ),
        ];
        for (case, words) in cases {
            let what = format!("{name} ({case})");
            let mark = root.join(format!("mark-{ran}-{case}"));
            let awk = format!(
                "awk_real() {{ {body}; }}\nMARK={m}\ntrap '' XFSZ\n{words}\nawk_real \"$@\"\n",
                body = body.trim_end().replace("exec ", ""),
                m = mark.display()
            );
            // (b) needs a piece whose sha256sum printed a line short.
            let cut = (case == "b").then_some(2);
            let bin = recording_bin(root, &format!("bin-{ran}-{case}"), &awk, cut);
            let w = format!("w-{ran}-{case}");
            let o = file_check_run(root, &table, 4, &w, &bin, "");
            let out = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(o.status.success(), "{what}: {err}");
            assert_eq!(out, one, "{what}");
            assert_eq!(err, "", "{what}: a raw line");
            assert_eq!(read(&w, "failed"), read("w1", "failed"), "{what}");
            // The positive control: the stand-in acted.
            assert!(mark.exists(), "{what}: the stand-in did not act");
            if case != "a" {
                assert!(
                    lines_of(&root.join(&w).join("check.out"))
                        < lines_of(&root.join(&w).join("check.fast")),
                    "{what}: the join did not end early"
                );
            }
        }
        ran += 1;
    }
    assert!(ran > 0, "at least one awk ran");
}

fn lines_of(p: &Path) -> usize {
    std::fs::read(p)
        .unwrap()
        .iter()
        .filter(|b| **b == b'\n')
        .count()
}

/// The count of pieces: the machine's cores, from `nproc`, or `getconf
/// _NPROCESSORS_ONLN` where there is no nproc, at most 8 and never more than
/// the rows; 1 when neither says (no tool, or an answer that is not a number),
/// and the one-process check then runs. Neither tool is required
/// (`check_tools` does not name them). Nothing else sets the count: the
/// environment variable TAPECTL_CHECK_PIECES the tests once set is no input
/// of File 2 (ADR-0012 item 318), and a value of it changes nothing.
#[test]
fn the_check_is_cut_into_as_many_pieces_as_cores_at_most_eight() {
    let parts = script_parts(&["is_uint", "tape_uint", "check_pieces"]);
    let text = tapectl::volume::heir::RESTORE_SH;
    assert!(!text.contains("TOOLS_RESTORE=(dd head sha256sum age tar nproc"));
    // nproc's answer, getconf's, TAPECTL_CHECK_PIECES (ignored), the rows, the pieces.
    type Case = (
        Option<&'static str>,
        Option<&'static str>,
        Option<&'static str>,
        usize,
        usize,
    );
    let cases: [Case; 9] = [
        (None, None, None, 100, 1),
        (Some("1"), None, None, 100, 1),
        (Some("garbage"), None, None, 100, 1),
        (Some(""), None, None, 100, 1),
        (Some("64"), None, None, 100, 8),
        (Some("4"), None, None, 3, 3),
        (Some("6"), None, None, 100, 6),
        (None, Some("6"), None, 100, 6),
        (Some("8"), None, Some("3"), 100, 8),
    ];
    for (nproc, getconf, forced, rows, want) in cases {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        for (tool, answer) in [("nproc", nproc), ("getconf", getconf)] {
            if let Some(a) = answer {
                let p = bin.join(tool);
                std::fs::write(&p, format!("#!/bin/sh\necho '{a}'\n")).unwrap();
                std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                    .unwrap();
            }
        }
        let mut c = std::process::Command::new(heir::host_tool("bash").unwrap());
        c.arg("-c")
            .arg(format!("{parts}\ncheck_pieces {rows}\necho \"$REPLY\"\n"))
            .env_clear()
            .env("PATH", bin)
            .env("LC_ALL", "C");
        if let Some(f) = forced {
            c.env("TAPECTL_CHECK_PIECES", f);
        }
        let o = c.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).trim(),
            want.to_string(),
            "nproc {nproc:?} getconf {getconf:?} forced {forced:?} rows {rows}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

/// A whole restore with the check in one process and in pieces (an `nproc`
/// that answers 1, then 4): the same verdict lines, the same damaged-file
/// list, byte for byte (a tar stand-in drops one file and damages another of
/// the big unit).
#[test]
fn a_restore_checked_in_pieces_writes_the_same_list_and_words_as_one_checked_whole() {
    let t = two();
    let mut outs = Vec::new();
    for pieces in ["1", "4"] {
        let h = Heir::of(t);
        h.put_tool("nproc", &format!("#!/bin/sh\necho {pieces}\n"));
        let real = heir::host_tool("tar").unwrap();
        let victim = &unit_files(t, UNIT_B)[0].0;
        h.put_tool("tar", &heir::dropping_tar(&real, victim));
        let dest = h.dest("out");
        let o = h.run(&[
            "--restore",
            "--key",
            &key(&h, Who::TenantB),
            "--to",
            dest_str(&dest),
        ]);
        assert_eq!(o.code, 1, "{pieces}: {}", o.all());
        let list = std::fs::read(dest.join(".tapectl-damaged-files.txt")).unwrap();
        let words: Vec<String> = o
            .stdout
            .lines()
            .filter(|l| {
                l.starts_with("File check:") || l.starts_with("DAMAGED:") || l.starts_with("  ")
            })
            .map(|l| {
                l.replace(dest_str(&dest), "DEST")
                    .replace(dest_str(h.root.path()), "HERE")
            })
            .collect();
        outs.push((list, words));
    }
    assert!(
        outs[0].1.iter().any(|l| l.contains("File check: 1 of ")),
        "{:?}",
        outs[0].1
    );
    assert_eq!(outs[0], outs[1]);
}

/// #611 D-4, the other side: an `age` killed while it decrypts a slice (here
/// by itself, with SIGKILL, as the kernel's out-of-memory killer does) leaves
/// bash's own "Killed" line where tee's words are read. That is no word of the
/// work directory: the slice is left out with age's verdict, as before D-4's
/// fix, and the run goes on to its list; it is never "Nothing on the tape is
/// wrong".
#[test]
fn an_age_killed_on_a_slice_is_no_write_error_of_the_work_directory() {
    let t = two();
    let h = Heir::of(t);
    let fault = faults::on_slice_decrypt("kill -9 $$");
    h.inject(&fault);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest_str(&dest),
    ]);
    h.assert_fired(&fault, "age is killed on a slice");
    let all = o.all();
    assert_eq!(o.code, 1, "{all}");
    assert!(
        o.stderr.contains("slice 1: age could not decrypt it: "),
        "{}",
        o.stderr
    );
    assert!(!all.contains("FATAL: writing slice"), "{all}");
    assert!(!all.contains("Nothing on the tape is wrong"), "{all}");
    assert!(o.stdout.contains("RESTORE INCOMPLETE: "), "{all}");
}

// ---- #611 G3: no row of the check goes unhashed without the run saying so ----

/// A tree under `<root>/dest` and its table: `fast` files with plain names
/// of 100 bytes (checked by one `sha256sum -c`), then `slow` whose names
/// hold a backslash (hashed alone); the rows numbered in `damaged` (from 1,
/// over both) have other bytes on disk.
fn g3_tree(root: &Path, fast: usize, slow: usize, damaged: &[usize]) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let dest = root.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    let mut table = String::from("#tapectl-file-table 1\n#stream_bytes 1\n");
    for i in 1..=fast + slow {
        let pad = "p".repeat(94);
        let (on_disk, esc) = if i <= fast {
            let n = format!("f{i:04}-{pad}");
            (n.clone(), n)
        } else {
            (format!("b{i:04}\\{pad}"), format!("b{i:04}\\\\{pad}"))
        };
        let bytes = format!("content {i}\n");
        let disk = if damaged.contains(&i) {
            "damaged\n".to_string()
        } else {
            bytes.clone()
        };
        std::fs::write(dest.join(&on_disk), disk).unwrap();
        let sum: String = Sha256::digest(bytes.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        table.push_str(&format!("f\t1\t0\t1\t{}\t{sum}\t{esc}\t\n", bytes.len()));
    }
    let t = root.join("table.tsv");
    std::fs::write(&t, table).unwrap();
    t
}

/// #611 G3 (ADR-0012 item 313): BusyBox awk ends 0 when a write fails, so
/// the check's lists in the work directory (`check.fast`, `check.slow`, the
/// rows appended to `check.slow` after the fast pass) could be cut short
/// silently, and the rows lost were never hashed: a damaged file then read
/// `failed=0`. The rows the check passed plus those it listed as failing
/// must be every row the table gives it, counted through a pipe; where they
/// are not, the run ends by the work directory's FATAL, and so it does when
/// the failed list itself cannot be written. `ulimit -f` stands in for the
/// full work directory, sized so that the loss falls (a) in `check.fast`,
/// (b) in `check.slow`, (c) in the append; (d) no size can cut the failed
/// list first (each of its rows is first a longer row of `check.slow`), so
/// the limit falls to 0 as the rows hashed alone begin. Under every awk, in
/// one piece and in four; without the limit, each tree's count is the truth.
#[test]
fn a_check_list_cut_short_ends_the_run_with_the_work_directorys_fatal() {
    // (case, fast rows, slow rows, damaged, limit in KiB, what is cut, truth).
    type Case = (
        &'static str,
        usize,
        usize,
        Vec<usize>,
        &'static str,
        &'static str,
    );
    let all_fast: Vec<usize> = (1..=100).collect();
    let cases: [Case; 4] = [
        ("a", 200, 5, vec![150], "ulimit -f 16", "rows=205 failed=1"),
        ("b", 5, 200, vec![150], "ulimit -f 16", "rows=205 failed=1"),
        (
            "c",
            100,
            60,
            all_fast,
            "ulimit -f 20",
            "rows=160 failed=100",
        ),
        (
            "d",
            10,
            5,
            vec![2, 5, 9],
            "eval \"unesc_real() $(declare -f unesc | tail -n +2)\"\n\
             unesc() { unesc_real \"$1\"; ulimit -f 0; }",
            "rows=15 failed=3",
        ),
    ];
    let lines = |p: &Path| {
        std::fs::read(p)
            .unwrap()
            .iter()
            .filter(|b| **b == b'\n')
            .count()
    };
    let mut ran = 0;
    for (name, body) in awks() {
        for (case, fast, slow, damaged, limit, truth) in &cases {
            for pieces in [1usize, 4] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let table = g3_tree(root, *fast, *slow, damaged);
                let bin = root.join("bin");
                std::fs::create_dir_all(&bin).unwrap();
                let awk = bin.join("awk");
                std::fs::write(&awk, format!("#!/bin/sh\n{body}")).unwrap();
                std::fs::set_permissions(&awk, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                    .unwrap();
                let what = format!("{name} ({case}) {pieces} piece(s)");
                // The positive control: the tree's truth with room.
                let o = file_check_run(root, &table, pieces, "room", &bin, "");
                assert_eq!(
                    String::from_utf8_lossy(&o.stdout).trim(),
                    *truth,
                    "{what}: {}",
                    String::from_utf8_lossy(&o.stderr)
                );
                let pre = format!("trap '' XFSZ\n{limit}");
                let o = file_check_run(root, &table, pieces, "full", &bin, &pre);
                let out = String::from_utf8_lossy(&o.stdout);
                let err = String::from_utf8_lossy(&o.stderr);
                let w = root.join("full");
                assert!(!out.contains("rows="), "{what}: a count: {out}\n{err}");
                assert_eq!(o.status.code(), Some(1), "{what}: {out}\n{err}");
                assert!(
                    err.contains("FATAL: ")
                        && err.contains(&format!(
                            "The work directory {} cannot take it",
                            w.display()
                        )),
                    "{what}: {err}"
                );
                // Where the loss fell.
                let (f, s) = (w.join("check.fast"), w.join("check.slow"));
                match *case {
                    "a" => assert!(lines(&f) < *fast, "{what}: check.fast whole"),
                    "b" => {
                        assert_eq!(lines(&f), *fast, "{what}");
                        assert!(lines(&s) < *slow, "{what}: check.slow whole");
                    }
                    "c" => {
                        assert_eq!(lines(&f), *fast, "{what}");
                        assert!(lines(&s) >= *slow, "{what}: check.slow cut first");
                        assert!(lines(&s) < *slow + *fast, "{what}: the append whole");
                    }
                    _ => {
                        assert_eq!(lines(&s), *slow + damaged.len(), "{what}");
                        assert_eq!(
                            std::fs::metadata(w.join("failed")).unwrap().len(),
                            0,
                            "{what}: the failed list was written"
                        );
                    }
                }
            }
        }
        ran += 1;
    }
    assert!(ran > 0, "at least one awk ran");
}

// ---- #611 J1, J2, J3: the check reads no list this call did not make ----

/// Two small units of two tenants, made alike: each lists the same number of
/// regular files and none has a backslash in its name (every row is a fast
/// row), so the lists the first unit's check leaves in the work directory
/// have as many rows as the second unit's.
fn twins() -> &'static Tape {
    static T: OnceLock<Tape> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.units = vec![
            (UNIT_A.into(), TENANT_A, false),
            (UNIT_B.into(), TENANT_B, false),
        ];
        Tape::build(&shape)
    })
}

/// The file of the later unit the stand-in tar damages (it has no hard
/// link, so one row fails).
fn twin_victim() -> String {
    format!("inner/{UNIT_B}-deep.dat")
}

/// A tar stand-in for `twins()`: the real tar runs, and when it restored the
/// later unit it damages the victim and runs `act` in each work directory
/// (`faults::later_unit_tar`).
fn twin_tar(act: &str) -> Fault {
    faults::later_unit_tar(&twin_victim(), act)
}

/// A heir of `twins()` whose `nproc` answers `pieces`, with the tar stand-in
/// `tar` (None: the host's).
fn twin_heir(pieces: usize, tar: Option<&Fault>) -> Heir {
    let h = Heir::of(twins());
    h.put_tool("nproc", &format!("#!/bin/sh\necho {pieces}\n"));
    if let Some(f) = tar {
        h.inject(f);
    }
    h
}

fn twin_args(h: &Heir, dest: &Path) -> Vec<String> {
    vec![
        "--restore".into(),
        "--key".into(),
        key(h, Who::Escrow),
        "--all".into(),
        "--to".into(),
        dest_str(dest).into(),
    ]
}

/// `--restore --all` of `twins()` with the escrow key into a new `out`.
fn twin_run(h: &Heir) -> (heir::Out, std::path::PathBuf) {
    let dest = h.dest("out");
    let args = twin_args(h, &dest);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    (h.run(&args), dest)
}

/// What the stand-ins wrote to the state directory under `name`.
fn state_mark(h: &Heir, name: &str) -> String {
    std::fs::read_to_string(h.root.path().join("state").join(name)).unwrap_or_default()
}

/// The stand-in acted, and its permission change bit: a run as uid 0 (which
/// writes through any mode) proves nothing here and fails loudly.
fn assert_bit(h: &Heir, what: &str) {
    assert_eq!(
        state_mark(h, "no-bite"),
        "",
        "{what}: the permission change did not bite (uid 0?): this test cannot run here"
    );
    assert_eq!(state_mark(h, "missing"), "", "{what}: a list was not there");
    assert!(
        !state_mark(h, "acted").is_empty(),
        "{what}: the stand-in did not act"
    );
    assert!(!h.fired_any().is_empty(), "{what}: no fault acted");
}

/// The regular files each unit's check counts, from a sound run's lines
/// (the two must be equal and at least 4: four pieces each get a row).
fn twin_rows(o: &heir::Out) -> usize {
    let counts: Vec<usize> = o
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("File check: all "))
        .map(|l| l.split(' ').next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(counts.len(), 2, "{}", o.all());
    assert_eq!(
        counts[0],
        counts[1],
        "the units differ in rows: {}",
        o.all()
    );
    assert!(counts[0] >= 4, "{}", o.all());
    counts[0]
}

/// The truth of a twin run whose victim was damaged: the earlier unit whole,
/// the victim alone on the later unit's damaged-file list, RESTORE
/// INCOMPLETE, no FATAL.
fn assert_twin_truth(o: &heir::Out, dest: &Path, n: usize, what: &str) {
    let all = o.all();
    assert_eq!(o.code, 1, "{what}: {all}");
    assert!(!all.contains("FATAL"), "{what}: {all}");
    assert_eq!(
        o.stdout
            .matches(&format!("File check: all {n} regular file(s) match"))
            .count(),
        1,
        "{what}: {all}"
    );
    assert!(
        o.stdout.contains(&format!(
            "File check: 1 of {n} regular file(s) are missing or differ"
        )),
        "{what}: {all}"
    );
    assert!(
        o.stdout
            .contains("RESTORE INCOMPLETE: 1 path(s) are damaged"),
        "{what}: {all}"
    );
    assert!(!o.stdout.contains("RESTORE COMPLETE"), "{what}: {all}");
    let list = std::fs::read_to_string(dest.join(UNIT_B).join(".tapectl-damaged-files.txt"))
        .unwrap_or_else(|e| panic!("{what}: no list: {e}\n{all}"));
    let rows: Vec<&str> = list.lines().skip(1).filter(|l| !l.is_empty()).collect();
    assert_eq!(rows, vec![twin_victim().as_str()], "{what}: {all}");
    assert!(
        !dest
            .join(UNIT_A)
            .join(".tapectl-damaged-files.txt")
            .exists(),
        "{what}"
    );
}

/// A twin run ended by the work directory's FATAL (`words` its first line's
/// start), with no verdict for the later unit and none for the run.
fn assert_twin_fatal(o: &heir::Out, n: usize, words: &str, what: &str) {
    let all = o.all();
    assert_eq!(o.code, 1, "{what}: {all}");
    assert!(
        o.stderr.contains(&format!("FATAL: {words}")),
        "{what}: {all}"
    );
    assert!(o.stderr.contains("cannot take it"), "{what}: {all}");
    assert_eq!(o.stdout.matches("File check:").count(), 1, "{what}: {all}");
    assert_eq!(
        o.stdout
            .matches(&format!("File check: all {n} regular file(s) match"))
            .count(),
        1,
        "{what}: {all}"
    );
    assert!(!o.stdout.contains("RESTORE COMPLETE"), "{what}: {all}");
    assert!(!o.stdout.contains("RESTORE INCOMPLETE"), "{what}: {all}");
}

/// The control of every twin test: a sound run says the truth (RESTORE
/// COMPLETE, both units all match), and the damaging stand-in alone gives the
/// damaged truth. Returns the rows each unit counts.
fn twin_control(pieces: usize) -> usize {
    let h = twin_heir(pieces, None);
    let (o, _) = twin_run(&h);
    assert_eq!(o.code, 0, "{pieces}: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE: 2 unit(s)"),
        "{}",
        o.all()
    );
    let n = twin_rows(&o);
    let h = twin_heir(pieces, Some(&twin_tar("    echo tar >>\"$S/acted\"")));
    let (o, dest) = twin_run(&h);
    assert_twin_truth(&o, &dest, n, &format!("control, {pieces} piece(s)"));
    assert!(
        !state_mark(&h, "acted").is_empty(),
        "the stand-in tar did not run"
    );
    n
}

/// #611 J1 and J2 (ADR-0012 item 313): `file_check` writes its lists in the
/// one work directory of the run, and nothing removed `check.fast`,
/// `check.slow` or `check.out` between units, so where the open of one
/// failed (`|| true` on the list-writing awks, J1; `check.out`'s open in
/// the one check and the split's join, J2), the list the unit before left
/// was read in its place: with as many rows as this unit's, "all N regular
/// file(s) match" and RESTORE COMPLETE for a unit whose damaged file was
/// never hashed. Each list left by the first unit is made readable but not
/// writable before the second unit's check, alone and the three together,
/// at one piece and four: every list is removed at the check's start and
/// written again, so the verdict is the truth.
#[test]
fn a_list_the_unit_before_left_unwritable_is_never_read_as_this_units() {
    for pieces in [1usize, 4] {
        let n = twin_control(pieces);
        let sets: [&[&str]; 4] = [
            &[work::CHECK_FAST],
            &[work::CHECK_SLOW],
            &[work::CHECK_OUT],
            &[work::CHECK_FAST, work::CHECK_SLOW, work::CHECK_OUT],
        ];
        for names in sets {
            let what = format!("{names:?}, {pieces} piece(s)");
            let h = twin_heir(pieces, Some(&twin_tar(&faults::unwritable(names))));
            let (o, dest) = twin_run(&h);
            assert_bit(&h, &what);
            assert_twin_truth(&o, &dest, n, &what);
        }
    }
}

/// #611 J2's split form (ADR-0012 item 313): with two pieces or more the
/// join opens `check.out` after the hashing, behind a `2>/dev/null` that
/// hides its failure. Every open for writing in the work directory fails
/// from the second unit's first `sha256sum -c` on (a `sha256sum` stand-in
/// makes every file there and the directory itself read-only, as a file
/// system gone read-only does): the run ends with the work directory's
/// FATAL, never with a verdict from the first unit's lines. At one piece
/// `check.out` is opened before the hashing and the failing write is the
/// rows' append.
#[test]
fn a_work_directory_gone_read_only_during_the_hashing_ends_the_run() {
    let sha = faults::work_dir_read_only_while_hashing();
    for (pieces, words) in [
        (
            4usize,
            "the per-file check could not write sha256sum's lines",
        ),
        (1, "the per-file check could not add to its list"),
    ] {
        let n = twin_control(pieces);
        let what = format!("{pieces} piece(s)");
        let h = twin_heir(pieces, Some(&twin_tar("    : >\"$S/midhash.flag\"")));
        h.inject(&sha);
        let (o, dest) = twin_run(&h);
        assert_bit(&h, &what);
        h.assert_fired(&sha, &what);
        assert!(
            state_mark(&h, "acted").contains("/check.fast"),
            "{what}: {}",
            state_mark(&h, "acted")
        );
        assert_twin_fatal(&o, n, words, &what);
        assert!(
            !dest
                .join(UNIT_B)
                .join(".tapectl-damaged-files.txt")
                .exists(),
            "{what}"
        );
    }
}

/// #611 J1 (ADR-0012 item 313): a list that cannot be removed at the
/// check's start (the work directory made read-only once the second unit's
/// files are restored, by an awk stand-in as the script lists what the
/// slices left out, the first unit's lists in it) ends the run with the
/// work directory's FATAL; the list is never read in place of this unit's.
#[test]
fn a_list_that_cannot_be_removed_ends_the_run() {
    let awk = faults::work_dir_read_only_listing_left_out();
    for pieces in [1usize, 4] {
        let n = twin_control(pieces);
        let what = format!("{pieces} piece(s)");
        let h = twin_heir(pieces, Some(&twin_tar("    : >\"$S/ro.flag\"")));
        h.inject(&awk);
        let (o, _) = twin_run(&h);
        assert_bit(&h, &what);
        h.assert_fired(&awk, &what);
        assert_twin_fatal(
            &o,
            n,
            "the per-file check could not remove a list an earlier check left",
            &what,
        );
    }
}

/// #611 J1 (ADR-0012 item 313): the split check's own files left by an
/// earlier check (`check.fast.N`, `check.out.N`, `check.rc.N`,
/// `check.piece`, `check.size`), planted with contents that would pass
/// (the rows and OK lines of the file `empty`, which both units hold alike)
/// and made readable but not writable before the second unit's check, each
/// family alone and all together: each is removed and made again, and the
/// verdict is the truth.
#[test]
fn a_piece_file_left_behind_is_never_read_as_this_checks() {
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let plant = |files: &str| faults::check_pieces_planted(files, empty);
    let families = work::CHECK_PIECE_FAMILIES;
    let all = families.join(" ");
    for pieces in [1usize, 4] {
        let n = twin_control(pieces);
        for files in families.iter().copied().chain([all.as_str()]) {
            let what = format!("{files}, {pieces} piece(s)");
            let h = twin_heir(pieces, Some(&twin_tar(&plant(files))));
            let (o, dest) = twin_run(&h);
            assert_bit(&h, &what);
            assert_twin_truth(&o, &dest, n, &what);
        }
    }
}

/// #611 J1 (ADR-0012 item 313): removing every list at the check's start
/// trips on no sound run: a run of two units (the second unit's check finds
/// the first's lists), its continuation (a unit with a damaged-file list:
/// the check runs twice in one run, once for what passes and once for what
/// was fed again) and a path restore, at one piece and four.
#[test]
fn a_sound_run_its_continuation_and_a_path_restore_still_end_whole() {
    for pieces in [1usize, 4] {
        let n = twin_control(pieces);
        // The damaged run, then the same unit continued with the host's tar.
        let h = twin_heir(pieces, Some(&twin_tar("    echo tar >>\"$S/acted\"")));
        let (o, dest) = twin_run(&h);
        assert_twin_truth(&o, &dest, n, "the damaged run");
        let real = heir::host_tool("tar").unwrap();
        h.link_tool("tar", &real);
        let ke = key(&h, Who::Escrow);
        let unit_dir = dest.join(UNIT_B);
        let o = h.run(&[
            "--restore",
            "--key",
            &ke,
            "--unit",
            UNIT_B,
            "--to",
            dest_str(&unit_dir),
        ]);
        let all = o.all();
        assert_eq!(o.code, 0, "{pieces}: {all}");
        assert!(!all.contains("FATAL"), "{pieces}: {all}");
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{pieces}: {all}");
        assert_restored(twins(), UNIT_B, &unit_dir);
        // A path restore of one file of the first unit, removed.
        let unit_dir = dest.join(UNIT_A);
        let small = format!("{UNIT_A}-small.txt");
        std::fs::remove_file(unit_dir.join(&small)).unwrap();
        let o = h.run(&[
            "--restore",
            "--key",
            &ke,
            "--unit",
            UNIT_A,
            "--path",
            &small,
            "--to",
            dest_str(&unit_dir),
        ]);
        let all = o.all();
        assert_eq!(o.code, 0, "{pieces}: {all}");
        assert!(!all.contains("FATAL"), "{pieces}: {all}");
        assert!(o.stdout.contains("RESTORE COMPLETE"), "{pieces}: {all}");
        assert_restored(twins(), UNIT_A, &unit_dir);
    }
}

/// #611 J1 and J3 (ADR-0012 item 313): an awk that writes one of the
/// check's lists and ends non-zero (gawk and mawk on a failed open or
/// write) ends the run with the work directory's FATAL there, though the
/// lines it left count right: the count cannot see a row altered inside its
/// line. A stand-in awk runs the host's, alters a row in place so that the
/// damaged file would pass (line 2 becomes line 1 in `check.fast` or
/// `check.slow`; the append gives the first fast row instead of the damaged
/// one) and ends 2. The control: without the stand-in the truth. The
/// stand-in is seen to have acted in the list it altered.
#[test]
fn an_awk_that_ends_non_zero_on_a_list_ends_the_run_whatever_the_count() {
    let real = heir::host_tool("awk").unwrap();
    // (the line, its program's mark, the table's damaged row, the stand-in's
    // output, the list it alters).
    let cases = [
        (
            "check.fast",
            site::CHECK_FAST.args,
            2usize,
            "| sed '1h;2g'",
            "check.fast",
        ),
        (
            "check.slow",
            site::CHECK_SLOW.args,
            7,
            "| sed '1h;2g'",
            "check.slow",
        ),
        (
            "the append",
            site::CHECK_APPEND.args,
            2,
            ">/dev/null; sed -n '1s#  \\./#\\t#p' \"${@: -1}\"",
            "check.slow",
        ),
    ];
    for (line, mark, damaged, out, list) in cases {
        for pieces in [1usize, 4] {
            let what = format!("{line}, {pieces} piece(s)");
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let table = g3_tree(root, 5, 5, &[damaged]);
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            // The control: the truth.
            let o = file_check_run(root, &table, pieces, "truth", &bin, "");
            assert_eq!(
                String::from_utf8_lossy(&o.stdout).trim(),
                "rows=10 failed=1",
                "{what}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            let awk = bin.join("awk");
            std::fs::write(
                &awk,
                format!(
                    "#!/bin/bash\ncase \"$*\" in\n{mark}) \"{r}\" \"$@\" {out}; exit 2 ;;\nesac\nexec \"{r}\" \"$@\"\n",
                    r = real.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&awk, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let o = file_check_run(root, &table, pieces, "w", &bin, "");
            let out = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(!out.contains("rows="), "{what}: a verdict: {out}\n{err}");
            assert_eq!(o.status.code(), Some(1), "{what}: {out}\n{err}");
            assert!(
                err.contains("FATAL: the per-file check could not ")
                    && err.contains("cannot take it"),
                "{what}: {err}"
            );
            // The stand-in acted: the list holds the first row's line twice
            // (or, for the append, the first fast row in check.slow).
            let text = std::fs::read_to_string(root.join("w").join(list)).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            if line == "the append" {
                assert_eq!(lines.len(), 6, "{what}: {text}");
                assert!(lines[5].contains("f0001-"), "{what}: {text}");
            } else {
                assert!(lines.len() >= 2 && lines[0] == lines[1], "{what}: {text}");
            }
        }
    }
}

/// #611 J3's other side (ADR-0012 item 313): a status above 128 is a
/// signal's, never a failed write's: an awk killed alone (here by itself,
/// with KILL, as the out-of-memory killer does) after it wrote its whole
/// list is no FATAL of the work directory; the count decides, and it is the
/// truth.
#[test]
fn an_awk_killed_after_its_list_is_written_is_left_to_the_count() {
    let real = heir::host_tool("awk").unwrap();
    for (line, mark) in [
        ("check.fast", site::CHECK_FAST.args),
        ("check.slow", site::CHECK_SLOW.args),
        ("the append", site::CHECK_APPEND.args),
    ] {
        for pieces in [1usize, 4] {
            let what = format!("{line}, {pieces} piece(s)");
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let table = g3_tree(root, 5, 5, &[2, 7]);
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let awk = bin.join("awk");
            std::fs::write(
                &awk,
                format!(
                    "#!/bin/bash\ncase \"$*\" in\n{mark}) \"{r}\" \"$@\"; : >\"$KILLED\"; kill -KILL $$ ;;\nesac\nexec \"{r}\" \"$@\"\n",
                    r = real.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&awk, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let killed = root.join("killed");
            let pre = format!("export KILLED={}", killed.display());
            let o = file_check_run(root, &table, pieces, "w", &bin, &pre);
            let out = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(killed.exists(), "{what}: the stand-in did not act: {err}");
            assert!(o.status.success(), "{what}: {out}\n{err}");
            assert_eq!(out.trim(), "rows=10 failed=2", "{what}: {err}");
            assert!(!err.contains("FATAL"), "{what}: {err}");
        }
    }
}

/// #611 J2 (ADR-0012 item 313): `check.out` was removed at the check's
/// start, so where its open fails (here the work directory made read-only
/// once the rows' lists are written) there is none: the run ends with the
/// work directory's FATAL, at one piece (the one check's open) and at four
/// (the join's, whose `2>/dev/null` hides bash's line), never with a raw
/// error of a read of it, and never with a verdict.
#[test]
fn a_check_out_that_cannot_be_made_ends_the_run() {
    for pieces in [1usize, 4] {
        let what = format!("{pieces} piece(s)");
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let table = g3_tree(root, 5, 0, &[2]);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let pre = format!(
            r#"awk() {{
  local rc=0
  command awk "$@" || rc=$?
  case "$*" in
  {slow})
    chmod 555 "$WORK"
    if ( : >"$WORK/bite.probe" ) 2>/dev/null; then echo NO-BITE >&2; fi ;;
  esac
  return $rc
}}"#,
            slow = site::CHECK_SLOW.args
        );
        let o = file_check_run(root, &table, pieces, "w", &bin, &pre);
        let out = String::from_utf8_lossy(&o.stdout);
        let err = String::from_utf8_lossy(&o.stderr);
        std::fs::set_permissions(
            root.join("w"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        assert!(
            !err.contains("NO-BITE"),
            "{what}: the read-only work directory did not bite (uid 0?): this test cannot run here"
        );
        assert!(!out.contains("rows="), "{what}: a verdict: {out}\n{err}");
        assert_eq!(o.status.code(), Some(1), "{what}: {out}\n{err}");
        assert!(
            err.contains("FATAL: the per-file check could not write sha256sum's lines")
                && err.contains("cannot take it"),
            "{what}: {err}"
        );
        assert!(!root.join("w").join("check.out").exists(), "{what}");
    }
}

/// #611 J2 (ADR-0012 item 313): where sha256sum's lines are not one for
/// each row, `check.out` is emptied and every row hashed alone; an emptying
/// that fails (`check.out` made read-only after a `sha256sum` stand-in
/// printed one line) ends the run with the work directory's FATAL, never
/// with bash's line and status alone.
#[test]
fn a_check_out_that_cannot_be_emptied_ends_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let table = g3_tree(root, 5, 0, &[2]);
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let pre = r#"sha256sum() {
  command sha256sum "$@" | head -n 1
  chmod 444 "$WORK/check.out"
  if ( : >>"$WORK/check.out" ) 2>/dev/null; then echo NO-BITE >&2; fi
}"#;
    let o = file_check_run(root, &table, 1, "w", &bin, pre);
    let out = String::from_utf8_lossy(&o.stdout);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        !err.contains("NO-BITE"),
        "the read-only check.out did not bite (uid 0?): this test cannot run here"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("w").join("check.out"))
            .unwrap()
            .lines()
            .count(),
        1,
        "the stand-in did not act: {err}"
    );
    assert!(!out.contains("rows="), "a verdict: {out}\n{err}");
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}");
    assert!(
        err.contains("FATAL: the per-file check could not empty sha256sum's lines")
            && err.contains("cannot take it"),
        "{err}"
    );
}

/// #611 J1/J3 (ADR-0012 item 313), rule 2: a signal that lands while an awk
/// writes one of the check's lists (a stand-in awk that sleeps 3 s first),
/// INT or TERM, sent to the script alone and to its whole process group as
/// a terminal sends it, ends the run with the signal's status (130, 143)
/// and none of the work directory's words: the awk's status after a signal
/// is no failed write. The work directory is gone after.
#[test]
fn a_signal_while_a_list_is_written_ends_the_run_with_its_status() {
    for (line, site) in [
        ("check.fast", site::CHECK_FAST),
        ("check.slow", site::CHECK_SLOW),
        ("the append", site::CHECK_APPEND),
    ] {
        for (sig, code) in [("INT", 130), ("TERM", 143)] {
            for group in [false, true] {
                let what = format!("{line}, {sig}, group {group}");
                let h = twin_heir(1, Some(&twin_tar("    echo tar >>\"$S/acted\"")));
                let slow = faults::slow_once(site);
                h.inject(&slow);
                let dest = h.dest("out");
                let args = twin_args(&h, &dest);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let mut r = if group {
                    h.spawn_group(&args, &[])
                } else {
                    h.spawn(&args, &[])
                };
                let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
                while h.fired(slow.name()) == 0 {
                    assert!(
                        std::time::Instant::now() < until && r.try_wait().is_none(),
                        "{what}: the slow awk never ran: {}",
                        r.text()
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
                r.send(sig, group);
                let o = r.finish();
                assert_eq!(o.code, code, "{what}: {}", o.stdout);
                assert!(!o.stdout.contains("FATAL"), "{what}: {}", o.stdout);
                assert!(!o.stdout.contains("cannot take it"), "{what}: {}", o.stdout);
                let left: Vec<_> = std::fs::read_dir(&dest)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(".tapectl-work"))
                    .collect();
                assert!(left.is_empty(), "{what}: {left:?}");
            }
        }
    }
}

// ---- #611 K1, K2: a list cut inside its last row reaches no verdict ----

/// One failed check of a many-legged test, kept so that the test reports
/// every leg that failed, not the first alone.
fn leg(bad: &mut Vec<String>, ok: bool, what: &str, why: &str) {
    if !ok {
        bad.push(format!("{what}: {why}"));
    }
}

/// #611 K1 and K2 (ADR-0012 item 313): a list of the check cut inside its
/// LAST row has no newline there, but sha256sum and awk still read the row,
/// under a cut hash or a cut name, so the end's count (rows passed plus rows
/// failing) still adds up: a damaged file read as matching (its cut name a
/// file with the same bytes), an empty name on the failed list in place of
/// the damaged one. An awk ends so with 137 or 153 (killed alone: a
/// file-size limit's SIGXFSZ), 134 (mawk's abort on a failed write), which
/// the status guard leaves to the counts, or 0 (BusyBox awk after a failed
/// write). The lines of `check.fast` and `check.slow` must be the table's
/// rows, and the lines after the append what the fast pass did not pass:
/// each leg ends with the work directory's FATAL (the count's words), no
/// verdict, and nothing written to the failed list. `check.fast` cut in its
/// last row's hash and in its last row's name, `check.slow` and the append
/// each cut in their last row's name; each ending; one piece and four. The
/// control of each: the same tree, no stand-in, the truth.
#[test]
fn a_list_cut_inside_its_last_row_ends_the_check_before_any_verdict() {
    let cut = "they hold 9 whole line(s) for the 10 regular file(s) the table lists";
    // (case, the awk's mark, the list it writes, bytes of its last line
    // kept, the damaged rows, a file at the cut name with row 5's bytes,
    // the FATAL's detail).
    type Case<'a> = (
        &'a str,
        faults::Site,
        &'a str,
        &'a str,
        &'a [usize],
        bool,
        &'a str,
    );
    let cases: [Case; 4] = [
        (
            "check.fast cut in its last row's hash",
            site::CHECK_FAST,
            work::CHECK_FAST,
            "20",
            &[5],
            false,
            cut,
        ),
        (
            "check.fast cut in its last row's name",
            site::CHECK_FAST,
            work::CHECK_FAST,
            "$((L - 2))",
            &[5],
            true,
            cut,
        ),
        (
            "check.slow cut in its last row",
            site::CHECK_SLOW,
            work::CHECK_SLOW,
            "$((L - 2))",
            &[7],
            false,
            cut,
        ),
        (
            "the append cut in its last row",
            site::CHECK_APPEND,
            work::CHECK_SLOW,
            "$((L - 2))",
            &[2, 4],
            false,
            "the list of the files to hash one by one does not hold the 2 row(s) the fast pass did not pass",
        ),
    ];
    let pad = "p".repeat(94);
    let name = |i: usize| {
        if i <= 5 {
            format!("f{i:04}-{pad}")
        } else {
            format!("b{i:04}\\\\{pad}")
        }
    };
    let mut bad = Vec::new();
    let mut legs = 0;
    for (case, mark, list, keep, damaged, twin, detail) in cases {
        for pieces in [1usize, 4] {
            let tree = |root: &Path| {
                let table = g3_tree(root, 5, 5, damaged);
                if twin {
                    std::fs::write(
                        root.join("dest").join(format!("f0005-{}", "p".repeat(93))),
                        "content 5\n",
                    )
                    .unwrap();
                }
                table
            };
            // The control: the truth.
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let table = tree(root);
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let o = file_check_run(root, &table, pieces, "w", &bin, "");
            let what = format!("{case}, {pieces} piece(s), control");
            leg(
                &mut bad,
                String::from_utf8_lossy(&o.stdout).trim()
                    == format!("rows=10 failed={}", damaged.len()),
                &what,
                &String::from_utf8_lossy(&o.stderr),
            );
            let failed = std::fs::read_to_string(root.join("w").join("failed")).unwrap();
            let mut got: Vec<&str> = failed.lines().collect();
            got.sort_unstable();
            let want: Vec<String> = damaged.iter().map(|&i| name(i)).collect();
            leg(&mut bad, got == want, &what, &failed);
            for status in [137, 153, 134, 0] {
                legs += 1;
                let what = format!("{case}, {pieces} piece(s), the awk ends {status}");
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let table = tree(root);
                let bin = root.join("bin");
                std::fs::create_dir_all(&bin).unwrap();
                let acted = root.join("acted");
                let awk = faults::cut_last_row(
                    mark,
                    &format!("[ ! -e \"{}\" ]", acted.display()),
                    &acted.display().to_string(),
                    keep,
                    status,
                );
                std::fs::write(bin.join("awk"), awk.body()).unwrap();
                std::fs::set_permissions(
                    bin.join("awk"),
                    std::os::unix::fs::PermissionsExt::from_mode(0o755),
                )
                .unwrap();
                let o = file_check_run(root, &table, pieces, "w", &bin, "");
                let out = String::from_utf8_lossy(&o.stdout);
                let err = String::from_utf8_lossy(&o.stderr);
                // The stand-in acted, and the list ends inside a row.
                leg(
                    &mut bad,
                    std::fs::read_to_string(&acted).unwrap_or_default().trim()
                        == status.to_string(),
                    &what,
                    &format!("the stand-in did not act: {err}"),
                );
                let text = std::fs::read(root.join("w").join(list)).unwrap_or_default();
                leg(
                    &mut bad,
                    !text.is_empty() && text.last() != Some(&b'\n'),
                    &what,
                    &format!("{list} does not end inside a row"),
                );
                leg(
                    &mut bad,
                    o.status.code() == Some(1),
                    &what,
                    &format!("status {:?}: {out}\n{err}", o.status.code()),
                );
                leg(
                    &mut bad,
                    !out.contains("rows="),
                    &what,
                    &format!("a verdict: {out}"),
                );
                leg(
                    &mut bad,
                    err.contains(&format!(
                        "FATAL: the per-file check's lists were cut short in the work directory: {detail}"
                    )) && err.contains("cannot take it"),
                    &what,
                    &format!("not the count's FATAL: {err}"),
                );
                let failed = std::fs::read(root.join("w").join("failed")).unwrap_or_default();
                leg(
                    &mut bad,
                    failed.is_empty(),
                    &what,
                    &format!(
                        "the failed list was written: {:?}",
                        String::from_utf8_lossy(&failed)
                    ),
                );
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} failure(s) over {legs} leg(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// #611 K1 and K2 (ADR-0012 item 313), a whole run: the later unit's
/// `check.fast` cut inside its last row (its hash, or its name: the cut name
/// is no file), the awk then ending 137, 153, 134 or 0. The run ends with
/// the work directory's FATAL: no "File check:" line for the later unit, no
/// RESTORE COMPLETE or INCOMPLETE, and no damaged-file list for it (never
/// one with an empty or cut name). The control: `twin_control`.
#[test]
fn a_fast_list_cut_inside_its_last_row_gives_the_later_unit_no_verdict() {
    let mut bad = Vec::new();
    let mut legs = 0;
    for pieces in [1usize, 4] {
        let n = twin_control(pieces);
        for (cut, keep) in [("hash", "20"), ("name", "$((L - 2))")] {
            for status in [137, 153, 134, 0] {
                legs += 1;
                let what = format!("cut in the {cut}, the awk ends {status}, {pieces} piece(s)");
                let h = twin_heir(pieces, Some(&twin_tar("    : >\"$S/cut.armed\"")));
                let cut = faults::cut_last_row(
                    site::CHECK_FAST,
                    r#"[ -e "$FAKE_TAPE/cut.armed" ] && rm -f "$FAKE_TAPE/cut.armed""#,
                    "$FAKE_TAPE/cut.acted",
                    keep,
                    status,
                );
                h.inject(&cut);
                let (o, dest) = twin_run(&h);
                leg(
                    &mut bad,
                    h.fired(cut.name()) > 0,
                    &what,
                    "the cut never acted",
                );
                let all = o.all();
                leg(
                    &mut bad,
                    state_mark(&h, "cut.acted").trim() == status.to_string(),
                    &what,
                    "the stand-in did not act",
                );
                leg(&mut bad, o.code == 1, &what, &all);
                leg(
                    &mut bad,
                    o.stderr.contains(
                        "FATAL: the per-file check's lists were cut short in the work directory: they hold ",
                    ) && o.stderr.contains("cannot take it"),
                    &what,
                    &all,
                );
                leg(
                    &mut bad,
                    o.stdout.matches("File check:").count() == 1
                        && o.stdout
                            .contains(&format!("File check: all {n} regular file(s) match")),
                    &what,
                    &format!("a verdict for the later unit: {all}"),
                );
                leg(
                    &mut bad,
                    !o.stdout.contains("RESTORE COMPLETE")
                        && !o.stdout.contains("RESTORE INCOMPLETE"),
                    &what,
                    &all,
                );
                leg(
                    &mut bad,
                    !dest
                        .join(UNIT_B)
                        .join(".tapectl-damaged-files.txt")
                        .exists(),
                    &what,
                    &format!(
                        "a damaged-file list: {:?}",
                        std::fs::read_to_string(
                            dest.join(UNIT_B).join(".tapectl-damaged-files.txt")
                        )
                        .unwrap_or_default()
                    ),
                );
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} failure(s) over {legs} leg(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

// ---- #611 K3: the lists of what was left out are this unit's own ----

/// A tar stand-in for `twins()`: for each unit it restored, the files of
/// `damage` named under that unit get bytes added; after the later unit,
/// `act` runs as `twin_tar`'s does (`faults::units_tar`).
fn twins_tar(damage: &[(&str, &str)], act: &str) -> Fault {
    faults::units_tar(UNIT_A, damage, act)
}

/// Flip a byte of the first slice of `unit` of `twins()`: that slice fails
/// its check and is left out, and its members are listed.
fn leave_out_first_slice(h: &Heir, unit: &str) {
    let t = twins();
    let na = unit_slices(t, UNIT_A);
    let slices = t.slice_positions();
    let first = if unit == UNIT_A {
        slices[0]
    } else {
        slices[na]
    };
    h.flip(first, 200);
}

/// What a run of `twins()` into `dest` decided: the verdict lines (the
/// destination named DEST, the directory it and the script are in HERE: a
/// printed command names both) and each unit's damaged-file list (None: none).
fn twin_outcome(o: &heir::Out, dest: &Path) -> (i32, Vec<String>, Vec<Option<String>>) {
    let d = dest.to_str().unwrap();
    let here = dest.parent().unwrap().to_str().unwrap();
    let lines = o
        .stdout
        .lines()
        .filter(|l| {
            l.starts_with("File check:")
                || l.starts_with("RESTORE ")
                || l.starts_with("DAMAGED:")
                || l.starts_with("  ")
        })
        .map(|l| l.replace(d, "DEST").replace(here, "HERE"))
        .collect();
    let lists = [UNIT_A, UNIT_B]
        .iter()
        .map(|u| std::fs::read_to_string(dest.join(u).join(".tapectl-damaged-files.txt")).ok())
        .collect();
    (o.code, lines, lists)
}

/// The rows of a damaged-file list after its header.
fn damaged_rows(list: &Option<String>) -> Vec<String> {
    list.as_deref()
        .unwrap_or_default()
        .lines()
        .skip(1)
        .map(str::to_string)
        .collect()
}

/// `assert_bit`'s checks, kept as a leg's.
fn bit_leg(bad: &mut Vec<String>, h: &Heir, what: &str) {
    leg(
        bad,
        state_mark(h, "no-bite").is_empty(),
        what,
        "the permission change did not bite (uid 0?): this test cannot run here",
    );
    leg(
        bad,
        state_mark(h, "missing").is_empty(),
        what,
        &format!("a list was not there: {}", state_mark(h, "missing")),
    );
    leg(
        bad,
        !state_mark(h, "acted").is_empty(),
        what,
        "the stand-in did not act",
    );
    leg(bad, !h.fired_any().is_empty(), what, "no fault acted");
}

/// #611 K3 (ADR-0012 item 313): `members_in_slices` writes `bad.numbers`
/// and its caller `left.out` in the one work directory of the run, behind a
/// `|| true` (so that `set -e` is off in it), and nothing removed them
/// between units: where the open of one failed, the one the unit before
/// left was read as this unit's. Each is made readable but not writable
/// after the earlier unit's restore, in two directions: the earlier unit's
/// slice left out and the later unit sound (the later unit was given the
/// earlier one's left-out paths, or its own members of the slice numbers the
/// earlier one left out), and the earlier unit sound and the later unit's
/// slice left out (the earlier unit's empty list hid the later unit's
/// left-out members that the check does not hash: its root `.`, its folder
/// `inner` and its symbolic link). Each is removed and written again: the
/// outcome is the control's, the truth.
#[test]
fn a_list_of_what_was_left_out_is_never_the_unit_befores() {
    let mut bad = Vec::new();
    let mut legs = 0;
    for (way, flipped) in [
        ("the earlier unit's slice left out", UNIT_A),
        ("the later unit's slice left out", UNIT_B),
    ] {
        let h = twin_heir(1, Some(&twins_tar(&[], "    echo tar >>\"$S/acted\"")));
        leave_out_first_slice(&h, flipped);
        let (o, dest) = twin_run(&h);
        let truth = twin_outcome(&o, &dest);
        // The control says what each direction must show.
        assert_eq!(truth.0, 1, "{way}: control: {}", o.all());
        assert!(!o.all().contains("FATAL"), "{way}: control: {}", o.all());
        if flipped == UNIT_A {
            assert!(truth.2[1].is_none(), "{way}: control: {}", o.all());
            assert!(!damaged_rows(&truth.2[0]).is_empty(), "{}", o.all());
        } else {
            assert!(truth.2[0].is_none(), "{way}: control: {}", o.all());
            assert!(
                damaged_rows(&truth.2[1]).contains(&"inner".to_string()),
                "{way}: control: {:?}",
                truth.2[1]
            );
        }
        for name in [work::LEFT_OUT, work::BAD_NUMBERS] {
            legs += 1;
            let what = format!("{way}, {name} unwritable");
            let h = twin_heir(1, Some(&twins_tar(&[], &faults::unwritable(&[name]))));
            leave_out_first_slice(&h, flipped);
            let (o, dest) = twin_run(&h);
            bit_leg(&mut bad, &h, &what);
            let got = twin_outcome(&o, &dest);
            leg(&mut bad, !o.all().contains("FATAL"), &what, &o.all());
            leg(
                &mut bad,
                got == truth,
                &what,
                &format!("not the truth:\n  got {got:?}\n  truth {truth:?}"),
            );
        }
    }
    assert!(
        bad.is_empty(),
        "{} failure(s) over {legs} leg(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// #611 K3 (ADR-0012 item 313): where `left.out` or `bad.numbers` cannot be
/// removed before it is written, or cannot be written, the run ends with
/// the work directory's FATAL, never on a list another unit left or one cut
/// short: `rm` cannot remove it (an `rm` stand-in; the work directory made
/// read-only, as the script lists the slices left out); a dangling link of
/// that name, pointing outside the work directory, that `rm` cannot remove
/// (nothing is made at its target); the awk that lists the members ends 2,
/// `cut` ends 1, each having written nothing. The later unit's slice is left
/// out, so that a list read empty would hide its folders. No "File check:"
/// line for the later unit, no RESTORE line, no damaged-file list for it.
#[test]
fn a_list_of_what_was_left_out_that_cannot_be_made_anew_ends_the_run() {
    let removal = "FATAL: could not remove a list the unit before left: ";
    let left = "FATAL: could not write the list of the paths in the slices left out: ";
    let numbers = "FATAL: could not write the numbers of the slices left out: ";
    // (case, the tar stand-in's act, stand-ins (tool, body), the FATAL's
    // start, the list it names).
    type Case<'a> = (&'a str, String, Vec<Fault>, &'a str, &'a str);
    let cases: Vec<Case> = vec![
        (
            "rm cannot remove left.out",
            "    : >\"$S/rm.armed\"".into(),
            vec![faults::refusing_rm(work::LEFT_OUT)],
            removal,
            "/left.out",
        ),
        (
            "rm cannot remove bad.numbers",
            "    : >\"$S/rm.armed\"".into(),
            vec![faults::refusing_rm(work::BAD_NUMBERS)],
            removal,
            "/bad.numbers",
        ),
        (
            "a dangling link left.out that rm cannot remove",
            faults::dangling_link(work::LEFT_OUT, "outside.left", "; : >\"$S/rm.armed\""),
            vec![faults::refusing_rm(work::LEFT_OUT)],
            removal,
            "/left.out",
        ),
        (
            "the work directory made read-only",
            "    : >\"$S/ro.armed\"".into(),
            vec![faults::work_dir_read_only_reporting_left_out()],
            removal,
            "/left.out",
        ),
        (
            "the awk that lists the members ends 2",
            "    : >\"$S/awk.armed\"".into(),
            vec![faults::armed(site::LEFT_OUT_MEMBERS, "    exit 2")],
            left,
            "/left.out",
        ),
        (
            "cut ends 1",
            "    : >\"$S/cut.armed\"".into(),
            vec![faults::armed(site::LEFT_OUT_NUMBERS, "    exit 1")],
            numbers,
            "/bad.numbers",
        ),
    ];
    // The control: the later unit's slice left out, the truth.
    let h = twin_heir(1, Some(&twins_tar(&[], "    echo tar >>\"$S/acted\"")));
    leave_out_first_slice(&h, UNIT_B);
    let (o, dest) = twin_run(&h);
    assert_eq!(o.code, 1, "control: {}", o.all());
    assert!(!o.all().contains("FATAL"), "control: {}", o.all());
    assert!(
        damaged_rows(&twin_outcome(&o, &dest).2[1]).contains(&"inner".to_string()),
        "control: {}",
        o.all()
    );
    let mut bad = Vec::new();
    let legs = cases.len();
    for (what, act, tools, words, list) in cases {
        let h = twin_heir(1, Some(&twins_tar(&[], &act)));
        for f in &tools {
            h.inject(f);
        }
        leave_out_first_slice(&h, UNIT_B);
        let (o, dest) = twin_run(&h);
        for w in std::fs::read_dir(&dest).unwrap() {
            let p = w.unwrap().path();
            if p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".tapectl-work")
            {
                let _ = std::fs::set_permissions(
                    &p,
                    std::os::unix::fs::PermissionsExt::from_mode(0o755),
                );
            }
        }
        let all = o.all();
        leg(
            &mut bad,
            state_mark(&h, "no-bite").is_empty(),
            what,
            "the read-only work directory did not bite (uid 0?): this test cannot run here",
        );
        leg(
            &mut bad,
            !state_mark(&h, "acted").is_empty(),
            what,
            "the stand-in did not act",
        );
        for f in &tools {
            leg(
                &mut bad,
                h.fired(f.name()) > 0,
                what,
                "the fault never acted",
            );
        }
        leg(&mut bad, o.code == 1, what, &all);
        let fatal = o
            .stderr
            .lines()
            .find(|l| l.starts_with("FATAL"))
            .unwrap_or_default();
        leg(
            &mut bad,
            fatal.starts_with(words)
                && fatal.ends_with(list)
                && o.stderr.contains("cannot take it"),
            what,
            &format!("not this FATAL ({words}...{list}): {all}"),
        );
        leg(
            &mut bad,
            o.stdout.matches("File check:").count() == 1
                && !o.stdout.contains("RESTORE COMPLETE")
                && !o.stdout.contains("RESTORE INCOMPLETE"),
            what,
            &format!("a verdict for the later unit: {all}"),
        );
        leg(
            &mut bad,
            !dest
                .join(UNIT_B)
                .join(".tapectl-damaged-files.txt")
                .exists(),
            what,
            "a damaged-file list for the later unit",
        );
        leg(
            &mut bad,
            !h.root.path().join("state").join("outside.left").exists(),
            what,
            "a file was made at the link's target, outside the work directory",
        );
    }
    assert!(
        bad.is_empty(),
        "{} failure(s) over {legs} leg(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// #611 K3 (ADR-0012 item 313): a continued unit lists the paths its
/// damaged-file list names in `listed.paths` (the paths that now pass leave
/// the list by it), in the one work directory, behind a `|| true` (grep ends
/// 1 when the list names no path): where its open failed, the list of the
/// unit continued before was read. Two units continued in one run: the
/// first run left a list in each (the later unit's names two files), one of
/// the later unit's files is mended by hand, the other is restored by the
/// continuation. The truth: both lists removed, RESTORE COMPLETE. Legs:
/// `listed.paths` made readable but not writable before the later unit
/// writes it (it is removed and written again: the truth); `sed` ending 4
/// on the list, grep ending 2 on it (no status of grep's but 1 is let
/// through), and `rm` unable to remove `listed.paths` (the work
/// directory's FATAL, the later unit's list as it was); a list that names
/// no path (grep's 1, the one status let through: the truth).
#[test]
fn a_continued_units_listed_paths_are_never_the_unit_befores() {
    let t = twins();
    // Files with no hard link: a damaged one is one row of the list.
    let a_deep = format!("inner/{UNIT_A}-deep.dat");
    let b_empty = "empty".to_string();
    let b_deep = twin_victim();
    let real_tar = heir::host_tool("tar").unwrap();
    // The first run: a list in each unit; then the later unit's empty file
    // mended (or, for `header`, its list made to name no path).
    let first = |header: bool| {
        let h = twin_heir(
            1,
            Some(&twins_tar(
                &[
                    (UNIT_A, a_deep.as_str()),
                    (UNIT_B, b_deep.as_str()),
                    (UNIT_B, b_empty.as_str()),
                ],
                "    echo tar >>\"$S/tar\"",
            )),
        );
        let (o, dest) = twin_run(&h);
        assert_eq!(o.code, 1, "the first run: {}", o.all());
        let blist = dest.join(UNIT_B).join(".tapectl-damaged-files.txt");
        let rows = damaged_rows(&std::fs::read_to_string(&blist).ok());
        assert_eq!(rows.len(), 2, "the first run: {}", o.all());
        assert!(
            dest.join(UNIT_A)
                .join(".tapectl-damaged-files.txt")
                .exists(),
            "{}",
            o.all()
        );
        if header {
            let text = std::fs::read_to_string(&blist).unwrap();
            std::fs::write(&blist, format!("{}\n", text.lines().next().unwrap())).unwrap();
        } else {
            let p = dest.join(UNIT_B).join(&b_empty);
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o644))
                .unwrap();
            let bytes = &unit_files(t, UNIT_B)
                .iter()
                .find(|(n, _)| *n == b_empty)
                .unwrap()
                .1;
            std::fs::write(&p, bytes).unwrap();
        }
        h.link_tool("tar", &real_tar);
        (h, dest)
    };
    let second = |h: &Heir, dest: &Path| {
        let args = twin_args(h, dest);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        h.run(&args)
    };
    let truth = |bad: &mut Vec<String>, o: &heir::Out, dest: &Path, what: &str| {
        let all = o.all();
        leg(bad, o.code == 0, what, &all);
        leg(bad, !all.contains("FATAL"), what, &all);
        leg(bad, o.stdout.contains("RESTORE COMPLETE"), what, &all);
        for u in [UNIT_A, UNIT_B] {
            let list = dest.join(u).join(".tapectl-damaged-files.txt");
            leg(
                bad,
                !list.exists(),
                what,
                &format!(
                    "{u} keeps a list: {:?}",
                    std::fs::read_to_string(&list).unwrap_or_default()
                ),
            );
            let got = heir::tree(&dest.join(u));
            for (path, bytes) in unit_files(t, u) {
                leg(
                    bad,
                    got.get(path) == Some(bytes),
                    what,
                    &format!("{u}/{path} is not whole"),
                );
            }
        }
    };
    let mut bad = Vec::new();
    // The control.
    let (h, dest) = first(false);
    let o = second(&h, &dest);
    truth(&mut bad, &o, &dest, "control");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    let probe = format!(
        r#"      chmod 444 "$w/{l}"
      if ( : >>"$w/{l}" ) 2>/dev/null; then echo {l} >>"$FAKE_TAPE/no-bite"; else echo {l} >>"$FAKE_TAPE/acted"; fi"#,
        l = work::LISTED_PATHS
    );
    let legs = 5;
    // listed.paths unwritable: the truth.
    let what = "listed.paths unwritable";
    let (h, dest) = first(false);
    let cont = faults::continuing(&dest, &probe);
    h.inject(&cont);
    let o = second(&h, &dest);
    bit_leg(&mut bad, &h, what);
    leg(
        &mut bad,
        h.fired(cont.name()) > 0,
        what,
        "the fault never acted",
    );
    truth(&mut bad, &o, &dest, what);
    // The list names no path: the truth.
    let what = "the later unit's list names no path";
    let (h, dest) = first(true);
    let o = second(&h, &dest);
    truth(&mut bad, &o, &dest, what);
    // sed ends 4, grep ends 2, rm cannot remove listed.paths: the FATAL.
    for (what, fault, words) in [
        (
            "sed ends 4 on the list",
            faults::armed(
                site::UNIT_LIST_PATHS,
                "    rm -f \"$FAKE_TAPE/sed.armed\"\n    exit 4",
            ),
            "FATAL: could not write the list of the paths the damaged-file list names: ",
        ),
        (
            "grep ends 2 on the list",
            faults::armed(
                site::NONEMPTY_PIPED,
                "    rm -f \"$FAKE_TAPE/grep.armed\"\n    cat >/dev/null\n    exit 2",
            ),
            "FATAL: could not write the list of the paths the damaged-file list names: ",
        ),
        (
            "rm cannot remove listed.paths",
            faults::refusing_rm(work::LISTED_PATHS),
            "FATAL: could not remove a list the unit before left: ",
        ),
    ] {
        let (h, dest) = first(false);
        let blist = dest.join(UNIT_B).join(".tapectl-damaged-files.txt");
        let before = std::fs::read_to_string(&blist).unwrap();
        let tool = fault.tool();
        h.inject(&faults::continuing(
            &dest,
            &format!("      : >\"$FAKE_TAPE/{tool}.armed\""),
        ));
        h.inject(&fault);
        let o = second(&h, &dest);
        let all = o.all();
        leg(
            &mut bad,
            !state_mark(&h, "acted").is_empty(),
            what,
            "the stand-in did not act",
        );
        leg(
            &mut bad,
            h.fired(fault.name()) > 0,
            what,
            "the fault never acted",
        );
        leg(&mut bad, o.code == 1, what, &all);
        let fatal = o
            .stderr
            .lines()
            .find(|l| l.starts_with("FATAL"))
            .unwrap_or_default();
        leg(
            &mut bad,
            fatal.starts_with(words)
                && fatal.ends_with("/listed.paths")
                && o.stderr.contains("cannot take it"),
            what,
            &format!("not this FATAL ({words}): {all}"),
        );
        leg(
            &mut bad,
            !o.stdout.contains("RESTORE COMPLETE") && !o.stdout.contains("RESTORE INCOMPLETE"),
            what,
            &all,
        );
        leg(
            &mut bad,
            std::fs::read_to_string(&blist).unwrap_or_default() == before,
            what,
            "the later unit's list was written",
        );
    }
    assert!(
        bad.is_empty(),
        "{} failure(s) over {legs} leg(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

// ---- #611 K4(d): a dangling link among the check's lists ----

/// #611 K4(d) (ADR-0012 item 313): a dangling symbolic link named
/// `check.fast` or `check.out`, pointing outside the work directory, planted
/// between the two units' checks, is removed with the rest of the check's
/// lists: the verdict is the truth, and nothing is made at the link's
/// target (a list written through it would be).
#[test]
fn a_dangling_link_named_as_a_check_list_makes_nothing_at_its_target() {
    let mut bad = Vec::new();
    let mut legs = 0;
    for pieces in [1usize, 4] {
        let n = twin_control(pieces);
        for name in [work::CHECK_FAST, work::CHECK_OUT] {
            legs += 1;
            let what = format!("{name}, {pieces} piece(s)");
            let act = faults::dangling_link(
                name,
                &format!("outside.{name}"),
                &format!(" && echo {name} >>\"$S/acted\""),
            );
            let h = twin_heir(pieces, Some(&twin_tar(&act)));
            let (o, dest) = twin_run(&h);
            leg(
                &mut bad,
                !state_mark(&h, "acted").is_empty(),
                &what,
                "the stand-in did not act",
            );
            let r = std::panic::catch_unwind(|| assert_twin_truth(&o, &dest, n, &what));
            leg(&mut bad, r.is_ok(), &what, "not the truth (above)");
            leg(
                &mut bad,
                !h.root
                    .path()
                    .join("state")
                    .join(format!("outside.{name}"))
                    .exists(),
                &what,
                "a file was made at the link's target",
            );
        }
    }
    assert!(
        bad.is_empty(),
        "{} failure(s) over {legs} leg(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// #611 K4(d) (ADR-0012 item 313): the check's still-there test takes a
/// symbolic link for a list still there (`[ -L ]`; `[ -e ]` follows a link
/// and says a dangling one is not there): with the work directory made
/// read-only and a dangling link `check.x` in it, `rm` cannot remove it, and
/// the check ends the run with the FATAL that says so, before any list is
/// written; nothing is made at the link's target.
#[test]
fn a_dangling_link_the_check_cannot_remove_ends_the_run() {
    for pieces in [1usize, 4] {
        let what = format!("{pieces} piece(s)");
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let table = g3_tree(root, 5, 5, &[2]);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let outside = root.join("outside.x");
        let pre = format!(
            r#": >"$WORK/failed"
ln -s "{}" "$WORK/check.x"
chmod 555 "$WORK"
if ( : >"$WORK/bite.probe" ) 2>/dev/null; then echo NO-BITE >&2; fi"#,
            outside.display()
        );
        let o = file_check_run(root, &table, pieces, "w", &bin, &pre);
        let out = String::from_utf8_lossy(&o.stdout);
        let err = String::from_utf8_lossy(&o.stderr);
        std::fs::set_permissions(
            root.join("w"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        assert!(
            !err.contains("NO-BITE"),
            "{what}: the read-only work directory did not bite (uid 0?): this test cannot run here"
        );
        assert!(
            std::fs::symlink_metadata(root.join("w").join("check.x")).is_ok(),
            "{what}: the link was removed: {err}"
        );
        assert!(!out.contains("rows="), "{what}: a verdict: {out}\n{err}");
        assert_eq!(o.status.code(), Some(1), "{what}: {out}\n{err}");
        let fatal = err
            .lines()
            .find(|l| l.starts_with("FATAL"))
            .unwrap_or_default();
        assert!(
            fatal.starts_with(
                "FATAL: the per-file check could not remove a list an earlier check left: "
            ) && fatal.ends_with("/check.x")
                && err.contains("cannot take it"),
            "{what}: {err}"
        );
        assert!(!outside.exists(), "{what}");
    }
}

// ---- #611's older faults (ADR-0012 item 324): every list is this unit's own ----

const A_DEEP: &str = "inner/alpha-unit-deep.dat";
const B_EMPTY: &str = "empty";

/// `twins()` restored once with a damaged file in each unit (the later unit
/// two), so that each unit's directory holds its damaged-file list; the
/// host's tar is then put back for the run under test.
fn twins_with_lists() -> (Heir, std::path::PathBuf) {
    let b_deep = twin_victim();
    let h = twin_heir(
        1,
        Some(&twins_tar(
            &[
                (UNIT_A, A_DEEP),
                (UNIT_B, b_deep.as_str()),
                (UNIT_B, B_EMPTY),
            ],
            "    :",
        )),
    );
    let (o, dest) = twin_run(&h);
    assert_eq!(o.code, 1, "the first run: {}", o.all());
    let rows = |u: &str| {
        damaged_rows(&std::fs::read_to_string(dest.join(u).join(".tapectl-damaged-files.txt")).ok())
    };
    assert_eq!(rows(UNIT_A), vec![A_DEEP.to_string()], "{}", o.all());
    assert_eq!(rows(UNIT_B).len(), 2, "{}", o.all());
    h.link_tool("tar", &heir::host_tool("tar").unwrap());
    (h, dest)
}

/// The continuation of `twins_with_lists()`, with `--no-file-check` when `nfc`.
fn twin_continue(h: &Heir, dest: &Path, nfc: bool) -> heir::Out {
    let mut args = twin_args(h, dest);
    if nfc {
        args.push("--no-file-check".into());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    h.run(&args)
}

/// The later unit's damaged-file list of a `twins()` restore into `dest`,
/// and its text now.
fn b_list(dest: &Path) -> (std::path::PathBuf, String) {
    let p = dest.join(UNIT_B).join(".tapectl-damaged-files.txt");
    let text = std::fs::read_to_string(&p).unwrap_or_default();
    (p, text)
}

/// A leg that must end with the work directory's FATAL whose first line
/// starts with `words` and ends with `list`, give no verdict, and leave the
/// later unit's damaged-file list as it was (`before`, from [`b_list`]).
fn fatal_leg(
    bad: &mut Vec<String>,
    h: &Heir,
    o: &heir::Out,
    before: &(std::path::PathBuf, String),
    what: &str,
    words: &str,
    list: &str,
) {
    let all = o.all();
    leg(
        bad,
        !state_mark(h, "acted").is_empty(),
        what,
        "the stand-in did not act",
    );
    leg(bad, !h.fired_any().is_empty(), what, "no fault acted");
    leg(bad, o.code == 1, what, &all);
    let fatal = o
        .stderr
        .lines()
        .find(|l| l.starts_with("FATAL"))
        .unwrap_or_default();
    leg(
        bad,
        fatal.starts_with(words) && fatal.ends_with(list) && o.stderr.contains("cannot take it"),
        what,
        &format!("not this FATAL ({words}...{list}): {all}"),
    );
    leg(
        bad,
        !o.stdout.contains("RESTORE COMPLETE") && !o.stdout.contains("RESTORE INCOMPLETE"),
        what,
        &format!("a verdict: {all}"),
    );
    let now = std::fs::read_to_string(&before.0).unwrap_or_default();
    leg(
        bad,
        now == before.1,
        what,
        &format!("the later unit's list was written: {now:?}"),
    );
}

const COUNT_WORDS: &str = "FATAL: could not count the paths the damaged-file list names: ";
const NAMES_WORDS: &str =
    "FATAL: could not write the list of the paths the damaged-file list names: ";
const REMOVAL_WORDS: &str = "FATAL: could not remove a list the unit before left: ";

/// #611 (ADR-0012 items 313, 324): `merge_damaged_list` wrote `list.old`,
/// `list.kept` and `list.new` in the one work directory of the run, with
/// `set -e` off in it and no check: where the open of one failed, the list
/// the unit before left was read in its place, and the paths of the unit
/// before landed on this unit's damaged-file list (or its own were lost).
/// Two units continued in one run under `--no-file-check` (no path leaves a
/// list: the truth keeps each unit's own paths on its own list). Each of the
/// three lists the earlier unit left is made readable but not writable just
/// before the later unit's turn: each is removed and written again, and the
/// outcome is the truth.
#[test]
fn a_merged_damaged_file_list_is_never_the_unit_befores() {
    let (h, dest) = twins_with_lists();
    let o = twin_continue(&h, &dest, true);
    let truth = twin_outcome(&o, &dest);
    assert_eq!(truth.0, 1, "control: {}", o.all());
    assert!(!o.all().contains("FATAL"), "control: {}", o.all());
    assert_eq!(
        damaged_rows(&truth.2[0]),
        vec![A_DEEP.to_string()],
        "control"
    );
    assert_eq!(
        damaged_rows(&truth.2[1]).len(),
        2,
        "control: {:?}",
        truth.2[1]
    );
    assert!(
        !damaged_rows(&truth.2[1]).contains(&A_DEEP.to_string()),
        "control"
    );
    let mut bad = Vec::new();
    let names = [work::LIST_OLD, work::LIST_KEPT, work::LIST_NEW];
    for name in names {
        let what = format!("{name} unwritable");
        let (h, dest) = twins_with_lists();
        h.inject(&faults::nth_call(
            site::LATER_FIRST_SED,
            &faults::unwritable(&[name]),
        ));
        let o = twin_continue(&h, &dest, true);
        bit_leg(&mut bad, &h, &what);
        leg(&mut bad, !o.all().contains("FATAL"), &what, &o.all());
        let got = twin_outcome(&o, &dest);
        leg(
            &mut bad,
            got == truth,
            &what,
            &format!("not the truth:\n  got {got:?}\n  truth {truth:?}"),
        );
    }
    assert!(
        bad.is_empty(),
        "{} failure(s) over {} leg(s):\n{}",
        bad.len(),
        names.len(),
        bad.join("\n")
    );
}

/// #611 (ADR-0012 items 313, 324): where a list of `merge_damaged_list`
/// cannot be removed before it is written, or a tool ends non-zero while it
/// writes one, the run ends with the work directory's FATAL naming that list,
/// and the later unit's damaged-file list is left as it was: `rm` cannot
/// remove each of the three; `sed` ends 4 and grep ends 2 on the later unit's
/// list (no status of grep's but 1 is let through), as it is read before tar
/// runs and as what is left on it is counted; `cat` ends 1 on
/// `list.old` and `sort` ends 2 (each under `--no-file-check`); the awk that
/// keeps the paths ends 2 (with the check). The list that keeps the paths is
/// written once and counted once for each unit (write_held), so the later
/// unit's write is the third call of `cat` or of that awk; so is each list of
/// the damaged-file list's paths (the later unit's is the first `sed` on its
/// list, and the fourth grep of the run). A list that names no
/// path (grep's 1, the one status let through) is the truth.
#[test]
fn a_merged_list_that_cannot_be_made_anew_ends_the_run() {
    let kept = "FATAL: could not write the list of the paths the damaged-file list keeps: ";
    let merged = "FATAL: could not write the merged damaged-file list: ";
    // (case, --no-file-check, stand-in, words, list)
    type Case<'a> = (&'a str, bool, Fault, &'a str, &'a str);
    let cases: Vec<Case> = vec![
        (
            "rm cannot remove list.old",
            true,
            faults::nth_call(site::LATER_RM_LIST_OLD, "    exit 1"),
            REMOVAL_WORDS,
            "/list.old",
        ),
        (
            "rm cannot remove list.kept",
            true,
            faults::nth_call(site::LATER_RM_LIST_KEPT, "    exit 1"),
            REMOVAL_WORDS,
            "/list.kept",
        ),
        (
            "rm cannot remove list.new",
            true,
            faults::nth_call(site::LATER_RM_LIST_NEW, "    exit 1"),
            REMOVAL_WORDS,
            "/list.new",
        ),
        (
            "sed ends 4 on the later unit's list",
            true,
            faults::nth_call(site::LATER_MERGE_SED, "    exit 4"),
            NAMES_WORDS,
            "/list.old",
        ),
        (
            "grep ends 2 on the later unit's list",
            true,
            faults::nth_call(site::LATER_MERGE_GREP, "    cat >/dev/null\n    exit 2"),
            NAMES_WORDS,
            "/list.old",
        ),
        (
            "sed ends 4 as what is left on the list is counted",
            true,
            faults::nth_call(site::LATER_LEFT_SED, "    exit 4"),
            COUNT_WORDS,
            "status 4",
        ),
        (
            "grep ends 2 as what is left on the list is counted",
            true,
            faults::nth_call(site::LATER_LEFT_GREP, "    cat >/dev/null\n    exit 2"),
            COUNT_WORDS,
            "status 1",
        ),
        (
            "cat ends 1 on list.old",
            true,
            faults::nth_call(site::LATER_CAT_LIST_OLD, "    exit 1"),
            kept,
            "/list.kept",
        ),
        (
            "sort ends 2 on list.kept",
            true,
            faults::nth_call(site::LATER_SORT_LIST_KEPT, "    exit 2"),
            merged,
            "/list.new",
        ),
        (
            "the awk that keeps the paths ends 2",
            false,
            faults::nth_call(site::LATER_KEPT_PATHS, "    exit 2"),
            kept,
            "/list.kept",
        ),
    ];
    let mut bad = Vec::new();
    let legs = cases.len() + 1;
    for (what, nfc, fault, words, list) in cases {
        let (h, dest) = twins_with_lists();
        let before = b_list(&dest);
        h.inject(&fault);
        let o = twin_continue(&h, &dest, nfc);
        fatal_leg(&mut bad, &h, &o, &before, what, words, list);
    }
    // The later unit's list names no path: grep's 1 is let through, and the
    // list (the merge keeps nothing and adds nothing) is removed.
    let what = "the later unit's list names no path";
    let (h, dest) = twins_with_lists();
    let blist = dest.join(UNIT_B).join(".tapectl-damaged-files.txt");
    let text = std::fs::read_to_string(&blist).unwrap();
    std::fs::write(&blist, format!("{}\n", text.lines().next().unwrap())).unwrap();
    let o = twin_continue(&h, &dest, false);
    let all = o.all();
    leg(&mut bad, !all.contains("FATAL"), what, &all);
    leg(&mut bad, o.code == 0, what, &all);
    leg(&mut bad, o.stdout.contains("RESTORE COMPLETE"), what, &all);
    leg(
        &mut bad,
        !blist.exists(),
        what,
        "the later unit's list is kept",
    );
    assert!(
        bad.is_empty(),
        "{} failure(s) over {legs} leg(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// #611 (ADR-0012 items 313, 324): a continuation under `--no-file-check`
/// feeds every path the unit's damaged-file list names. A `sed | grep` behind
/// a `|| true` (grep ends 1 when the list names no path) that failed left the
/// list read short, and the run counted none of its paths. Now `sed` ending 4
/// or grep ending 2 on the later unit's list ends the run with the work
/// directory's FATAL naming `list.old`; a list that names no path (grep's 1)
/// is kept, as before. Each list is written and counted (write_held): the later
/// unit's read is the fourth grep of the run.
#[test]
fn a_continued_units_list_read_short_under_no_file_check_ends_the_run() {
    let mut bad = Vec::new();
    for (what, fault) in [
        (
            "sed ends 4",
            faults::nth_call(site::LATER_FIRST_SED, "    exit 4"),
        ),
        (
            "grep ends 2",
            faults::nth_call(site::LATER_NFC_GREP, "    cat >/dev/null\n    exit 2"),
        ),
    ] {
        let (h, dest) = twins_with_lists();
        let before = b_list(&dest);
        h.inject(&fault);
        let o = twin_continue(&h, &dest, true);
        fatal_leg(&mut bad, &h, &o, &before, what, NAMES_WORDS, "/list.old");
    }
    // A list that names no path: the note, the list kept.
    let what = "the later unit's list names no path";
    let (h, dest) = twins_with_lists();
    let blist = dest.join(UNIT_B).join(".tapectl-damaged-files.txt");
    let text = std::fs::read_to_string(&blist).unwrap();
    std::fs::write(&blist, format!("{}\n", text.lines().next().unwrap())).unwrap();
    let o = twin_continue(&h, &dest, true);
    let all = o.all();
    leg(&mut bad, !all.contains("FATAL"), what, &all);
    leg(
        &mut bad,
        all.contains("names no path to restore: it is kept"),
        what,
        &all,
    );
    leg(
        &mut bad,
        blist.exists(),
        what,
        "the later unit's list was removed",
    );
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// #611 (ADR-0012 items 313, 324): `--paths-from` read the list's paths into
/// `want.paths` by `sed | grep` behind a `|| true` (grep ends 1 when the list
/// names no path): where its open failed, or `sed` failed, the repair said
/// the list names no path and RESTORE COMPLETE, the damaged file still
/// damaged and still listed. Now each ends the run with the work directory's
/// FATAL naming `want.paths`: the open fails (an empty `want.paths` left
/// unwritable), `sed` ends 4, grep ends 2. The control: the repair of the
/// later unit's list restores its two files (the truth); a list that names
/// no path is "nothing to restore", as before.
#[test]
fn a_repair_list_read_short_ends_the_run() {
    let repair = |h: &Heir, dest: &Path| {
        let to = dest.join(UNIT_B);
        let list = to.join(".tapectl-damaged-files.txt");
        let ke = key(h, Who::Escrow);
        let o = h.run(&[
            "--restore",
            "--key",
            &ke,
            "--paths-from",
            dest_str(&list),
            "--to",
            dest_str(&to),
        ]);
        (o, list)
    };
    let (h, dest) = twins_with_lists();
    let (o, list) = repair(&h, &dest);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE"),
        "control: {}",
        o.all()
    );
    assert!(!list.exists(), "control: {}", o.all());
    let mut bad = Vec::new();
    for (what, fault) in [
        ("want.paths cannot be opened", faults::want_paths_planted()),
        (
            "sed ends 4",
            faults::nth_call(site::REPAIR_SED, "    exit 4"),
        ),
        (
            "grep ends 2",
            faults::nth_call(site::REPAIR_GREP, "    cat >/dev/null\n    exit 2"),
        ),
    ] {
        let (h, dest) = twins_with_lists();
        let before = b_list(&dest);
        h.inject(&fault);
        let (o, _) = repair(&h, &dest);
        leg(
            &mut bad,
            state_mark(&h, "no-bite").is_empty(),
            what,
            "the permission change did not bite (uid 0?): this test cannot run here",
        );
        fatal_leg(&mut bad, &h, &o, &before, what, NAMES_WORDS, "/want.paths");
    }
    let what = "a list that names no path";
    let (h, dest) = twins_with_lists();
    let blist = dest.join(UNIT_B).join(".tapectl-damaged-files.txt");
    let text = std::fs::read_to_string(&blist).unwrap();
    std::fs::write(&blist, format!("{}\n", text.lines().next().unwrap())).unwrap();
    let (o, _) = repair(&h, &dest);
    let all = o.all();
    leg(&mut bad, o.code == 0 && !all.contains("FATAL"), what, &all);
    leg(
        &mut bad,
        o.stdout
            .contains("The damaged-file list names no path: nothing to restore."),
        what,
        &all,
    );
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// #611 (ADR-0012 items 313, 324): a path restore lists the member whose
/// slice is bad in `left.out` by an append inside `feed_members`, whose
/// caller lets it end non-zero (`|| true`, so `set -e` is off in it): where
/// the append failed, the member was not listed, and under
/// `--no-file-check` (nothing else lists it) the run said RESTORE COMPLETE
/// with the file missing. Every slice of the later unit is bad; `left.out`
/// is made readable but not writable just before the member is fed. Now the
/// run ends with the work directory's FATAL naming `left.out`.
#[test]
fn a_lost_append_to_the_paths_left_out_ends_the_run() {
    let t = twins();
    let victim = twin_victim();
    let run = |h: &Heir| {
        let na = unit_slices(t, UNIT_A);
        for p in &t.slice_positions()[na..] {
            h.flip(*p, 200);
        }
        let to = h.dest("out");
        let ke = key(h, Who::Escrow);
        let o = h.run(&[
            "--restore",
            "--key",
            &ke,
            "--unit",
            UNIT_B,
            "--path",
            &victim,
            "--no-file-check",
            "--to",
            dest_str(&to),
        ]);
        (o, to)
    };
    let h = Heir::of(t);
    let (o, to) = run(&h);
    assert_eq!(o.code, 1, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE INCOMPLETE: 1 path(s)"),
        "control: {}",
        o.all()
    );
    assert_eq!(damaged_list(&to), vec![victim.clone()], "control");
    let h = Heir::of(t);
    let fault = faults::nth_call(
        site::FIRST_LEFT_OUT_APPEND,
        &faults::unwritable(&[work::LEFT_OUT]),
    );
    h.inject(&fault);
    let (o, _) = run(&h);
    let all = o.all();
    assert_bit(&h, "left.out");
    h.assert_fired(&fault, "left.out");
    assert_eq!(o.code, 1, "{all}");
    let fatal = o
        .stderr
        .lines()
        .find(|l| l.starts_with("FATAL"))
        .unwrap_or_default();
    assert!(
        fatal.starts_with("FATAL: could not add to the list of the paths left out: ")
            && fatal.ends_with("/left.out")
            && o.stderr.contains("cannot take it"),
        "{all}"
    );
    assert!(!o.stdout.contains("RESTORE "), "{all}");
}

/// #611 K2 (ADR-0012 items 313, 324): BusyBox awk ends 0 after a failed
/// write, so the list of the paths in the slices left out could be cut short
/// with no status to show it: a member of a slice left out was then not
/// listed, or listed under a name that is not its own. The list's lines are
/// now held to the same selection counted through a pipe. A stand-in awk
/// cuts the later unit's list and ends 0: inside its last row (its newline
/// lost) and at the start of its last row (the row lost). Each ends the run
/// with the work directory's FATAL; the stand-in that cuts nothing gives the
/// truth.
#[test]
fn a_list_of_the_paths_left_out_cut_short_by_an_awk_that_ends_0_ends_the_run() {
    let control = twin_heir(1, Some(&twins_tar(&[], "    :")));
    leave_out_first_slice(&control, UNIT_B);
    let (o, dest) = twin_run(&control);
    let truth = twin_outcome(&o, &dest);
    assert_eq!(truth.0, 1, "control: {}", o.all());
    assert!(
        damaged_rows(&truth.2[1]).contains(&"inner".to_string()),
        "control: {:?}",
        truth.2[1]
    );
    let mut bad = Vec::new();
    for (what, keep) in [
        ("cut inside its last row", "L - 1"),
        ("its last row lost", "0"),
        ("nothing cut", "L"),
    ] {
        let h = twin_heir(1, Some(&twins_tar(&[], "    :")));
        leave_out_first_slice(&h, UNIT_B);
        let cut = faults::cut_last_row(
            site::LEFT_OUT_MEMBERS,
            when::LEFT_OUT_LISTED_ONCE,
            "$FAKE_TAPE/awk.cut",
            keep,
            0,
        );
        h.inject(&cut);
        let (o, dest) = twin_run(&h);
        leg(
            &mut bad,
            h.fired(cut.name()) > 0,
            what,
            "the cut never acted",
        );
        let all = o.all();
        leg(
            &mut bad,
            !state_mark(&h, "awk.cut").is_empty(),
            what,
            "the stand-in did not act",
        );
        if keep == "L" {
            leg(&mut bad, twin_outcome(&o, &dest) == truth, what, &all);
            continue;
        }
        let fatal = o
            .stderr
            .lines()
            .find(|l| l.starts_with("FATAL"))
            .unwrap_or_default();
        leg(&mut bad, o.code == 1, what, &all);
        leg(
            &mut bad,
            fatal.starts_with(
                "FATAL: the list of the paths in the slices left out was cut short in the work directory: ",
            ) && o.stderr.contains("cannot take it"),
            what,
            &all,
        );
        leg(&mut bad, !o.stdout.contains("RESTORE "), what, &all);
        leg(
            &mut bad,
            !dest
                .join(UNIT_B)
                .join(".tapectl-damaged-files.txt")
                .exists(),
            what,
            "a damaged-file list for the later unit",
        );
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// #611 (ADR-0012 items 313, 324): a later slice of a long member whose
/// first slice is not on the cartridge is added to `absent.slices` by
/// `absent_follows`, inside the feed (`|| true`, `set -e` off): a lost append
/// dropped it from the words that say which slices are not on this
/// cartridge. A start on the third tape of `span3()`, answered `done`: the
/// file of slices 2 to 4 is not here. `absent.slices` is made readable but
/// not writable as `absent_follows` reads it for slice 3, and writable again
/// as it reads it for slice 4 (so that only slice 3's append can fail, and
/// no later append stands in for its check); the run ends with the work
/// directory's FATAL naming it.
#[test]
fn a_lost_append_for_a_long_members_later_slice_ends_the_run() {
    let t = span3();
    let h = Heir::of_series(&[&t[2], &t[0], &t[1]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |_, _| Some("done".to_string()));
    assert_eq!(o.code, 1, "control: {}", o.all());
    assert!(
        o.stdout
            .contains("NOT ON THIS CARTRIDGE: slices 1-5 of 8 of unit"),
        "control: {}",
        o.all()
    );
    let h = Heir::of_series(&[&t[2], &t[0], &t[1]]);
    let fault = faults::absent_slices_locked_once();
    h.inject(&fault);
    let dest = h.dest("out");
    let o = h.run_prompted(&restore_all(&ka, &dest), |_, _| Some("done".to_string()));
    let all = o.all();
    assert_bit(&h, "absent.slices");
    h.assert_fired(&fault, "absent.slices");
    assert_eq!(o.code, 1, "{all}");
    let fatal = all
        .lines()
        .find(|l| l.starts_with("FATAL"))
        .unwrap_or_default();
    assert!(
        fatal.starts_with("FATAL: could not add to the list of the slices not on this cartridge: ")
            && fatal.ends_with("/absent.slices")
            && all.contains("cannot take it"),
        "{all}"
    );
    assert!(!all.contains("RESTORE "), "{all}");
}

// ---- round 2 (ADR-0012 item 324, the CTO's ruling of 2026-12-01): every list
// an awk writes is held to a count where one is known ----

/// The FATAL line of a run, or "".
fn fatal_of(o: &heir::Out) -> String {
    o.all()
        .lines()
        .find(|l| l.starts_with("FATAL"))
        .unwrap_or_default()
        .to_string()
}

/// A leg that must end with die_io's FATAL starting with `words`, exit 1,
/// and give no RESTORE verdict.
fn io_fatal_leg(bad: &mut Vec<String>, h: &Heir, o: &heir::Out, what: &str, words: &str) {
    let all = o.all();
    leg(
        bad,
        !state_mark(h, "acted").is_empty(),
        what,
        "the stand-in did not act",
    );
    leg(bad, !h.fired_any().is_empty(), what, "no fault acted");
    leg(bad, o.code == 1, what, &format!("exit {}: {all}", o.code));
    leg(
        bad,
        fatal_of(o).starts_with(words) && all.contains("cannot take it"),
        what,
        &format!("not this FATAL ({words}...): {all}"),
    );
    leg(
        bad,
        !o.stdout.contains("RESTORE COMPLETE") && !o.stdout.contains("RESTORE INCOMPLETE"),
        what,
        &format!("a verdict: {all}"),
    );
}

/// Round 2, L1: the count of the list of the paths in the slices left out
/// (the second pass of `members_in_slices`, through a pipe) had no guard: an
/// awk that ended 2 there, or was killed, ended the run with a bare status 2
/// or 137 under `set -e`, and no FATAL said why. Now each ends with die_io's
/// FATAL.
#[test]
fn a_count_of_the_paths_left_out_that_fails_ends_the_run_with_the_fatal() {
    let mut bad = Vec::new();
    for (what, body) in [
        ("the count's awk ends 2", "    exit 2"),
        ("the count's awk is killed", "    kill -9 $$"),
    ] {
        let h = twin_heir(1, None);
        leave_out_first_slice(&h, UNIT_B);
        h.inject(&faults::when_called(
            site::LEFT_OUT_MEMBERS,
            when::LEFT_OUT_COUNT,
            body,
        ));
        let (o, _) = twin_run(&h);
        io_fatal_leg(
            &mut bad,
            &h,
            &o,
            what,
            "FATAL: could not count what belongs in the list of the paths in the slices left out: ",
        );
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// The later unit's directory of `twins_with_lists()` and a path restore of
/// `paths` into it, with the check (`--overwrite`: the named file is there).
fn path_into_list(h: &Heir, dest: &Path, paths: &[&str]) -> heir::Out {
    let to = dest.join(UNIT_B);
    let ke = key(h, Who::Escrow);
    let mut args = vec![
        "--restore".to_string(),
        "--key".into(),
        ke,
        "--unit".into(),
        UNIT_B.into(),
        "--overwrite".into(),
        "--to".into(),
        dest_str(&to).into(),
    ];
    for p in paths {
        args.push("--path".into());
        args.push((*p).into());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    h.run(&args)
}

/// Round 2, M1 (OLDER): BusyBox awk ends 0 after a refused write, and the
/// list of the paths a damaged-file list keeps (`list.kept`, the paths this
/// run did not name) is written by awk. A path restore of one listed file,
/// with the check, into a directory whose list names two: where the write
/// of `list.kept` was lost, the list was removed while the other listed file
/// is still damaged, and the run said RESTORE COMPLETE. Now the list is held
/// to the same selection counted through a pipe: the run ends with die_io's
/// FATAL and the list is left as it was. Legs: a stand-in that loses the
/// write and ends 0; BusyBox awk itself with only that write refused (where
/// the host has busybox). The control: the sound run keeps the other file on
/// the list.
#[test]
fn a_kept_list_lost_by_an_awk_that_ends_0_never_removes_the_damaged_file_list() {
    let deep = twin_victim();
    let (h, dest) = twins_with_lists();
    let o = path_into_list(&h, &dest, &[B_EMPTY]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE"),
        "control: {}",
        o.all()
    );
    assert_eq!(
        damaged_rows(&std::fs::read_to_string(b_list(&dest).0).ok()),
        vec![deep.clone()],
        "control: {}",
        o.all()
    );
    let mut legs: Vec<(&str, Fault)> = vec![(
        "the write of list.kept lost, awk ends 0",
        faults::when_called(site::KEPT_PATHS, when::WRITE, act::LOST_WRITE),
    )];
    if let Some(bb) = heir::host_tool("busybox") {
        legs.push((
            "BusyBox awk, the write of list.kept refused",
            faults::busybox_awk_refusing(&bb, site::KEPT_PATHS),
        ));
    } else {
        eprintln!("no busybox on this host: the BusyBox leg is not run");
    }
    let mut bad = Vec::new();
    for (what, fault) in legs {
        let (h, dest) = twins_with_lists();
        let before = b_list(&dest);
        h.inject(&fault);
        let o = path_into_list(&h, &dest, &[B_EMPTY]);
        io_fatal_leg(
            &mut bad,
            &h,
            &o,
            what,
            "FATAL: the list of the paths the damaged-file list keeps was cut short in the work directory: ",
        );
        let now = std::fs::read_to_string(&before.0).unwrap_or_default();
        leg(
            &mut bad,
            now == before.1,
            what,
            &format!("the damaged-file list was changed: {now:?}"),
        );
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Every entry under `dir` (files, folders, links), by relative path.
fn entries(dir: &Path) -> std::collections::BTreeSet<String> {
    fn walk(base: &Path, d: &Path, out: &mut std::collections::BTreeSet<String>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            if rel.starts_with(".tapectl") {
                continue;
            }
            out.insert(rel);
            if std::fs::symlink_metadata(&p).unwrap().is_dir() {
                walk(base, &p, out);
            }
        }
    }
    let mut out = std::collections::BTreeSet::new();
    walk(dir, dir, &mut out);
    out
}

/// The continuation of the later unit alone, into its own directory.
fn continue_b(h: &Heir, dest: &Path) -> heir::Out {
    let to = dest.join(UNIT_B);
    let ke = key(h, Who::Escrow);
    h.run(&[
        "--restore",
        "--key",
        &ke,
        "--unit",
        UNIT_B,
        "--to",
        dest_str(&to),
    ])
}

/// Round 2 (OLDER): a continuation lists the unit's folders, links and
/// special files in `other.rows` by awk, and wants each that is not there.
/// Where BusyBox awk lost that write and ended 0, a link the first run left
/// out was never wanted, passed as "present", left the list, and the run
/// said RESTORE COMPLETE without it. The first run leaves the later unit's
/// first slice out (its root, its folder and its link are on the list); the
/// continuation reads a sound copy. Now the list is held to its count: the
/// FATAL. The control: the continuation restores every entry.
#[test]
fn a_list_of_the_other_rows_lost_by_an_awk_that_ends_0_ends_the_run() {
    let first = || {
        let h = twin_heir(1, None);
        leave_out_first_slice(&h, UNIT_B);
        let (o, dest) = twin_run(&h);
        assert_eq!(o.code, 1, "the first run: {}", o.all());
        assert!(b_list(&dest).0.exists(), "the first run: {}", o.all());
        // The second run reads the slice as written.
        leave_out_first_slice(&h, UNIT_B);
        (h, dest)
    };
    let sound = twin_heir(1, None);
    let (o, whole) = twin_run(&sound);
    assert_eq!(o.code, 0, "{}", o.all());
    let want = entries(&whole.join(UNIT_B));
    let (h, dest) = first();
    assert_ne!(
        entries(&dest.join(UNIT_B)),
        want,
        "the first run left entries out"
    );
    let o = continue_b(&h, &dest);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE"),
        "control: {}",
        o.all()
    );
    assert_eq!(entries(&dest.join(UNIT_B)), want, "control: {}", o.all());
    assert!(!b_list(&dest).0.exists(), "control");
    let mut bad = Vec::new();
    let what = "the write of other.rows lost, awk ends 0";
    let (h, dest) = first();
    h.inject(&faults::when_called(
        site::OTHER_ROWS,
        when::WRITE,
        act::LOST_WRITE,
    ));
    let o = continue_b(&h, &dest);
    io_fatal_leg(
        &mut bad,
        &h,
        &o,
        what,
        "FATAL: the list of the unit's folders, links and special files was cut short in the work directory: ",
    );
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Round 2 (OLDER): with the check, a continuation lists in `passes.paths`
/// (by awk) the listed paths that now pass, which leave the damaged-file
/// list. Where BusyBox awk lost that write and ended 0, a file mended since
/// stayed on the list. The later unit's list names two files; one is mended
/// by hand. Now the list is held to its count: the FATAL. The control: the
/// list is removed, RESTORE COMPLETE.
#[test]
fn a_list_of_the_paths_that_pass_lost_by_an_awk_that_ends_0_ends_the_run() {
    let first = || {
        let (h, dest) = twins_with_lists();
        let p = dest.join(UNIT_B).join(B_EMPTY);
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let bytes = &unit_files(twins(), UNIT_B)
            .iter()
            .find(|(n, _)| n == B_EMPTY)
            .unwrap()
            .1;
        std::fs::write(&p, bytes).unwrap();
        (h, dest)
    };
    let (h, dest) = first();
    let o = continue_b(&h, &dest);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE"),
        "control: {}",
        o.all()
    );
    assert!(!b_list(&dest).0.exists(), "control: {}", o.all());
    let mut bad = Vec::new();
    let what = "the write of passes.paths lost, awk ends 0";
    let (h, dest) = first();
    h.inject(&faults::when_called(
        site::PATHS_THAT_PASS,
        when::WRITE,
        act::LOST_WRITE,
    ));
    let o = continue_b(&h, &dest);
    io_fatal_leg(
        &mut bad,
        &h,
        &o,
        what,
        "FATAL: the list of the listed paths that pass was cut short in the work directory: ",
    );
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Round 2 (OLDER): a path restore resolves the named paths by one awk that
/// writes three lists (`wanted.rows`, `brought.paths`, `missing.paths`) with
/// `print >`. Where BusyBox awk lost those writes and ended 0, a named file
/// was not fed and not checked and the run said RESTORE COMPLETE, or a
/// path not in the table was not refused. Now the three are held to the
/// same selection counted through a pipe: die_io's FATAL. Legs: the rows
/// lost; the missing paths lost (a path not in the table is named); the
/// count's awk ends 2. The controls: the two files restored; the path not
/// in the table refused.
#[test]
fn the_lists_of_the_named_paths_lost_by_an_awk_that_ends_0_end_the_run() {
    let deep = twin_victim();
    let run = |h: &Heir, paths: &[&str]| {
        let to = h.dest("fresh");
        let ke = key(h, Who::Escrow);
        let mut args = vec![
            "--restore".to_string(),
            "--key".into(),
            ke,
            "--unit".into(),
            UNIT_B.into(),
            "--to".into(),
            dest_str(&to).into(),
        ];
        for p in paths {
            args.push("--path".into());
            args.push((*p).into());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        (h.run(&args), to)
    };
    let named = [deep.as_str(), B_EMPTY];
    let h = Heir::of(twins());
    let (o, to) = run(&h, &named);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE"),
        "control: {}",
        o.all()
    );
    assert!(to.join(&deep).is_file() && to.join(B_EMPTY).is_file());
    let h = Heir::of(twins());
    let (o, _) = run(&h, &[deep.as_str(), "no/such/file"]);
    assert_eq!(o.code, 1, "control: {}", o.all());
    assert!(
        fatal_of(&o).starts_with("FATAL: 1 path(s) are not in the file table"),
        "control: {}",
        o.all()
    );
    let short = "FATAL: the lists of the named paths were cut short in the work directory: ";
    let mut bad = Vec::new();
    for (what, paths, when, body, words) in [
        (
            "wanted.rows lost, awk ends 0",
            vec![deep.as_str(), B_EMPTY],
            when::NAMED_WRITE,
            act::lose_output(out::ROWS),
            short,
        ),
        (
            "missing.paths lost, awk ends 0",
            vec![deep.as_str(), "no/such/file"],
            when::NAMED_WRITE,
            act::lose_output(out::MISSING),
            short,
        ),
        (
            "the count's awk ends 2",
            vec![deep.as_str(), B_EMPTY],
            when::NAMED_COUNT,
            "    exit 2".to_string(),
            "FATAL: could not count what belongs in the lists of the named paths: ",
        ),
    ] {
        let h = Heir::of(twins());
        h.inject(&faults::when_called(site::NAMED_PATHS, when, &body));
        let (o, _) = run(&h, &paths);
        io_fatal_leg(&mut bad, &h, &o, what, words);
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

// ---- round 3 (items 324 and 325, the CTO's ruling "Last round, swept"):
// the rest of the class ----

fn cut_short(what: &str) -> String {
    format!("FATAL: {what} was cut short in the work directory: ")
}

/// A path restore of the later unit of `twins()` into a fresh directory.
fn path_fresh(h: &Heir, paths: &[&str]) -> (heir::Out, std::path::PathBuf) {
    let to = h.dest("fresh");
    let ke = key(h, Who::Escrow);
    let mut args = vec![
        "--restore".to_string(),
        "--key".into(),
        ke,
        "--unit".into(),
        UNIT_B.into(),
        "--to".into(),
        dest_str(&to).into(),
    ];
    for p in paths {
        args.push("--path".into());
        args.push((*p).into());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    (h.run(&args), to)
}

/// The hard-linked name of the later unit (the table's sort makes
/// `hardlink.txt` the first name and `small.txt` the link).
fn b_link() -> String {
    format!("{UNIT_B}-small.txt")
}

/// Round 3: a path restore's lists. `want.canon` (the named paths, by awk)
/// lost: nothing was restored and the run said RESTORE COMPLETE. The first
/// pass of resolve_paths had no `||`: an awk that ended 2 there ended the run
/// with a bare 2. N2: no test lost `brought.paths` alone (`--path` of a
/// hard-linked name brings its first name). N1: `missing.paths` made
/// unreadable between the write and its count ended the run bare. Each now
/// ends with die_io's FATAL. The control: both named files restored.
#[test]
fn round3_the_lists_of_a_path_restore_end_the_run_when_lost() {
    let deep = twin_victim();
    let link = b_link();
    let h = Heir::of(twins());
    let (o, to) = path_fresh(&h, &[deep.as_str(), link.as_str()]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE"),
        "control: {}",
        o.all()
    );
    assert!(
        o.stderr.contains("hard link(s) among them"),
        "control: the link brings its first name: {}",
        o.all()
    );
    assert!(to.join(&deep).is_file() && to.join(&link).is_file());
    let legs: Vec<(&str, Fault, String)> = vec![
        (
            "want.canon refused",
            faults::refused(site::WANT_CANON, when::WRITE, act::LOST_WRITE),
            cut_short("the list of the named paths"),
        ),
        (
            "the first pass of resolve_paths ends 2",
            faults::when_called(site::NAMED_PATHS, when::NAMED_WRITE, "    exit 2"),
            "FATAL: could not write the lists of the named paths: ".into(),
        ),
        (
            "brought.paths alone lost",
            faults::when_called(
                site::NAMED_PATHS,
                when::NAMED_WRITE,
                &act::lose_output(out::BROUGHT),
            ),
            "FATAL: the lists of the named paths were cut short in the work directory: ".into(),
        ),
        (
            "missing.paths removed between the write and the count",
            faults::when_called(
                site::NAMED_PATHS,
                when::NAMED_COUNT,
                &act::remove_output(out::MISSING),
            ),
            "FATAL: could not read back the lists of the named paths: ".into(),
        ),
    ];
    let mut bad = Vec::new();
    for (what, fault, words) in legs {
        let h = Heir::of(twins());
        h.inject(&fault);
        let (o, _) = path_fresh(&h, &[deep.as_str(), link.as_str()]);
        io_fatal_leg(&mut bad, &h, &o, what, &words);
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Round 3: a continuation's lists. `wanted.rows.new` (the rows left once a
/// first name already here is skipped, moved over the held `wanted.rows`)
/// lost: nothing was fed, the listed files left the list, RESTORE COMPLETE.
/// The paths its list names (under `--no-file-check`, written by grep, which
/// BusyBox ends 0 after a refused write) lost: the unit named no path to restore.
/// N1: `other.rows` removed between its write and its count ended the run
/// with a bare status 1. Each now ends with die_io's FATAL. The controls:
/// the continuation restores what the list names.
#[test]
fn round3_the_lists_of_a_continuation_end_the_run_when_lost() {
    let link = b_link();
    // The later unit's list names its hard-linked name too, which is gone:
    // its first name, here and whole, is brought and skipped.
    let with_link = || {
        let (h, dest) = twins_with_lists();
        let (p, text) = b_list(&dest);
        std::fs::write(&p, format!("{text}{link}\n")).unwrap();
        std::fs::remove_file(dest.join(UNIT_B).join(&link)).unwrap();
        (h, dest)
    };
    let (h, dest) = with_link();
    let o = continue_b(&h, &dest);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE"),
        "control: {}",
        o.all()
    );
    assert!(!b_list(&dest).0.exists(), "control: {}", o.all());
    assert!(dest.join(UNIT_B).join(&link).is_file(), "control");
    let (h, dest) = twins_with_lists();
    let o = twin_continue(&h, &dest, true);
    assert_eq!(o.code, 1, "control: {}", o.all());
    assert!(!o.all().contains("FATAL"), "control: {}", o.all());
    let mut bad = Vec::new();
    // (case, --no-file-check, the link listed, stand-in, words)
    type Leg = (&'static str, bool, bool, Fault, String);
    let legs: Vec<Leg> = vec![
        (
            "wanted.rows.new refused",
            false,
            true,
            faults::refused(site::ROWS_TO_FEED, when::WRITE, act::LOST_WRITE),
            cut_short("the list of the rows to feed"),
        ),
        (
            "list.old refused (grep)",
            true,
            false,
            faults::refused(site::NONEMPTY, when::WRITE, act::LOST_WRITE),
            cut_short("the list of the paths the damaged-file list names"),
        ),
        (
            "other.rows removed between the write and the count",
            false,
            false,
            faults::when_called(
                site::OTHER_ROWS,
                when::COUNT,
                &act::remove_work_file(work::OTHER_ROWS),
            ),
            "FATAL: could not read back the list of the unit's folders, links and special files: "
                .into(),
        ),
    ];
    for (what, nfc, linked, fault, words) in legs {
        let (h, dest) = if linked {
            with_link()
        } else {
            twins_with_lists()
        };
        h.inject(&fault);
        let o = if nfc {
            twin_continue(&h, &dest, true)
        } else {
            continue_b(&h, &dest)
        };
        io_fatal_leg(&mut bad, &h, &o, what, &words);
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Round 3: a repair's and a path restore's lists of a damaged-file list.
/// `want.paths` of `--paths-from` (grep) lost: the repair said the list
/// names no path and RESTORE COMPLETE. `chosen.txt` of the repair (awk)
/// lost: the unit was said not to be in the envelope. `list.old` of the
/// merge (grep) lost: a path restore removed the destination's list while a
/// listed file was still damaged, RESTORE COMPLETE. Each now ends with
/// die_io's FATAL. The controls: the repair completes; the path restore
/// keeps the other file on the list.
#[test]
fn round3_the_lists_read_from_a_damaged_file_list_end_the_run_when_lost() {
    let repair = |h: &Heir, dest: &Path| {
        let to = dest.join(UNIT_B);
        let list = to.join(".tapectl-damaged-files.txt");
        let ke = key(h, Who::Escrow);
        h.run(&[
            "--restore",
            "--key",
            &ke,
            "--paths-from",
            dest_str(&list),
            "--to",
            dest_str(&to),
        ])
    };
    let (h, dest) = twins_with_lists();
    let o = repair(&h, &dest);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains("RESTORE COMPLETE"),
        "control: {}",
        o.all()
    );
    let (h, dest) = twins_with_lists();
    let o = path_into_list(&h, &dest, &[B_EMPTY]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert_eq!(
        damaged_rows(&std::fs::read_to_string(b_list(&dest).0).ok()),
        vec![twin_victim()],
        "control"
    );
    let names = cut_short("the list of the paths the damaged-file list names");
    let mut bad = Vec::new();
    for (what, repairing, fault, words) in [
        (
            "want.paths of --paths-from refused (grep)",
            true,
            faults::refused(site::NONEMPTY, when::WRITE, act::LOST_WRITE),
            names.clone(),
        ),
        (
            "chosen.txt of the repair refused",
            true,
            faults::refused(site::CHOSEN, when::WRITE, act::LOST_WRITE),
            cut_short("the list of the unit chosen"),
        ),
        (
            "list.old of a path restore refused (grep)",
            false,
            faults::refused(site::NONEMPTY, when::WRITE, act::LOST_WRITE),
            names.clone(),
        ),
    ] {
        let (h, dest) = twins_with_lists();
        let before = b_list(&dest);
        h.inject(&fault);
        let o = if repairing {
            repair(&h, &dest)
        } else {
            path_into_list(&h, &dest, &[B_EMPTY])
        };
        io_fatal_leg(&mut bad, &h, &o, what, &words);
        leg(
            &mut bad,
            std::fs::read_to_string(&before.0).unwrap_or_default() == before.1,
            what,
            "the damaged-file list was changed",
        );
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Round 3: the list of the units in the envelopes (`units.txt`, one awk per
/// envelope) lost for the second envelope: `--all` restored one unit of two
/// and said RESTORE COMPLETE: 1 unit(s). The maps of the front index and of
/// the seal marker (`files_from_index.txt`, `files_from_seal.txt`) lost:
/// `--info` said the seal does not read, or warned of a front index that is
/// sound. Each now ends with die_io's FATAL. The controls: two units; a
/// sealed tape.
#[test]
fn round3_the_units_and_the_maps_end_the_run_when_lost() {
    let h = twin_heir(1, None);
    let (o, _) = twin_run(&h);
    assert!(
        o.stdout.contains("RESTORE COMPLETE: 2 unit(s)"),
        "{}",
        o.all()
    );
    let h = Heir::of(twins());
    let o = h.run(&["--info"]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    let mut bad = Vec::new();
    for (what, info, when, words) in [
        (
            "units.txt of the second envelope refused",
            false,
            when::LATER_ENVELOPE_WRITE,
            cut_short("the list of the units in the envelopes"),
        ),
        (
            "files_from_index.txt refused",
            true,
            when::INDEX_MAP_WRITE,
            cut_short("the front index's map"),
        ),
        (
            "files_from_seal.txt refused",
            true,
            when::SEAL_MAP_WRITE,
            cut_short("the seal marker's map"),
        ),
    ] {
        let site = if info { site::MAPS } else { site::UNITS_LIST };
        let h = twin_heir(1, None);
        h.inject(&faults::refused(site, when, act::LOST_WRITE));
        let o = if info {
            h.run(&["--info"])
        } else {
            twin_run(&h).0
        };
        io_fatal_leg(&mut bad, &h, &o, what, &words);
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Round 3: the lists of a unit across cartridges. `slices.here` (the
/// slices on a cartridge taken at the prompt) lost: the cartridge was taken
/// and held none. `holders.txt` (the tapes the index names) lost: the prompt
/// said no tape holds the slice. `absent.other` lost: the slices not on this
/// cartridge were not named. `hardlinks.absent` lost: the hard-linked names
/// whose first name was not read were not named. `notread.new` (the paths
/// not read, less the names made from their first name) lost: the paths in
/// slices not read left the list. Each now ends with die_io's FATAL.
#[test]
fn round3_the_lists_of_a_unit_across_cartridges_end_the_run_when_lost() {
    let t3 = span3();
    let t2 = span2();
    let mut bad = Vec::new();
    let ka = |h: &Heir| key(h, Who::TenantA);
    // slices.here, at the second cartridge.
    let h = Heir::of_series(&[&t3[0], &t3[1], &t3[2]]);
    h.inject(&faults::refused(
        site::SLICES_HERE,
        when::WRITE,
        act::LOST_WRITE,
    ));
    let dest = h.dest("out");
    let k = ka(&h);
    let o = h.run_prompted(&restore_all(&k, &dest), |n, _| {
        if n <= 2 {
            h.load(["HEIR02", "HEIR03"][n - 1]);
            Some(String::new())
        } else {
            Some("done".into())
        }
    });
    io_fatal_leg(
        &mut bad,
        &h,
        &o,
        "slices.here refused",
        &cut_short("the list of the slices on the cartridge in the drive"),
    );
    // holders.txt and absent.other: a start on the third tape (its index
    // names the two written before it), done.
    for (what, site, words) in [
        (
            "holders.txt refused",
            site::HOLDERS,
            cut_short("the list of the tapes that hold the unit"),
        ),
        (
            "absent.other refused",
            site::ABSENT_OTHER,
            cut_short("the list of the slices not on this cartridge"),
        ),
    ] {
        let h = Heir::of_series(&[&t3[2], &t3[0], &t3[1]]);
        h.inject(&faults::refused(site, when::WRITE, act::LOST_WRITE));
        let dest = h.dest("out");
        let k = ka(&h);
        let o = h.run_prompted(&restore_all(&k, &dest), |_, _| Some("done".into()));
        io_fatal_leg(&mut bad, &h, &o, what, &words);
    }
    // hardlinks.absent: a start on the tape of slices 2-8, done (the first
    // name of the hard link is in slice 1).
    let h = Heir::of_series(&[&t2[1], &t2[0]]);
    h.inject(&faults::refused(
        site::HARDLINKS_ABSENT,
        when::ALWAYS,
        &act::lose_output_keep_status(out::ABSENT),
    ));
    let dest = h.dest("out");
    let k = ka(&h);
    let o = h.run_prompted(&restore_all(&k, &dest), |_, _| Some("done".into()));
    io_fatal_leg(
        &mut bad,
        &h,
        &o,
        "hardlinks.absent refused",
        &cut_short("the list of the hard-linked names whose first name was not read"),
    );
    // notread.new: a path restore on the tape of slice 1, done, with no file
    // check (which would list the file not read by itself): the link's own
    // member is on the other tape, its first name here.
    let mid = "inner/mid-0.dat";
    let link = format!("{UNIT_A}-small.txt");
    let named = |h: &Heir| {
        let dest = h.dest("named");
        let k = ka(h);
        let args = [
            "--restore",
            "--key",
            k.as_str(),
            "--unit",
            UNIT_A,
            "--path",
            link.as_str(),
            "--path",
            mid,
            "--no-file-check",
            "--to",
            dest_str(&dest),
        ];
        (h.run_prompted(&args, |_, _| Some("done".into())), dest)
    };
    let h = Heir::of_series(&[&t2[0], &t2[1]]);
    let (o, dest) = named(&h);
    assert!(
        o.all().contains("made the hard-linked name"),
        "control: the link is made from its first name: {}",
        o.all()
    );
    assert_eq!(
        damaged_list(&dest),
        vec![mid.to_string()],
        "control: {}",
        o.all()
    );
    let h = Heir::of_series(&[&t2[0], &t2[1]]);
    h.inject(&faults::refused(
        site::NOT_READ,
        when::WRITE,
        act::LOST_WRITE,
    ));
    let (o, _) = named(&h);
    io_fatal_leg(
        &mut bad,
        &h,
        &o,
        "notread.new refused",
        &cut_short("the list of the paths not read"),
    );
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Round 3, P1 (item 325): `units_rows` runs on the left of `||` inside
/// write_held, so `set -e` is off in it, and its `|| return` is all that
/// carries an awk's failure on one envelope's MANIFEST out of the loop.
/// Without it, an awk that ended 2 on the first envelope (not the last
/// opened) in both passes left that envelope's units out of the list and its
/// count alike: the list held to the count, and `--all` restored one unit of
/// two and said RESTORE COMPLETE. The run ends with die_io's FATAL. The
/// control: two units restored.
#[test]
fn an_awk_that_fails_on_one_envelope_of_several_ends_the_run() {
    let h = twin_heir(1, None);
    let (o, _) = twin_run(&h);
    assert!(
        o.stdout.contains("RESTORE COMPLETE: 2 unit(s)"),
        "control: {}",
        o.all()
    );
    let h = twin_heir(1, None);
    // The envelope the first call reads is the one that fails, in each pass.
    h.inject(&faults::when_called(
        site::UNITS_LIST,
        when::FIRST_ENVELOPE,
        "    exit 2",
    ));
    let (o, _) = twin_run(&h);
    let mut bad = Vec::new();
    io_fatal_leg(
        &mut bad,
        &h,
        &o,
        "the first envelope's awk ends 2",
        "FATAL: could not write the list of the units in the envelopes: ",
    );
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

// ---- review round 9's RESTORE.sh fixes (ADR-0012 item 359) ----

/// A whole restore of `unit` into `dest`, which must end 0.
fn restore_unit_into(h: &Heir, key_file: &str, unit: &str, dest: &Path) {
    let o = h.run(&[
        "--restore",
        "--key",
        key_file,
        "--to",
        dest_str(dest),
        "--unit",
        unit,
    ]);
    assert_eq!(o.code, 0, "the first restore: {}", o.all());
}

/// Wait (at most 30 s) until `path` exists: tar has begun it.
fn wait_until_begun(r: &mut heir::Running, path: &Path) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < until && r.try_wait().is_none(),
            "tar began nothing: {}",
            r.text()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The regular files of `rows` that begin in slice `k`, by plain names (no
/// escape in them) and not empty, in table order.
fn plain_files_in(rows: &[Row], k: usize) -> Vec<String> {
    rows.iter()
        .filter(|r| r.0 == "f" && r.1 == k && r.2 > 0 && !r.3.contains('\\'))
        .map(|r| r.3.clone())
        .collect()
}

/// Q93 (R1): an interrupted `--path` run removes a partial file of the paths
/// it was asked for, and no other. The run is asked for a file of slice k and
/// one of slice k+1; the read of slice k+1 is held and SIGINT comes there,
/// while a lagging tar still holds the last block of the named file of slice
/// k (#596 C-1). Another file of slice k, which the run was not asked for
/// and the heir has edited since the first restore, keeps its bytes. The
/// positive control: the named file tar had begun, cut short, is removed.
#[test]
fn an_interrupted_path_restore_removes_no_file_it_was_not_asked_for() {
    let t = two();
    let python = heir::host_tool("python3").expect("python3 is needed (first-run.sh needs it too)");
    let real = heir::host_tool("tar").unwrap();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let rows = list_rows(&h, &kb, UNIT_B);
    let n = unit_slices(t, UNIT_B);
    // tar reads a pipe a whole record (20 blocks) at a time: the named file
    // of slice k is larger than one, so tar has begun it when the read of
    // k+1 holds.
    let big = |k: usize| {
        rows.iter()
            .filter(|r| r.0 == "f" && r.1 == k && r.2 >= 12_000 && !r.3.contains('\\'))
            .max_by_key(|r| r.2)
            .map(|r| r.3.clone())
    };
    let k = (1..n)
        .find(|&k| {
            big(k).is_some()
                && plain_files_in(&rows, k).len() >= 2
                && !plain_files_in(&rows, k + 1).is_empty()
        })
        .unwrap_or_else(|| {
            panic!("no slice with a large file and another before one with a file: {rows:?}")
        });
    let named = big(k).unwrap();
    let other = plain_files_in(&rows, k)
        .into_iter()
        .find(|p| *p != named)
        .unwrap();
    let next = plain_files_in(&rows, k + 1)[0].clone();
    let dest = h.dest("out");
    restore_unit_into(&h, &kb, UNIT_B, &dest);
    std::fs::remove_file(dest.join(&named)).unwrap();
    std::fs::remove_file(dest.join(&next)).unwrap();
    let edited = b"edited by the heir since the first restore".to_vec();
    std::fs::write(dest.join(&other), &edited).unwrap();
    h.put_tool("tar", &heir::lagging_tar(&real, &python, &dest));
    let held = faults::held_read(slice_pos(t, UNIT_B, k + 1));
    let args = [
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &named,
        "--path",
        &next,
    ];
    let mut r = h.spawn(&args, &held.env());
    held.wait(&h, &mut r);
    // Positive control: tar has begun the named file of slice k.
    wait_until_begun(&mut r, &dest.join(&named));
    r.send("INT", false);
    held.release(&h);
    let o = r.finish();
    let what = format!("slice {k}: named {named}, other {other}: {}", o.all());
    assert_eq!(o.code, 130, "{what}");
    assert!(no_work_dir_in(&dest), "{what}");
    assert!(
        !dest.join(&named).exists(),
        "the named file cut short is removed: {what}"
    );
    assert_eq!(
        std::fs::read(dest.join(&other)).ok(),
        Some(edited),
        "the file not asked for keeps the heir's bytes: {what}"
    );
}

/// Q93 (R1, the whole unit): an interrupted `--overwrite` restore removes
/// only what it wrote. The unit is restored across three cartridges; the heir
/// edits a file that begins in the first slice of the third cartridge and
/// one of the second's, and restores the unit again over them with
/// `--overwrite`. Ctrl-C comes at the prompt for the third cartridge, before
/// tar has had a byte of its first slice: the file of that slice keeps the
/// heir's bytes. The control: the file of the second cartridge, which this
/// run gave tar, has its archived bytes again.
#[test]
fn an_interrupted_overwrite_restore_removes_no_file_it_had_not_written() {
    let t = span3();
    let h = Heir::of_series(&[&t[0], &t[1], &t[2]]);
    let dest = h.dest("out");
    let ka = key(&h, Who::TenantA);
    let o = h.run_prompted(&restore_all(&ka, &dest), |k, _| {
        h.load(["HEIR02", "HEIR03"][k - 1]);
        Some(String::new())
    });
    assert_eq!(o.code, 0, "the first restore: {}", o.all());
    h.load("HEIR01");
    let rows = list_rows(&h, &ka, UNIT_A);
    // HEIR02 holds slices 4-5, HEIR03 6-8.
    let in_6 = plain_files_in(&rows, 6)
        .first()
        .cloned()
        .unwrap_or_else(|| panic!("no file begins in slice 6: {rows:?}"));
    let in_5 = plain_files_in(&rows, 5)
        .first()
        .cloned()
        .unwrap_or_else(|| panic!("no file begins in slice 5: {rows:?}"));
    let edited = b"edited by the heir since the first restore".to_vec();
    std::fs::write(dest.join(&in_6), &edited).unwrap();
    std::fs::write(dest.join(&in_5), &edited).unwrap();
    let mut args = restore_all(&ka, &dest);
    args.push("--overwrite");
    let mut r = h.spawn(&args, &[]);
    r.wait_for(heir::PROMPT, 1, 60);
    h.load("HEIR02");
    r.type_line("");
    r.wait_for(heir::PROMPT, 2, 60);
    r.send("INT", false);
    let o = r.finish();
    assert_eq!(o.code, 130, "{}", o.all());
    assert!(no_work_dir_in(&dest), "{}", o.all());
    assert_eq!(
        std::fs::read(dest.join(&in_5)).unwrap(),
        truth(&t[0], &in_5),
        "control: the run wrote slice 5: {}",
        o.all()
    );
    assert_eq!(
        std::fs::read(dest.join(&in_6)).ok(),
        Some(edited),
        "{in_6} was not written by the run and keeps the heir's bytes: {}",
        o.all()
    );
}

/// Q94 (R2): `others_missing` over the named rows (a path restore, the repair,
/// a continuation) lists every folder, link and special file that is not
/// there: a FIFO, a character and a block device too, as it does over a whole
/// table. A regular file and a hard-linked name are the per-file check's, and
/// are never listed.
#[test]
fn others_missing_over_named_rows_lists_fifos_and_devices_too() {
    let parts = script_parts(&[
        "AWK_UNESC",
        "unesc",
        "fresh_list",
        "write_held",
        "rows_read",
        "others_missing",
    ]);
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let dest = dir.path().join("dest");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(dest.join("dir-here")).unwrap();
    std::fs::write(dest.join("file-here"), "x").unwrap();
    let zero = "0".repeat(64);
    let rows: Vec<String> = [
        ("f", "file-here", ""),
        ("f", "file-gone", ""),
        ("d", "dir-here", ""),
        ("d", "dir-gone", ""),
        ("l", "link-gone", "file-here"),
        ("p", "fifo-gone", ""),
        ("c", "char-gone", ""),
        ("b", "block-gone", ""),
        ("h", "hard-gone", "file-here"),
    ]
    .iter()
    .enumerate()
    .map(|(i, (k, p, tgt))| {
        format!(
            "{k}\t1\t{}\t{}\t1\t{zero}\t{p}\t{tgt}",
            i * 512,
            i * 512 + 512
        )
    })
    .collect();
    std::fs::write(work.join("rows"), rows.join("\n") + "\n").unwrap();
    std::fs::write(
        work.join("table"),
        format!("#tapectl-file-table 1\n{}\n", rows.join("\n")),
    )
    .unwrap();
    let script = format!(
        "set -euo pipefail\nexport LC_ALL=C\n{parts}\n\
         die_io() {{ echo \"die_io: $*\" >&2; exit 3; }}\n\
         WORK={w}\n\
         others_missing \"$WORK/rows\" {d} \"$WORK/named.out\" named\n\
         others_missing \"$WORK/table\" {d} \"$WORK/whole.out\"\n",
        w = work.display(),
        d = dest.display()
    );
    let o = std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let want = "dir-gone\nlink-gone\nfifo-gone\nchar-gone\nblock-gone\n";
    assert_eq!(
        std::fs::read_to_string(work.join("whole.out")).unwrap(),
        want,
        "control: the whole table's branch"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("named.out")).unwrap(),
        want,
        "the named rows' branch"
    );
}

/// Q95 (R3): `--path` of a hard-linked name brings its first name, which is
/// restored first. Without `--overwrite`, a first name that is in the
/// destination and is not the file the table holds is refused, naming it,
/// before a slice is read, and it keeps the heir's bytes; with `--overwrite`
/// it is replaced. The control: a first name that passes is no refusal.
#[test]
fn a_path_restore_refuses_to_replace_a_hard_links_first_name_that_differs() {
    use std::os::unix::fs::MetadataExt;
    let t = two();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    restore_unit_into(&h, &ka, UNIT_A, &dest);
    // The table's sort puts `hardlink.txt` first: `small.txt` is the link.
    let first_name = format!("{UNIT_A}-hardlink.txt");
    let link = format!("{UNIT_A}-small.txt");
    let args = [
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_A,
        "--path",
        &link,
    ];
    // Control: the first name passes.
    std::fs::remove_file(dest.join(&link)).unwrap();
    let o = h.run(&args);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert_eq!(std::fs::read(dest.join(&link)).unwrap(), truth(t, &link));
    // The heir edits the first name (both names: one file) and removes the link.
    let edited = b"edited by the heir since the first restore".to_vec();
    std::fs::write(dest.join(&first_name), &edited).unwrap();
    std::fs::remove_file(dest.join(&link)).unwrap();
    h.reset_ops();
    let o = h.run(&args);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&first_name) && o.stderr.contains("--overwrite"),
        "the refusal names the first name and --overwrite: {}",
        o.stderr
    );
    assert!(!o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert!(
        data_reads(t, &h).is_empty(),
        "no slice is read: {:?}",
        h.ops()
    );
    assert_eq!(std::fs::read(dest.join(&first_name)).unwrap(), edited);
    assert!(!dest.join(&link).exists());
    // With --overwrite it is replaced, and the two names are one file again.
    let mut with = args.to_vec();
    with.push("--overwrite");
    let o = h.run(&with);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_eq!(
        std::fs::read(dest.join(&first_name)).unwrap(),
        truth(t, &first_name)
    );
    let a = std::fs::metadata(dest.join(&first_name)).unwrap();
    let b = std::fs::metadata(dest.join(&link)).unwrap();
    assert_eq!(
        (a.ino(), a.dev()),
        (b.ino(), b.dev()),
        "one file, two names"
    );
}

/// Q96 (R4): `print_damaged` prints 40 paths and then says how many more
/// there are: 41 paths are 40 printed and "1 more", never 41 printed and "1
/// more"; 40 paths are all printed and no "more".
#[test]
fn the_damaged_listing_prints_forty_paths_and_counts_the_rest() {
    let parts = script_parts(&["AWK_INDEX_COMMON", "print_damaged"]);
    for n in [40usize, 41, 45] {
        let dir = tempfile::tempdir().unwrap();
        let paths = dir.path().join("paths");
        let body: String = (1..=n).map(|i| format!("p{i:03}\n")).collect();
        std::fs::write(&paths, body).unwrap();
        let script = format!(
            "set -euo pipefail\nexport LC_ALL=C\n{parts}\n\
             say() {{ printf '%s\\n' \"$*\"; }}\n\
             DEST_FULL=\"\" NOT_MADE_N=0 UNSET_N=0 U_LIST_MEMBER=0\n\
             print_damaged {p} {n} LIST\n",
            p = paths.display()
        );
        let o = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        assert!(
            o.status.success(),
            "{n}: {out}{}",
            String::from_utf8_lossy(&o.stderr)
        );
        let printed = out.lines().filter(|l| l.starts_with("  p")).count();
        assert_eq!(printed, n.min(40), "{n}: {out}");
        if n > 40 {
            assert!(
                out.contains(&format!("  ... and {} more, in the list.", n - 40)),
                "{n}: {out}"
            );
        } else {
            assert!(!out.contains("more"), "{n}: {out}");
        }
    }
}

/// Q96 (R4): a path restore into a directory that holds another unit's
/// damaged-file list writes no list of its own, so its damaged paths are
/// printed, every one of them: they are the only record (41 of them were).
#[test]
fn damaged_paths_beside_another_units_list_are_all_printed() {
    let t = many_links();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    let other = "#tapectl-damaged-files\t1\tunit=zulu-unit\tuuid=0\tversion=1\nsome/path\n";
    std::fs::write(dest.join(".tapectl-damaged-files.txt"), other).unwrap();
    let names: Vec<String> = (0..45)
        .map(|i| format!("zz-links/link-{i:04}-{}", "l".repeat(200)))
        .collect();
    let mut args = vec![
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--unit",
        "links-unit",
    ];
    for n in &names {
        args.push("--path");
        args.push(n);
    }
    let o = h.run(&args);
    assert_eq!(o.code, 1, "{}", o.all());
    let head = "path(s) were left out or failed the check:";
    let at = o
        .stdout
        .lines()
        .position(|l| l.starts_with("DAMAGED: ") && l.ends_with(head))
        .unwrap_or_else(|| panic!("no DAMAGED head: {}", o.all()));
    let lines: Vec<&str> = o.stdout.lines().collect();
    let n: usize = lines[at]
        .strip_prefix("DAMAGED: ")
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(n > 41, "more than 41 damaged paths: {n}");
    // The n lines after the head are the n paths, every one of them.
    let block: Vec<&str> = lines[at + 1..].iter().take(n).copied().collect();
    assert_eq!(block.len(), n, "{}", o.stdout);
    assert!(
        block.iter().all(|l| l.starts_with("  zz-links/")),
        "every damaged path is printed: {}",
        o.stdout
    );
    for name in &names {
        assert!(
            block.contains(&format!("  {name}").as_str()),
            "{name}: {}",
            o.stdout
        );
    }
    assert_eq!(
        std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap(),
        other,
        "the other unit's list is left alone"
    );
}

/// Q96 (R5): the count of the paths that "lie in slices this tape does not
/// hold whole" counts those, and never a path of a slice that is on the tape
/// and failed its check. Two named paths: one in a slice whose bytes are
/// flipped, one in a slice past the tape's early end.
#[test]
fn the_count_of_paths_in_slices_not_held_leaves_out_damaged_slices() {
    let t = short();
    let h = Heir::of(t);
    let kb = key(&h, Who::TenantB);
    let rows = list_rows(&h, &kb, UNIT_B);
    let large = format!("{UNIT_B}-large.bin");
    let in_1 = rows
        .iter()
        .find(|r| r.0 == "f" && r.1 == 1 && r.3 != large && r.2 > 0 && !r.3.contains('\\'))
        .unwrap_or_else(|| panic!("no file in slice 1: {rows:?}"))
        .3
        .clone();
    let past = rows
        .iter()
        .find(|r| r.0 == "f" && r.1 >= 2 && r.3 != large && r.2 > 0 && !r.3.contains('\\'))
        .unwrap_or_else(|| panic!("no file past slice 2: {rows:?}"))
        .3
        .clone();
    h.flip(slice_pos(t, UNIT_B, 1), 300);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &in_1,
        "--path",
        &past,
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    let mut listed = damaged_list(&dest);
    listed.sort();
    let mut want = vec![in_1.clone(), past.clone()];
    want.sort();
    assert_eq!(listed, want, "control: both are listed: {}", o.all());
    assert!(
        o.stderr
            .contains("NOTE: 1 of the paths lie in slices this tape does not hold whole"),
        "{}",
        o.all()
    );
}

/// Q94 (R6), item 108: with the escrow key, `--all` restores the units of
/// every tenant envelope that opens. A tenant whose envelope and its backup
/// are both damaged is named, by its units the operator envelope lists, and
/// the run is incomplete: it said RESTORE COMPLETE for the other tenant's
/// units alone. The control: the other tenant's unit is restored.
#[test]
fn all_with_the_escrow_key_names_the_units_of_a_tenant_envelope_that_did_not_open() {
    let t = two();
    let probe = Heir::of(t);
    let kb = key(&probe, Who::TenantB);
    let o = probe.run(&["--find-envelope", "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    let primary = t
        .positions_of("tenant_envelope")
        .into_iter()
        .find(|p| o.stdout.contains(&format!("envelope at file {p} ")))
        .unwrap_or_else(|| panic!("tenant B's envelope: {}", o.stdout));
    let backup = t
        .positions_of("tenant_envelope_backup")
        .into_iter()
        .find(|b| t.files[*b] == t.files[primary])
        .expect("its backup");
    let h = Heir::of(t);
    h.flip(primary, 300);
    h.flip(backup, 300);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Escrow),
        "--to",
        dest_str(&dest),
        "--all",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(!o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    let verdict = o
        .stdout
        .lines()
        .find(|l| l.starts_with("RESTORE INCOMPLETE") && l.contains(UNIT_B))
        .unwrap_or_else(|| panic!("no verdict names {UNIT_B}: {}", o.all()));
    assert!(!verdict.contains(UNIT_A), "{verdict}");
    // The envelopes list two units, the lost one too, so the one chosen goes
    // into DIR/NAME, as on a copy where both open (item 363, Q108): never
    // into --to itself, where a good copy's --all would not continue it.
    assert_restored(t, UNIT_A, &dest.join(UNIT_A));
    assert!(!dest.join(UNIT_B).exists(), "{}", o.all());
}

/// Q96 (R7): a continuation cuts members with `tail`, as a path restore does,
/// so it checks for it before it reads a slice. A whole restore whose slice
/// is damaged leaves its list; the same command again, with no `tail`, is
/// refused naming it, reads no slice, and keeps the list.
#[test]
fn a_continuation_checks_for_tail_before_it_reads_a_slice() {
    let t = two();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    h.flip(slice_pos(t, UNIT_A, 1), 300);
    let args = ["--restore", "--key", &ka, "--to", dest_str(&dest)];
    let o = h.run(&args);
    assert_eq!(o.code, 1, "control: the slice is damaged: {}", o.all());
    let list = std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap();
    h.remove_tool("tail");
    h.reset_ops();
    let o = h.run(&args);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("missing required tool(s): tail"),
        "{}",
        o.all()
    );
    assert!(
        data_reads(t, &h).is_empty(),
        "no slice is read: {:?}",
        h.ops()
    );
    assert_eq!(
        std::fs::read_to_string(dest.join(".tapectl-damaged-files.txt")).unwrap(),
        list,
        "the list is kept"
    );
}

// ---- review round 11's RESTORE.sh fixes (ADR-0012 item 360, Q102 and Q103) ----

/// Q102 (R1): `--path` of a hard-linked name, without `--overwrite`, does not
/// feed its first name again when the first name is here and passes the
/// table's sha256 (Q95's check). Fed again, tar unlinks the heir's whole file
/// and writes it anew, and a later slice of it that fails its hash then leaves
/// the file removed: the only good copy of a file nobody named. A third name
/// the heir made to the first name before the run is still the same file
/// after it (two names that exist at once: a reused inode number cannot pass
/// it). The control: the link is made, with its bytes, and is one file with
/// the first name.
#[test]
fn a_path_restore_leaves_a_hard_links_first_name_that_passes_alone() {
    use std::os::unix::fs::MetadataExt;
    let t = two();
    let h = Heir::of(t);
    let ka = key(&h, Who::TenantA);
    let dest = h.dest("out");
    restore_unit_into(&h, &ka, UNIT_A, &dest);
    // The table's sort puts `hardlink.txt` first: `small.txt` is the link.
    let first_name = format!("{UNIT_A}-hardlink.txt");
    let link = format!("{UNIT_A}-small.txt");
    std::fs::remove_file(dest.join(&link)).unwrap();
    let third = dest.join("third-name-the-heir-made");
    std::fs::hard_link(dest.join(&first_name), &third).unwrap();
    let o = h.run(&[
        "--restore",
        "--key",
        &ka,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_A,
        "--path",
        &link,
    ]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert_eq!(
        std::fs::read(dest.join(&link)).unwrap(),
        truth(t, &link),
        "control: {}",
        o.all()
    );
    let id = |p: &Path| {
        let m = std::fs::metadata(p).unwrap();
        (m.ino(), m.dev())
    };
    assert_eq!(
        id(&dest.join(&link)),
        id(&dest.join(&first_name)),
        "control: one file, two names: {}",
        o.all()
    );
    assert_eq!(
        id(&third),
        id(&dest.join(&first_name)),
        "the first name was not written again: the heir's third name is still the same file: {}",
        o.all()
    );
    assert_eq!(
        std::fs::read(dest.join(&first_name)).unwrap(),
        truth(t, &first_name)
    );
}

/// The words RESTORE.sh gives a unit the envelopes list whose file table no
/// envelope the key opened holds (item 359 Q94; item 360 Q103).
const LOST_WORDS: &str =
    "are listed in the envelope(s) your key opened, but no envelope your key opened holds their file table";

/// `t` with the tenant envelope at `primary` and its backup both damaged.
fn with_envelope_pair_flipped(t: &'static Tape, primary: usize) -> Heir {
    let backup = t
        .positions_of("tenant_envelope_backup")
        .into_iter()
        .find(|b| t.files[*b] == t.files[primary])
        .expect("its backup");
    let h = Heir::of(t);
    h.flip(primary, 300);
    h.flip(backup, 300);
    h
}

/// The tenant envelope of `two()` that tenant B's key opens.
fn tenant_b_envelope(t: &'static Tape) -> usize {
    let probe = Heir::of(t);
    let kb = key(&probe, Who::TenantB);
    let o = probe.run(&["--find-envelope", "--key", &kb]);
    assert_eq!(o.code, 0, "{}", o.all());
    t.positions_of("tenant_envelope")
        .into_iter()
        .find(|p| o.stdout.contains(&format!("envelope at file {p} ")))
        .unwrap_or_else(|| panic!("tenant B's envelope: {}", o.stdout))
}

/// Q103 (R2): with the escrow key, a unit the operator envelope lists whose
/// tenant envelope and its backup are both damaged is named as lost, from
/// another copy, for `--unit` alone and for `--unit` with `--path`: never "not
/// in the envelope(s) your key opened", which the operator envelope belies.
/// The control: a name no envelope lists keeps those words (File 1's
/// RECOVERY.md quotes them).
#[test]
fn a_named_unit_whose_envelope_pair_did_not_open_is_named_as_lost() {
    let t = two();
    let h = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let ke = key(&h, Who::Escrow);
    let probe = Heir::of(t);
    let in_b = list_rows(&probe, &key(&probe, Who::TenantB), UNIT_B)
        .into_iter()
        .find(|r| r.0 == "f" && !r.3.contains('\\'))
        .expect("a file of unit B")
        .3;
    for (what, extra) in [
        ("--unit", vec![]),
        ("--unit --path", vec!["--path", in_b.as_str()]),
    ] {
        let dest = h.dest(&format!("out-{}", extra.len()));
        let mut args = vec![
            "--restore",
            "--key",
            &ke,
            "--to",
            dest_str(&dest),
            "--unit",
            UNIT_B,
        ];
        args.extend(extra.iter().copied());
        let o = h.run(&args);
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        assert!(
            o.stderr.contains(LOST_WORDS) && o.stderr.contains(UNIT_B),
            "{what}: the unit is named as lost: {}",
            o.all()
        );
        assert!(
            !o.stderr
                .contains("is not in the envelope(s) your key opened"),
            "{what}: {}",
            o.all()
        );
        assert!(
            !o.stdout.contains("RESTORE COMPLETE"),
            "{what}: {}",
            o.all()
        );
    }
    // Control: a name no envelope lists.
    let dest = h.dest("out-unknown");
    let o = h.run(&[
        "--restore",
        "--key",
        &ke,
        "--to",
        dest_str(&dest),
        "--unit",
        "nothing-by-this-name",
    ]);
    assert_eq!(o.code, 1, "control: {}", o.all());
    assert!(
        o.stderr.contains(
            "FATAL: unit 'nothing-by-this-name' is not in the envelope(s) your key opened. Units there:"
        ),
        "control: {}",
        o.all()
    );
    assert!(!o.stderr.contains(LOST_WORDS), "control: {}", o.all());
}

/// Q103 (R2), the one-tenant tape: both of its tenant's envelopes damaged,
/// `--all` with the escrow key names the units as lost, from another copy,
/// never "hold no unit" (Q94's ruled case, finished).
#[test]
fn all_on_a_one_tenant_tape_whose_envelope_pair_did_not_open_names_its_units_as_lost() {
    let t = numeric();
    let primary = t.positions_of("tenant_envelope");
    assert_eq!(primary.len(), 1, "one tenant envelope");
    let h = with_envelope_pair_flipped(t, primary[0]);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Escrow),
        "--to",
        dest_str(&dest),
        "--all",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(!o.stderr.contains("hold no unit"), "{}", o.all());
    let lost = o
        .stderr
        .lines()
        .find(|l| l.contains(LOST_WORDS))
        .unwrap_or_else(|| panic!("no unit named as lost: {}", o.all()));
    assert!(lost.contains("unit(s) 007, 7 "), "both units: {lost}");
    assert!(!o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
}

/// Q103 (R3): after `--all` names a lost unit, the command its words give is
/// one that runs: `--unit NAME --to DIR/NAME` on another copy restores the
/// unit, where `--unit NAME --to DIR` is refused (the unit restored is in DIR
/// itself). The other copy here is the same tape undamaged.
#[test]
fn the_command_a_lost_unit_is_given_restores_it_from_another_copy() {
    let t = two();
    let h = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let ke = key(&h, Who::Escrow);
    let dest = h.dest("out");
    let o = h.run(&["--restore", "--key", &ke, "--to", dest_str(&dest), "--all"]);
    assert_eq!(o.code, 1, "{}", o.all());
    let remedy = "--unit NAME --to DIR/NAME";
    assert!(
        o.stderr
            .lines()
            .any(|l| l.contains(LOST_WORDS) && l.contains(remedy)),
        "the warning gives the command: {}",
        o.all()
    );
    assert!(
        o.stdout.lines().any(|l| l.starts_with("RESTORE INCOMPLETE")
            && l.contains(UNIT_B)
            && l.contains(remedy)),
        "the verdict gives the command: {}",
        o.all()
    );
    let copy = Heir::of(t);
    let ke2 = key(&copy, Who::Escrow);
    // Control: the same DIR is refused.
    let o = copy.run(&[
        "--restore",
        "--key",
        &ke2,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
    ]);
    assert_eq!(o.code, 1, "control: {}", o.all());
    assert!(o.stderr.contains("is not empty"), "control: {}", o.all());
    let into = dest.join(UNIT_B);
    let o = copy.run(&[
        "--restore",
        "--key",
        &ke2,
        "--to",
        dest_str(&into),
        "--unit",
        UNIT_B,
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_B, &into);
}

// ---- review round 12's RESTORE.sh fixes (ADR-0012 item 361) ----

/// Item 361 (R1): a run that names more than one `--unit` puts each unit in
/// `DIR/UNIT`, as the usage says, even when one of them is lost on this copy:
/// the one that survives is not restored into `--to` itself. The control:
/// `--unit UNIT_A` alone still goes into `--to`.
#[test]
fn two_named_units_with_one_lost_put_the_other_in_its_own_directory() {
    let t = two();
    let h = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let ke = key(&h, Who::Escrow);
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &ke,
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_A,
        "--unit",
        UNIT_B,
    ]);
    assert_eq!(o.code, 1, "{UNIT_B} is lost: {}", o.all());
    assert!(
        o.stdout
            .lines()
            .any(|l| l.starts_with("RESTORE INCOMPLETE") && l.contains(UNIT_B)),
        "{}",
        o.all()
    );
    assert!(
        dest.join(UNIT_A).is_dir(),
        "{UNIT_A} is restored into DIR/{UNIT_A}: {}",
        o.all()
    );
    assert_restored(t, UNIT_A, &dest.join(UNIT_A));
    let top: Vec<String> = std::fs::read_dir(&dest)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        top,
        vec![UNIT_A.to_string()],
        "nothing of {UNIT_A} in DIR itself"
    );
    // Control: one unit named goes into --to itself.
    let one = h.dest("one");
    let o = h.run(&[
        "--restore",
        "--key",
        &ke,
        "--to",
        dest_str(&one),
        "--unit",
        UNIT_A,
    ]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert_restored(t, UNIT_A, &one);
    assert!(!one.join(UNIT_A).exists(), "control: {}", o.all());
}

/// `--all` with the escrow key on a copy of `two()` whose first slice of each
/// unit is damaged: each unit's directory under `dest` holds its list.
fn all_with_a_slice_of_each_unit_damaged(t: &'static Tape, dest: &Path) {
    let h = Heir::of(t);
    h.flip(slice_pos(t, UNIT_A, 1), 300);
    h.flip(slice_pos(t, UNIT_B, 1), 300);
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Escrow),
        "--to",
        dest_str(dest),
        "--all",
    ]);
    assert_eq!(o.code, 1, "copy 1: a slice of each is damaged: {}", o.all());
    for u in [UNIT_A, UNIT_B] {
        assert!(
            dest.join(u).join(".tapectl-damaged-files.txt").is_file(),
            "copy 1: {u} has its list: {}",
            o.all()
        );
    }
}

/// Item 361 (R2's scenario, resolved by R1), and item 363 (Q108): `--all` on
/// a second copy where one unit is lost counts the lost unit with the one that
/// opens, so it is a run of two units, each in `DIR/NAME`, as on a copy where
/// both open: it continues A in `DIR/A` and names B as lost (exit 1, B is not
/// on this copy). Before item 363 the one unit that opened went into `--to`
/// itself, which holds both units' lists, and the run was refused there,
/// naming `--unit A --unit B --to DIR`. And `--unit A --to DIR/A` alone, on a
/// fresh run of the same shape, ends 0.
#[test]
fn the_command_a_refused_continuation_names_runs_when_a_unit_is_lost() {
    let t = two();
    let copy1 = Heir::of(t);
    let dest = copy1.dest("r");
    all_with_a_slice_of_each_unit_damaged(t, &dest);
    let b_list = std::fs::read(dest.join(UNIT_B).join(".tapectl-damaged-files.txt")).unwrap();
    let copy2 = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let ke = key(&copy2, Who::Escrow);
    let o = copy2.run(&["--restore", "--key", &ke, "--to", dest_str(&dest), "--all"]);
    assert_eq!(o.code, 1, "{UNIT_B} is lost on this copy: {}", o.all());
    assert!(
        !o.stderr.contains("is not empty"),
        "not refused: {}",
        o.all()
    );
    assert!(
        o.stderr.contains(LOST_WORDS) && o.stderr.contains(UNIT_B),
        "{UNIT_B} is named as lost: {}",
        o.all()
    );
    assert_restored(t, UNIT_A, &dest.join(UNIT_A));
    assert!(
        !dest
            .join(UNIT_A)
            .join(".tapectl-damaged-files.txt")
            .exists(),
        "{UNIT_A} was continued to the end: {}",
        o.all()
    );
    assert_eq!(
        std::fs::read(dest.join(UNIT_B).join(".tapectl-damaged-files.txt")).unwrap(),
        b_list,
        "{UNIT_B}'s list is kept"
    );
    assert!(
        !dest.join(".tapectl-damaged-files.txt").exists(),
        "{}",
        o.all()
    );
    // The one-unit command, on a fresh run of the same shape, ends 0.
    let fresh = copy1.dest("r2");
    all_with_a_slice_of_each_unit_damaged(t, &fresh);
    let into = fresh.join(UNIT_A);
    let o = copy2.run(&[
        "--restore",
        "--key",
        &ke,
        "--unit",
        UNIT_A,
        "--to",
        dest_str(&into),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_A, &into);
}

/// The remedy a lost unit's whole-run WARNING and verdict give.
const LOST_INTO_DIR: &str = "--unit NAME --to DIR/NAME";

/// Item 361 (R3): a run stopped by a lost unit before anything is restored is
/// told to run the same command on another copy, never to restore the unit
/// into `DIR/NAME`: here the continuation of a unit whose first run stopped
/// short. The same command on a good copy then continues it.
#[test]
fn a_continuation_of_a_lost_unit_is_told_to_run_the_same_command_on_another_copy() {
    let t = two();
    let copy1 = Heir::of(t);
    copy1.flip(slice_pos(t, UNIT_B, 1), 300);
    let ke1 = key(&copy1, Who::Escrow);
    let into = copy1.dest("r").join(UNIT_B);
    let args = |k: &str| {
        vec![
            "--restore".to_string(),
            "--key".into(),
            k.into(),
            "--to".into(),
            dest_str(&into).into(),
            "--unit".into(),
            UNIT_B.into(),
        ]
    };
    let run = |h: &Heir, k: &str| {
        let a = args(k);
        h.run(&a.iter().map(String::as_str).collect::<Vec<_>>())
    };
    let o = run(&copy1, &ke1);
    assert_eq!(o.code, 1, "copy 1: a slice is damaged: {}", o.all());
    assert!(
        into.join(".tapectl-damaged-files.txt").is_file(),
        "{}",
        o.all()
    );
    let copy2 = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let o = run(&copy2, &key(&copy2, Who::Escrow));
    assert_eq!(o.code, 1, "{}", o.all());
    let fatal = o
        .stderr
        .lines()
        .find(|l| l.starts_with("FATAL:") && l.contains(LOST_WORDS))
        .unwrap_or_else(|| panic!("no FATAL names {UNIT_B} as lost: {}", o.all()));
    assert!(fatal.contains(UNIT_B), "{fatal}");
    assert!(
        fatal.contains("Run the same command on another copy of this tape"),
        "{fatal}"
    );
    assert!(!fatal.contains(LOST_INTO_DIR), "{fatal}");
    assert!(
        into.join(".tapectl-damaged-files.txt").is_file(),
        "the list is kept"
    );
    // The same command on a good copy continues it.
    let copy3 = Heir::of(t);
    let o = run(&copy3, &key(&copy3, Who::Escrow));
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_B, &into);
}

/// Item 361 (R3): `--path` of a lost unit is told that none of its files can
/// be restored from this copy, and to run the same command on another, never
/// to restore the whole unit into `DIR/NAME`.
#[test]
fn a_path_of_a_lost_unit_is_told_to_run_the_same_command_on_another_copy() {
    let t = two();
    let probe = Heir::of(t);
    let in_b = list_rows(&probe, &key(&probe, Who::TenantB), UNIT_B)
        .into_iter()
        .find(|r| r.0 == "f" && !r.3.contains('\\'))
        .expect("a file of unit B")
        .3;
    let h = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let dest = h.dest("out");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Escrow),
        "--to",
        dest_str(&dest),
        "--unit",
        UNIT_B,
        "--path",
        &in_b,
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    let fatal = o
        .stderr
        .lines()
        .find(|l| l.starts_with("FATAL:") && l.contains(LOST_WORDS))
        .unwrap_or_else(|| panic!("no FATAL names {UNIT_B} as lost: {}", o.all()));
    assert!(
        fatal.contains("none of their files can be restored from this tape"),
        "{fatal}"
    );
    assert!(
        fatal.contains("Run the same command on another copy of this tape"),
        "{fatal}"
    );
    assert!(!fatal.contains(LOST_INTO_DIR), "{fatal}");
}

/// Item 361 (R3): `--list` that names a lost unit stops, as before, but says
/// their files cannot be listed from this copy and gives the listing's own
/// way on (the same command on another copy, or the other units alone), never
/// a restore into `DIR/NAME`. The control: `--list --unit UNIT_A` alone lists.
#[test]
fn a_list_that_names_a_lost_unit_says_it_cannot_be_listed_here() {
    let t = two();
    let h = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let ke = key(&h, Who::Escrow);
    let o = h.run(&["--list", "--key", &ke, "--unit", UNIT_A, "--unit", UNIT_B]);
    assert_eq!(o.code, 1, "{}", o.all());
    let fatal = o
        .stderr
        .lines()
        .find(|l| l.starts_with("FATAL:") && l.contains(LOST_WORDS))
        .unwrap_or_else(|| panic!("no FATAL names {UNIT_B} as lost: {}", o.all()));
    assert!(
        fatal.contains("their files cannot be listed from this tape"),
        "{fatal}"
    );
    assert!(
        fatal.contains(
            "Run the same command on another copy of this tape, or name only the other unit(s)"
        ),
        "{fatal}"
    );
    assert!(!fatal.contains(LOST_INTO_DIR), "{fatal}");
    assert!(!fatal.contains("restored"), "{fatal}");
    // Control: the unit that is here is listed alone.
    let o = h.run(&["--list", "--key", &ke, "--unit", UNIT_A]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert!(
        o.stdout.contains(&format!("Unit {UNIT_A} ")),
        "control: {}",
        o.all()
    );
}

// ---- review round 14's RESTORE.sh fixes (ADR-0012 item 363: Q108, Q110) ----

/// Item 363 (Q108): a run counts the distinct units the envelopes it opened
/// list, the lost ones too, never only those it can restore. A copy where one
/// of two units is lost, given neither `--unit` nor `--all`, is refused
/// "multiple units found" as a copy where both open is, and the refusal names
/// the lost unit as one with no file table here; before, the damaged copy
/// restored the unit that opened into `--to` itself. The control against a
/// double count: a one-unit tape opened with the escrow key (its unit listed
/// in two envelopes) still goes into `--to` itself.
#[test]
fn a_copy_with_a_lost_unit_counts_it_as_a_copy_where_it_opens_does() {
    let t = two();
    let damaged = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let good = Heir::of(t);
    for (what, h) in [("damaged copy", &damaged), ("good copy", &good)] {
        let dest = h.dest("noflag");
        let o = h.run(&[
            "--restore",
            "--key",
            &key(h, Who::Escrow),
            "--to",
            dest_str(&dest),
        ]);
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        assert!(
            o.stderr.contains(
                "FATAL: multiple units found; specify one with --unit NAME, or --all. Units:"
            ),
            "{what}: {}",
            o.all()
        );
        for u in [UNIT_A, UNIT_B] {
            assert!(
                o.stderr.lines().any(|l| l.trim_start().starts_with(u)),
                "{what}: {u} is named: {}",
                o.all()
            );
        }
        assert!(
            std::fs::read_dir(&dest).unwrap().next().is_none(),
            "{what}: nothing is restored: {}",
            o.all()
        );
    }
    let dest = damaged.dest("noflag2");
    let o = damaged.run(&[
        "--restore",
        "--key",
        &key(&damaged, Who::Escrow),
        "--to",
        dest_str(&dest),
    ]);
    assert!(
        o.stderr
            .contains(&format!("{UNIT_B}  (no file table on this tape)")),
        "the lost unit is marked: {}",
        o.all()
    );
    // Control: one unit, listed in two envelopes, is one unit.
    let one = compressed("gzip");
    let h = Heir::of(one);
    let dest = h.dest("one");
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::Escrow),
        "--to",
        dest_str(&dest),
        "--all",
    ]);
    assert_eq!(o.code, 0, "control: {}", o.all());
    assert_restored(one, UNIT_A, &dest);
    assert!(!dest.join(UNIT_A).exists(), "control: {}", o.all());
}

/// The command RESTORE.sh printed for the heir to run next: the first line of
/// `text` that holds `--restore --key KEY`, from the script's path on.
fn printed_command(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| l.contains(" --restore --key KEY "))
        .unwrap_or_else(|| panic!("no command is printed: {text}"));
    line.trim().to_string()
}

/// Run a command RESTORE.sh printed as an heir pastes it into a shell: the
/// line as it stands, read by bash (its quotes, its spaces), with `KEY` the
/// key file and nothing put in front, in the harness's environment (item 363:
/// every printed command has a test that runs it).
fn run_printed(h: &Heir, line: &str, key_file: &str) -> heir::Out {
    assert!(line.contains(" --key KEY "), "{line}");
    let line = line.replacen(" --key KEY ", &format!(" --key {key_file} "), 1);
    let o = std::process::Command::new("timeout")
        .arg("240")
        .arg("bash")
        .arg("-c")
        .arg(line)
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

/// Item 363 (Q110 R1): a destination that fills on the LAST unit of a restore
/// of several names `--unit LAST --to DIR/LAST`, which continues it, where it
/// named `--unit LAST --to DIR`, which is refused (or, with no list, restores
/// the unit into DIR itself). The printed command, run once there is room,
/// finishes the unit.
#[test]
fn a_full_destination_on_the_last_unit_of_several_names_its_own_directory() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    let to = h.dest("box");
    let ke = key(&h, Who::Escrow);
    let fault = faults::destination_full(&to.join(UNIT_B));
    h.inject(&fault);
    let o = h.run(&["--restore", "--key", &ke, "--to", dest_str(&to), "--all"]);
    h.assert_fired(&fault, "the destination fills on the last unit");
    assert_full_named(&o, &to.join(UNIT_B), "the last unit");
    assert_restored(t, UNIT_A, &to.join(UNIT_A));
    let line = printed_command(&o.stdout);
    let want = format!(
        " --restore --key KEY --unit {UNIT_B} --to {}",
        to.join(UNIT_B).display()
    );
    assert!(line.ends_with(&want), "{want}\n{line}\n{}", o.stdout);
    h.link_tool("tar", &real);
    let o = run_printed(&h, &line, &ke);
    assert_eq!(o.code, 0, "{line}\n{}", o.all());
    assert!(o.stdout.contains("RESTORE COMPLETE"), "{}", o.all());
    assert_restored(t, UNIT_B, &to.join(UNIT_B));
    assert!(
        !to.join(UNIT_B).join(".tapectl-damaged-files.txt").exists(),
        "{}",
        o.all()
    );
}

/// Item 363 (Q4): the command a full destination prints is one a shell runs
/// as printed: `--to` and `--work` with a space are quoted, never cut or
/// turned to `?`, and the run's `--version`, `--work`, `--no-space-check` and
/// `--any-filesystem` are carried (a command without `--version` picks the
/// highest version, which the list in the directory refuses). Run as printed
/// once there is room, it restores both units.
#[test]
fn a_printed_command_runs_as_printed_with_a_space_in_to_and_carries_the_runs_options() {
    let t = two();
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    let to = h.dest("Backup Disk");
    let work = h.dest("work area");
    let ke = key(&h, Who::Escrow);
    let fault = faults::destination_full(&to);
    h.inject(&fault);
    let o = h.run(&[
        "--restore",
        "--key",
        &ke,
        "--to",
        dest_str(&to),
        "--all",
        "--version",
        "1",
        "--work",
        dest_str(&work),
        "--no-space-check",
        "--any-filesystem",
    ]);
    h.assert_fired(&fault, "the destination fills");
    assert_eq!(o.code, 1, "{}", o.all());
    let line = printed_command(&o.stdout);
    for needle in [
        format!(" --to '{}'", to.display()),
        " --version 1".to_string(),
        format!(" --work '{}'", work.display()),
        " --no-space-check".to_string(),
        " --any-filesystem".to_string(),
    ] {
        assert!(line.contains(&needle), "{needle:?}\n{line}");
    }
    assert!(!line.contains('?'), "{line}");
    h.link_tool("tar", &real);
    let o = run_printed(&h, &line, &ke);
    assert_eq!(o.code, 0, "{line}\n{}", o.all());
    assert_restored(t, UNIT_A, &to.join(UNIT_A));
    assert_restored(t, UNIT_B, &to.join(UNIT_B));
}

/// Item 363 (Q4): a `--to` that holds a control byte (which no terminal shows
/// as it is typed) is not printed as a command: the run says so, and names
/// the units, rather than print a command that would not run.
#[test]
fn a_command_that_cannot_be_printed_safely_is_said_so() {
    let t = two();
    let h = Heir::of(t);
    let to = h.dest("ctl\u{1}box");
    let ke = key(&h, Who::Escrow);
    let fault = faults::destination_full(&to);
    h.inject(&fault);
    let o = h.run(&["--restore", "--key", &ke, "--to", dest_str(&to), "--all"]);
    h.assert_fired(&fault, "the destination fills");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        !o.all().contains(" --restore --key KEY "),
        "no command is printed: {}",
        o.all()
    );
    assert!(
        o.stdout.contains("no command is printed: ")
            && o.stdout.contains("holds a control byte")
            && o.stdout.contains(&format!("{UNIT_A}, {UNIT_B}")),
        "{}",
        o.all()
    );
}

/// Item 363 (Q2): a destination that fills on a later unit does not hide the
/// damage an earlier unit of the run left on its list: the end names that
/// unit and prints its own `--paths-from` command, and "Nothing on the tape is wrong" is said of the
/// unit that filled alone.
#[test]
fn a_full_destination_after_a_damaged_unit_still_names_that_units_damage() {
    let t = two();
    let h = Heir::of(t);
    h.flip(slice_pos(t, UNIT_A, 1), 300);
    let to = h.dest("r");
    let ke = key(&h, Who::Escrow);
    let fault = faults::destination_full(&to.join(UNIT_B));
    h.inject(&fault);
    let o = h.run(&["--restore", "--key", &ke, "--to", dest_str(&to), "--all"]);
    h.assert_fired(&fault, "the destination fills on the last unit");
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        to.join(UNIT_A).join(".tapectl-damaged-files.txt").is_file(),
        "control: {UNIT_A} left a list: {}",
        o.all()
    );
    let full = format!(
        "RESTORE INCOMPLETE: the destination {} is full",
        to.join(UNIT_B).display()
    );
    let at = o
        .stdout
        .find(&full)
        .unwrap_or_else(|| panic!("{full}\n{}", o.all()));
    let after = &o.stdout[at..];
    assert!(
        after.contains(&format!("Nothing on the tape is wrong for unit {UNIT_B}")),
        "{}",
        o.all()
    );
    let named = after
        .find(&format!(" of unit(s) {UNIT_A}, "))
        .unwrap_or_else(|| panic!("the end names {UNIT_A}'s damage: {}", o.all()));
    let line = after[..named].rfind('\n').unwrap() + 1;
    assert!(
        after[line..].starts_with("RESTORE INCOMPLETE: "),
        "{}",
        o.all()
    );
    let own = to.join(UNIT_A);
    assert!(
        after[named..]
            .lines()
            .nth(1)
            .is_some_and(|l| l.ends_with(&format!(
                " --restore --key KEY --paths-from {0}/.tapectl-damaged-files.txt --to {0}",
                own.display()
            ))),
        "and its own repair, on the next line: {}",
        o.all()
    );
}

/// Two copies of one staging of three units: HEIR01 ends inside the big
/// unit's first slice (alpha whole, bravo its first slice, charlie none),
/// HEIR02 holds them all.
fn three_copies() -> &'static [Tape] {
    static T: OnceLock<Vec<Tape>> = OnceLock::new();
    T.get_or_init(|| {
        let mut shape = Shape::two();
        shape.units.push((UNIT_C.into(), TENANT_A, false));
        shape.copies = 2;
        shape.warning_in_slice = Some(1);
        shape.warn_tape = 0;
        Tape::build_series(&shape)
    })
}

const UNIT_C: &str = "charlie-unit";

/// `quit` at the prompt of bravo, the second of three units, on the short
/// copy, with the whole copy on the shelf.
fn quit_in_the_second_of_three(h: &Heir, ke: &str, to: &Path) -> heir::Out {
    let o = h.run_prompted(
        &["--restore", "--key", ke, "--to", dest_str(to), "--all"],
        |_, _| Some("quit".to_string()),
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert_restored(&three_copies()[0], UNIT_A, &to.join(UNIT_A));
    assert!(
        to.join(UNIT_B).join(".tapectl-damaged-files.txt").is_file(),
        "control: {UNIT_B} stopped with its list: {}",
        o.all()
    );
    assert!(!to.join(UNIT_C).exists(), "{}", o.all());
    o
}

/// r27-delta heir-verdict-2: with `--no-file-check`, every finished unit whose
/// tar ended non-zero is named when a later unit stops the run (only the first
/// was, so the heir took the second for good). The exit status is unchanged.
#[test]
fn a_stopped_restore_names_every_finished_unit_whose_tar_failed() {
    let t = &three_copies()[1];
    let h = Heir::of(t);
    let real = heir::host_tool("tar").unwrap();
    let to = h.dest("r");
    let ke = key(&h, Who::Escrow);
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\ncase \"$*\" in\n  *\"-C {to}/{UNIT_A}\"* | *\"-C {to}/{UNIT_B}\"*)\n    {real} \"$@\"\n    exit 2 ;;\n  *\"-C {to}/{UNIT_C}\"*)\n    cat >/dev/null\n    echo 'tar: x: Cannot write: No space left on device' >&2\n    exit 2 ;;\nesac\nexec {real} \"$@\"\n",
            to = to.display(),
            real = real.display()
        ),
    );
    let o = h.run(&[
        "--restore",
        "--key",
        &ke,
        "--to",
        dest_str(&to),
        "--all",
        "--no-file-check",
    ]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains(&format!(
            "RESTORE INCOMPLETE: the destination {} is full",
            to.join(UNIT_C).display()
        )),
        "control: the third unit stopped it: {}",
        o.all()
    );
    let verdicts: Vec<&str> = o
        .stdout
        .lines()
        .filter(|l| l.contains("tar ended with a status other than 0"))
        .collect();
    assert_eq!(verdicts.len(), 1, "{verdicts:#?}\n{}", o.all());
    assert!(
        verdicts[0].contains(&format!(
            "for unit(s) {UNIT_A}, {UNIT_B}, which this run finished before it stopped"
        )),
        "{}",
        verdicts[0]
    );
}

/// Item 363 (Q110 R2): `quit` in a restore of several names the unit it
/// stopped in, the units it did not begin and the command that goes on, after
/// the verdict's first sentence; that command, run on the whole copy,
/// continues bravo and restores charlie, and leaves alpha alone.
#[test]
fn quit_in_a_restore_of_several_names_the_units_not_begun_and_the_command_that_goes_on() {
    let t = three_copies();
    let h = Heir::of_series(&[&t[0], &t[1]]);
    let to = h.dest("r");
    let ke = key(&h, Who::Escrow);
    let o = quit_in_the_second_of_three(&h, &ke, &to);
    let verdict = o
        .stdout
        .lines()
        .find(|l| l.starts_with("RESTORE STOPPED at your request: "))
        .unwrap_or_else(|| panic!("{}", o.all()));
    assert!(
        verdict.contains(&format!("did not begin unit(s) {UNIT_C}")),
        "{verdict}"
    );
    let line = printed_command(&o.stdout);
    let want = format!(
        " --restore --key KEY --unit {UNIT_B} --unit {UNIT_C} --to {}",
        to.display()
    );
    assert!(line.ends_with(&want), "{want}\n{line}");
    h.load(&t[1].label);
    let o = run_printed(&h, &line, &ke);
    assert_eq!(o.code, 0, "{line}\n{}", o.all());
    assert!(
        !o.all().contains(&format!(">>> Unit {UNIT_A} ")),
        "{}",
        o.all()
    );
    assert_restored(&t[1], UNIT_B, &to.join(UNIT_B));
    assert_restored(&t[1], UNIT_C, &to.join(UNIT_C));
}

/// Item 363 (Q110, C's gap): after a quit, the original `--all` run again is
/// refused at the unit it finished, and the refusal names the unit that
/// stopped short AND the unit not begun (it named only the units whose
/// directory holds a list, and charlie was never named again); the command
/// it names runs.
#[test]
fn a_refused_rerun_of_several_names_the_units_not_begun_as_well() {
    let t = three_copies();
    let h = Heir::of_series(&[&t[0], &t[1]]);
    let to = h.dest("r");
    let ke = key(&h, Who::Escrow);
    quit_in_the_second_of_three(&h, &ke, &to);
    h.load(&t[1].label);
    let o = h.run(&["--restore", "--key", &ke, "--to", dest_str(&to), "--all"]);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains(&format!("{UNIT_A}: whole: every file passes its check")),
        "{}",
        o.all()
    );
    let line = printed_command(&o.stderr);
    let want = format!(
        " --restore --key KEY --unit {UNIT_B} --unit {UNIT_C} --to {}",
        to.display()
    );
    assert!(line.ends_with(&want), "{want}\n{line}");
    let o = run_printed(&h, &line, &ke);
    assert_eq!(o.code, 0, "{line}\n{}", o.all());
    assert_restored(&t[1], UNIT_B, &to.join(UNIT_B));
    assert_restored(&t[1], UNIT_C, &to.join(UNIT_C));
}

/// Item 363 (Q1): a FATAL in the middle of the second of three units (the
/// work directory, on the destination's disk, cannot take a slice) names the
/// command that goes on from that unit, with `--overwrite` (its directory
/// holds no list yet), never "the same command", which is refused, with
/// `--overwrite`, which restores alpha again. Run once there is room, it
/// restores bravo and charlie and leaves alpha alone.
#[test]
fn a_fatal_in_a_restore_of_several_names_the_command_that_goes_on() {
    let t = three_copies();
    let full = &t[1];
    let h = Heir::of(full);
    let to = h.dest("r");
    let ke = key(&h, Who::Escrow);
    let real = heir::host_tool("tee").unwrap();
    h.put_tool(
        "tee",
        &format!(
            "#!/bin/bash\ncase \"$1\" in\n  *{plain})\n    if [ -d {b} ]; then\n      echo x >>\"$FAKE_TAPE/fired.q1-tee\"\n      cat >/dev/null\n      echo \"tee: $1: No space left on device\" >&2\n      exit 1\n    fi ;;\nesac\nexec {real} \"$@\"\n",
            plain = work::PLAIN_CUT,
            b = to.join(UNIT_B).display(),
            real = real.display()
        ),
    );
    let o = h.run(&["--restore", "--key", &ke, "--to", dest_str(&to), "--all"]);
    assert!(h.fired("q1-tee") > 0, "the fault never acted: {}", o.all());
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stderr.contains("FATAL: "), "{}", o.all());
    assert!(
        !o.stderr.contains("run the same command again"),
        "{}",
        o.all()
    );
    assert_restored(full, UNIT_A, &to.join(UNIT_A));
    let line = printed_command(&o.stderr);
    let want = format!(
        " --restore --key KEY --unit {UNIT_B} --unit {UNIT_C} --to {} --overwrite",
        to.display()
    );
    assert!(line.ends_with(&want), "{want}\n{line}");
    h.link_tool("tee", &real);
    let o = run_printed(&h, &line, &ke);
    assert_eq!(o.code, 0, "{line}\n{}", o.all());
    assert!(
        !o.all().contains(&format!(">>> Unit {UNIT_A} ")),
        "{}",
        o.all()
    );
    assert_restored(full, UNIT_B, &to.join(UNIT_B));
    assert_restored(full, UNIT_C, &to.join(UNIT_C));
}

/// Item 363 (Q110 R3): a lost unit's WARNING and verdict allow the directory
/// where an earlier run of it stopped short, beside a new or empty one, and
/// keep the literal `--unit NAME --to DIR/NAME`; that command, run on a good
/// copy into the directory where bravo stopped, continues it.
#[test]
fn a_lost_units_words_allow_the_directory_where_it_stopped_short() {
    let t = two();
    let copy1 = Heir::of(t);
    let dest = copy1.dest("r");
    all_with_a_slice_of_each_unit_damaged(t, &dest);
    let copy2 = with_envelope_pair_flipped(t, tenant_b_envelope(t));
    let ke = key(&copy2, Who::Escrow);
    let o = copy2.run(&["--restore", "--key", &ke, "--to", dest_str(&dest), "--all"]);
    assert_eq!(o.code, 1, "{}", o.all());
    let allows = "or the one where an earlier run of it stopped short";
    assert!(
        o.stderr
            .lines()
            .any(|l| l.contains(LOST_WORDS) && l.contains(allows) && l.contains(LOST_INTO_DIR)),
        "the WARNING: {}",
        o.all()
    );
    assert!(
        o.stdout.lines().any(|l| l.starts_with("RESTORE INCOMPLETE")
            && l.contains(UNIT_B)
            && l.contains(allows)
            && l.contains(LOST_INTO_DIR)),
        "the verdict: {}",
        o.all()
    );
    let copy3 = Heir::of(t);
    let into = dest.join(UNIT_B);
    let o = copy3.run(&[
        "--restore",
        "--key",
        &key(&copy3, Who::Escrow),
        "--unit",
        UNIT_B,
        "--to",
        dest_str(&into),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_B, &into);
}

/// Item 363 (Q111): File 1 tells the heir that a restore that stopped part
/// way is finished by the command its last lines print (for one unit, the
/// same command), never by running it again with `--overwrite`, which for a
/// restore of several restores the finished units again.
#[test]
fn file_1_finishes_a_stopped_restore_by_the_command_it_printed() {
    let text = String::from_utf8_lossy(&two().files[1]).into_owned();
    assert!(
        !text.contains("running it again with --overwrite"),
        "File 1 still says --overwrite"
    );
    assert!(
        text.contains("finished by the") && text.contains("command its last lines print"),
        "File 1 names the printed command"
    );
}

// ---- r28-delta: words of a printed command ----

/// Run `body` after the named parts of the shipped script, under `LC_ALL=C`.
fn with_parts(names: &[&str], body: &str) -> String {
    let o = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!(
            "set -euo pipefail\nexport LC_ALL=C\n{}\n{body}",
            script_parts(names)
        ))
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{}",
        String::from_utf8_lossy(&o.stderr).into_owned()
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// r28-delta printed-3: the `--where` command names the unit whole (a name may
/// be 200 bytes and `safe_str` cuts at 120), and one with a control byte is
/// not printed as a command. Every `--where` of a unit comes from it.
#[test]
fn a_printed_where_command_names_a_long_unit_whole() {
    let long = format!("{}/{}/{}", "a".repeat(60), "b".repeat(60), "c".repeat(60));
    let names = ["safe_str", "qword", "where_command"];
    let out = with_parts(
        &names,
        &format!("SELF='bash R.sh'; where_command {long}; printf '%s' \"$REPLY\""),
    );
    assert_eq!(out, format!("bash R.sh --where {long} --key KEY"));
    let out = with_parts(
        &names,
        "SELF='bash R.sh'; where_command $'a\\001b'; printf '%s' \"$REPLY\"",
    );
    assert!(
        out.contains("no command is printed: ") && out.contains("control byte"),
        "{out}"
    );
    assert!(!out.contains("bash R.sh"), "{out}");
    let text = tapectl::volume::heir::RESTORE_SH;
    assert!(!text.contains("--where $(safe_str"), "a cut name");
    assert!(
        text.matches("where_command \"$U_NAME\"").count() == 2,
        "the prompt and the end of a run"
    );
}

/// r28-delta printed-2: the `chmod +x` for an age with no execute bit names
/// its path as a shell reads it back (a kit on a stick named `HEIR KIT`).
#[test]
fn the_printed_chmod_quotes_the_path_of_the_age() {
    let dir = tempfile::tempdir().unwrap();
    let kit = dir.path().join("HEIR KIT");
    std::fs::create_dir(&kit).unwrap();
    std::fs::write(kit.join("age"), "#!/bin/sh\n").unwrap();
    let out = with_parts(
        &["safe_str", "qword", "sudo_path_hint", "age_cannot_run"],
        &format!(
            "command() {{ printf '%s\\n' '{}'; }}\nSUDO_USER=\nage_cannot_run 126 'bash: age: Permission denied'\nprintf '%s' \"$AGE_CANNOT\"",
            kit.join("age").display()
        ),
    );
    assert!(
        out.contains(&format!("(chmod +x '{}')", kit.join("age").display())),
        "{out}"
    );
}

/// What a bsdtar and a BusyBox tar lose, as measured as root in a container:
/// the time of a folder that already exists (bsdtar), the owner of a symbolic
/// link (BusyBox).
#[test]
fn what_bsdtar_and_busybox_lose_is_said_as_measured() {
    for (version, lost) in [
        (
            "bsdtar 3.8.5 - libarchive 3.8.5",
            "the time of a folder that already exists, silently, so the unit's top folder gets the time of the restore",
        ),
        (
            "tar (busybox) 1.37.0",
            "as root a symbolic link is left owned by root, silently",
        ),
    ] {
        let out = with_parts(
            &["tar_init"],
            &format!("tar() {{ echo '{version}'; }}\ntar_init\nprintf '%s' \"$TAR_LOSES\""),
        );
        assert!(out.contains(lost), "{version}: {out}");
    }
}

/// The stream is in byte order, so `z.txt` stands between the folder `z` and
/// `z/h`. With the flags `tar_init` picks for the host's GNU tar, an ordinary
/// user gets `z/h` in a folder recorded 0555, and each folder's recorded mode
/// and time stand. A GNU tar that refuses `--delay-directory-restore` is
/// given its other flags alone, and what that loses is said.
#[test]
fn tar_sets_every_folder_as_it_ends_and_an_old_gnu_tar_is_not_given_the_flag() {
    let dir = tempfile::tempdir().unwrap();
    let real = heir::host_tool("tar").unwrap();
    let old = dir.path().join("old");
    std::fs::create_dir(&old).unwrap();
    std::fs::write(
        old.join("tar"),
        format!(
            "#!/bin/bash\nfor a; do [ \"$a\" != --delay-directory-restore ] || {{ echo 'tar: unrecognized option' >&2; exit 64; }}; done\nexec {} \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    let body = format!(
        "cd '{d}'; chmod 755 old/tar; mkdir -p s/w s/z out\n\
         for n in w z; do echo beside >s/$n.txt; echo inside >s/$n/h; done\n\
         touch -d @1000000000 s/w s/z; chmod 755 s/w; chmod 555 s/z\n\
         printf '%s\\n' ./ ./w ./w.txt ./w/h ./z ./z.txt ./z/h >list\n\
         tar -cf a.tar --format=pax -C s --no-recursion -T list; chmod 755 s/z\n\
         tar_init; echo \"flags ${{TAR_FLAGS[*]}}\"\n\
         tar -x -f - -C out \"${{TAR_FLAGS[@]}}\" <a.tar; echo \"rc $?\"\n\
         cat out/z/h; stat -c '%a %Y' out/w out/z; chmod 755 out/z\n\
         case $TAR_LOSES in *delay-directory*) echo 'not the host tar' ;; esac\n\
         PATH=\"$PWD/old:$PATH\"; hash -r; tar_init; echo \"flags ${{TAR_FLAGS[*]}}\"\n\
         case $TAR_LOSES in *'no --delay-directory-restore, so where'*) echo said ;; esac",
        d = dir.path().display()
    );
    let out = with_parts(&["tar_init"], &body);
    let flags = "flags --numeric-owner -p --xattrs --acls";
    assert_eq!(
        out,
        format!(
            "{flags} --delay-directory-restore\nrc 0\ninside\n755 1000000000\n555 1000000000\n{flags}\nsaid\n"
        )
    );
}

/// The same through a whole restore: in a unit named `inner` the files
/// `inner-hardlink.txt` and `inner-small.txt` stand between the folder `inner`
/// and what is in it, and the folder's time is the recorded one, not the
/// restore's.
#[test]
fn a_folder_with_a_sibling_sorted_before_its_contents_keeps_its_time() {
    let mut shape = Shape::two();
    shape.units[0].0 = "inner".into();
    let t = Tape::build(&shape);
    let h = Heir::of(&t);
    let dest = h.dest("sibling");
    std::thread::sleep(std::time::Duration::from_millis(50));
    let before = std::time::SystemTime::now();
    let o = h.run(&[
        "--restore",
        "--key",
        &key(&h, Who::TenantA),
        "--to",
        dest_str(&dest),
    ]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        dest.join("inner/inner-deep.dat").is_file() && dest.join("inner-small.txt").is_file(),
        "control: the sibling and the contents: {}",
        o.all()
    );
    let time = std::fs::metadata(dest.join("inner"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(time < before, "the time of the restore: {}", o.all());
}

// ---- review 16 (ADR-0012, Q-PIN5): what the script prints, run as printed ----

/// A device no host has: these walks fake `mt` and `mt-st` both, and name no
/// drive that could exist.
const NO_DEVICE: (&str, &str) = ("TAPE_DEVICE", "/dev/nonexistent-nst9");

fn walker(t: &Tape) -> Heir {
    let h = Heir::of(t);
    std::fs::copy(h.bin().join("mt"), h.bin().join("mt-st")).unwrap();
    h
}

fn walk(h: &Heir, args: &[&str]) -> heir::Out {
    h.run_with(args, &[NO_DEVICE])
}

/// Every command `text` names for the heir to run next, each from the script's
/// path on, in order. One that stands in a sentence is not a line to paste.
fn printed_commands(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("TAPE_DEVICE=") && l.contains(" --restore --key KEY "))
        .map(str::to_string)
        .collect()
}

/// Put another copy of the tape in the drive, whole: every tape file as it was
/// recorded.
fn mend(t: &Tape, h: &Heir) {
    for (n, bytes) in t.files.iter().enumerate() {
        h.replace(n, bytes);
    }
}

/// H2: after a restore of several units each damaged unit has its own repair,
/// whole: `--paths-from` with that unit's list, `--to` that unit's folder. The
/// commands, run exactly as printed on another copy, end with every file of
/// both units right and nothing in the folder above them. (It said "the list
/// is the one repair: give it to --paths-from" of two lists, and with the
/// `--to` of the run the files went into the parent, `RESTORE COMPLETE`.)
#[test]
fn each_damaged_unit_of_several_has_its_own_whole_repair_command() {
    let t = two();
    let h = walker(t);
    h.flip(slice_pos(t, UNIT_A, 1), 300);
    h.flip(slice_pos(t, UNIT_B, 2), 300);
    let to = h.dest("Backup Disk");
    let ke = key(&h, Who::Escrow);
    let o = walk(
        &h,
        &["--restore", "--key", &ke, "--to", dest_str(&to), "--all"],
    );
    assert_eq!(o.code, 1, "{}", o.all());
    let cmds = printed_commands(&o.stdout);
    assert_eq!(cmds.len(), 2, "one repair for each unit: {}", o.all());
    for (cmd, unit) in cmds.iter().zip([UNIT_A, UNIT_B]) {
        let own = to.join(unit);
        assert!(
            cmd.ends_with(&format!(
                " --paths-from '{0}/.tapectl-damaged-files.txt' --to '{0}'",
                own.display()
            )),
            "{unit}: {cmd}"
        );
    }
    assert!(
        !o.stdout.contains("give it to --paths-from"),
        "{}",
        o.stdout
    );
    mend(t, &h);
    for cmd in &cmds {
        let o = run_printed(&h, cmd, &ke);
        assert_eq!(o.code, 0, "{cmd}\n{}", o.all());
        assert!(o
            .stdout
            .contains("RESTORE COMPLETE: the named path(s) of unit "));
        assert!(!o.all().contains("NOT repaired"), "{}", o.all());
    }
    for unit in [UNIT_A, UNIT_B] {
        assert_restored(t, unit, &to.join(unit));
        assert!(!to.join(unit).join(".tapectl-damaged-files.txt").exists());
    }
    let mut top: Vec<_> = std::fs::read_dir(&to)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    top.sort();
    assert_eq!(top, [UNIT_A, UNIT_B], "nothing beside the units' folders");
}

/// H2: a repair given a list that lies in a unit's folder under its `--to`
/// writes into the folder above. It says so before it reads the tape (here
/// with no cartridge in the drive), and its verdict says it again and gives
/// the command that does repair the unit's folder; a copy of the list kept
/// elsewhere is told apart the same way. The right command says none of it.
#[test]
fn a_repair_into_the_folder_above_the_list_says_so_before_the_tape_and_at_the_end() {
    let t = two();
    let h = walker(t);
    h.flip(slice_pos(t, UNIT_B, 2), 300);
    let to = h.dest("r");
    let ke = key(&h, Who::Escrow);
    let o = walk(
        &h,
        &["--restore", "--key", &ke, "--to", dest_str(&to), "--all"],
    );
    assert_eq!(o.code, 1, "{}", o.all());
    let own = to.join(UNIT_B);
    let list = own.join(".tapectl-damaged-files.txt");
    let copy = h.root.path().join("list-on-a-stick.txt");
    std::fs::copy(&list, &copy).unwrap();
    mend(t, &h);
    for given in [&list, &copy] {
        let args = [
            "--restore",
            "--key",
            &ke,
            "--paths-from",
            dest_str(given),
            "--to",
            dest_str(&to),
        ];
        let warned = format!("does NOT repair {}", own.display());
        h.no_medium(true);
        let o = walk(&h, &args);
        assert_ne!(o.code, 0, "control: no cartridge: {}", o.all());
        assert!(
            o.stderr.contains("WARNING") && o.stderr.contains(&warned),
            "before the tape is read: {}",
            o.all()
        );
        h.no_medium(false);
        let o = walk(&h, &args);
        assert_eq!(o.code, 0, "{}", o.all());
        assert!(o.stderr.contains(&warned), "{}", o.all());
        let at = o
            .stdout
            .find("RESTORE COMPLETE")
            .unwrap_or_else(|| panic!("{}", o.all()));
        let end = &o.stdout[at..];
        assert!(
            end.contains(&format!(
                "NOT into the folder {}, which was NOT repaired",
                own.display()
            )),
            "{}",
            o.all()
        );
        assert!(list.is_file(), "the unit's own list still stands");
        // What the run wrote beside the unit's folder, out of the way.
        for (name, _) in unit_files(t, UNIT_B) {
            let _ = std::fs::remove_file(to.join(name));
        }
        let cmds = printed_commands(end);
        assert_eq!(cmds.len(), 1, "{end}");
        if given == &copy {
            let o = run_printed(&h, &cmds[0], &ke);
            assert_eq!(o.code, 0, "{}\n{}", cmds[0], o.all());
            assert!(!o.all().contains("NOT repair"), "{}", o.all());
        }
    }
    assert!(!list.exists());
    assert_restored(t, UNIT_B, &own);
}

/// Ctrl-C in the second of three units: the unit is partly restored and has no
/// list. Where the first left one, the same command was refused with "it is
/// not an earlier run of this unit that stopped short", which it was, and named
/// the other two as all that was left: that command ended RESTORE COMPLETE with
/// the second in part. Every command the refusal prints now, run in order, ends
/// with every file of all three. With no list anywhere the same command is
/// refused before the key is used, and says when to give `--overwrite`.
#[test]
fn a_restore_of_several_stopped_by_a_signal_is_gone_on_with_as_printed() {
    let t = &three_copies()[1];
    for damaged in [true, false] {
        let h = walker(t);
        let ke = key(&h, Who::Escrow);
        let to = h.dest("r");
        let args = ["--restore", "--key", &ke, "--to", dest_str(&to), "--all"];
        if damaged {
            h.flip(slice_pos(t, UNIT_A, 1), 300);
        }
        stopped_at(&h, &args, slice_pos(t, UNIT_B, unit_slices(t, UNIT_B)));
        assert_eq!(damaged_list(&to.join(UNIT_A)).is_empty(), !damaged);
        let got = heir::tree(&to.join(UNIT_B)).len();
        assert!(
            got > 0 && got < unit_files(t, UNIT_B).len(),
            "control: {got} file(s) of {UNIT_B}"
        );
        mend(t, &h);
        let o = walk(&h, &args);
        assert_eq!(o.code, 1, "{}", o.all());
        if damaged {
            assert!(
                o.stderr.contains(&format!("{UNIT_B}: NOT whole: ")),
                "{}",
                o.all()
            );
            let cmds = printed_commands(&o.stderr);
            assert_eq!(cmds.len(), 2, "{}", o.all());
            let first = format!(
                " --unit {UNIT_B} --to {} --overwrite",
                to.join(UNIT_B).display()
            );
            assert!(cmds[0].ends_with(&first), "{}", cmds[0]);
            let rest = format!(" --unit {UNIT_A} --unit {UNIT_C} --to {}", to.display());
            assert!(cmds[1].ends_with(&rest), "{}", cmds[1]);
            for cmd in &cmds {
                let o = run_printed(&h, cmd, &ke);
                assert_eq!(o.code, 0, "{cmd}\n{}", o.all());
            }
        } else {
            let words =
                "where it was stopped (Ctrl-C, kill) and printed none, the same command with --overwrite";
            assert!(o.stderr.contains(words), "{}", o.all());
            let o = walk(&h, &[&args[..], &["--overwrite"]].concat());
            assert_eq!(o.code, 0, "{}", o.all());
        }
        for unit in [UNIT_A, UNIT_B, UNIT_C] {
            assert_restored(t, unit, &to.join(unit));
        }
    }
}

/// The same refusal after a run with `--no-file-check` in which tar failed in
/// the first of three units, or the first two, and the third got a list; the
/// same run again, or without that flag. Every unit whose files do not pass is
/// named, with one command for them that carries the check, a whole one is said
/// to be whole and not restored again, and what is printed, followed, ends with
/// every file. The unit named was the last without a list, or none.
#[test]
fn an_unchecked_restore_of_several_given_again_names_every_unit_that_is_short() {
    for (both, again_unchecked) in [(false, true), (false, false), (true, true), (true, false)] {
        short_units_are_named(both, again_unchecked);
    }
}

fn short_units_are_named(both: bool, again_unchecked: bool) {
    let what = format!("both {both}, again unchecked {again_unchecked}");
    let t = &three_copies()[1];
    let h = walker(t);
    let ke = key(&h, Who::Escrow);
    let to = h.dest("r");
    let victim = "a-symlink";
    if both {
        let real = heir::host_tool("tar").unwrap();
        h.put_tool(
            "tar",
            &format!(
                "#!/bin/bash\ncase \"$*\" in\n  *\"-C {a}\"* | *\"-C {b}\"*)\n    {real} \"$@\"\n    rm -f -- '{a}/{victim}' '{b}/{victim}'\n    echo 'tar: x: Cannot open' >&2\n    exit 2 ;;\nesac\nexec {real} \"$@\"\n",
                a = to.join(UNIT_A).display(),
                b = to.join(UNIT_B).display(),
                real = real.display()
            ),
        );
    } else {
        losing_tar(&h, &to.join(UNIT_A), victim, "tar: x: Cannot open");
    }
    h.flip(slice_pos(t, UNIT_C, 1), 300);
    let args = [
        "--restore",
        "--key",
        &ke,
        "--to",
        dest_str(&to),
        "--all",
        "--no-file-check",
    ];
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(std::fs::symlink_metadata(to.join(UNIT_A).join(victim)).is_err());
    real_tar(&h);
    mend(t, &h);
    // A folder of the whole unit that cannot be entered is opened to be
    // checked, and closed again.
    let closed = to.join(UNIT_B).join("dir\\one");
    let mode = std::fs::metadata(&closed).unwrap().permissions();
    std::fs::set_permissions(&closed, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let o = walk(&h, &args[..if again_unchecked { 7 } else { 6 }]);
    assert_eq!(o.code, 1, "{what}: {}", o.all());
    let left = std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(&closed).unwrap());
    assert_eq!(left & 0o7777, 0, "{what}");
    std::fs::set_permissions(&closed, mode).unwrap();
    assert!(
        o.stderr
            .contains("first move aside a directory that holds another version"),
        "{what}: {}",
        o.all()
    );
    let cmds = printed_commands(&o.stderr);
    assert_eq!(cmds.len(), 2, "{what}: {}", o.all());
    let short = format!("{UNIT_B}: NOT whole: ");
    let whole = format!("{UNIT_B}: whole: ");
    assert!(
        o.stderr.contains(&format!("{UNIT_A}: NOT whole: "))
            && o.stderr.contains(if both { &short } else { &whole }),
        "{what}: {}",
        o.all()
    );
    let want = if both {
        format!(
            " --unit {UNIT_A} --unit {UNIT_B} --to {} --overwrite",
            to.display()
        )
    } else {
        format!(
            " --unit {UNIT_A} --to {} --overwrite",
            to.join(UNIT_A).display()
        )
    };
    assert!(cmds[0].ends_with(&want), "{want}\n{}", cmds[0]);
    for cmd in &cmds {
        assert!(!cmd.contains("--no-file-check"), "{cmd}");
        let o = run_printed(&h, cmd, &ke);
        assert_eq!(o.code, 0, "{cmd}\n{}", o.all());
    }
    assert!(std::fs::symlink_metadata(to.join(UNIT_A).join(victim)).is_ok());
    for unit in [UNIT_A, UNIT_B, UNIT_C] {
        assert_restored(t, unit, &to.join(unit));
    }
}

/// A unit's folder that something filled while an earlier unit of the same run
/// was restored is refused when its turn comes, and what is in it is left.
#[test]
fn a_units_folder_filled_during_the_run_is_not_written_over() {
    let t = &three_copies()[1];
    let h = walker(t);
    let ke = key(&h, Who::Escrow);
    let to = h.dest("r");
    let (a, b) = (to.join(UNIT_A), to.join(UNIT_B));
    let real = heir::host_tool("tar").unwrap();
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\ncase \"$*\" in\n  *\"-C {a}\"*) mkdir -p '{b}'; echo mine >'{b}/notes.txt' ;;\nesac\nexec {real} \"$@\"\n",
            a = a.display(),
            b = b.display(),
            real = real.display()
        ),
    );
    let args = ["--restore", "--key", &ke, "--to", dest_str(&to), "--all"];
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains(&format!("FATAL: {} is not empty", b.display())),
        "{}",
        o.all()
    );
    assert_eq!(std::fs::read(b.join("notes.txt")).unwrap(), b"mine\n");
    assert_restored(t, UNIT_A, &a);
}

/// Another version's list lies in the second of three units' folder. A restore
/// of all three says whose it is and leaves it, names the first unit's command
/// (and the third's, not begun), restores nothing that is whole, and once that
/// is done prints no command. Only `--overwrite` puts this version over the
/// other's restore, and says so.
#[test]
fn another_versions_list_in_a_units_folder_is_said_and_left() {
    let t = &three_copies()[1];
    for third in [true, false] {
        let h = walker(t);
        let ke = key(&h, Who::Escrow);
        let to = h.dest("r");
        let args = ["--restore", "--key", &ke, "--to", dest_str(&to), "--all"];
        h.flip(slice_pos(t, UNIT_A, 1), 300);
        h.flip(slice_pos(t, UNIT_B, 2), 300);
        assert_eq!(walk(&h, &args).code, 1);
        mend(t, &h);
        let list = to.join(UNIT_B).join(".tapectl-damaged-files.txt");
        let other =
            std::fs::read_to_string(&list)
                .unwrap()
                .replacen("\tversion=1\n", "\tversion=2\n", 1);
        std::fs::write(&list, &other).unwrap();
        if !third {
            std::fs::remove_dir_all(to.join(UNIT_C)).unwrap();
        }
        let said = "the damaged-file list in it is not this unit's and version's, but another restore's (unit=bravo-unit, uuid=";
        let o = walk(&h, &args);
        assert_eq!(o.code, 1, "{}", o.all());
        assert!(
            o.stderr.contains(&format!("{UNIT_B}: {said}")) && o.stderr.contains("version=2)"),
            "{}",
            o.all()
        );
        let cmds = printed_commands(&o.stderr);
        assert_eq!(cmds.len(), 1, "{}", o.all());
        let want = if third {
            format!(" --unit {UNIT_A} --to {}", to.join(UNIT_A).display())
        } else {
            format!(" --unit {UNIT_A} --unit {UNIT_C} --to {}", to.display())
        };
        assert!(cmds[0].ends_with(&want), "{want}\n{}", cmds[0]);
        let o = run_printed(&h, &cmds[0], &ke);
        assert_eq!(o.code, 0, "{}", o.all());
        for unit in [UNIT_A, UNIT_C] {
            assert_restored(t, unit, &to.join(unit));
        }
        // `--all` once more: a list is there, and no command is left to give.
        let o = walk(&h, &args);
        assert_eq!(o.code, 1, "{}", o.all());
        assert!(o.stderr.contains(said), "{}", o.all());
        assert!(printed_commands(&o.stderr).is_empty(), "{}", o.all());
        assert_eq!(std::fs::read_to_string(&list).unwrap(), other);

        let own = to.join(UNIT_B);
        let one = [
            "--restore",
            "--key",
            &ke,
            "--unit",
            UNIT_B,
            "--to",
            dest_str(&own),
        ];
        let o = walk(&h, &one);
        assert_eq!(o.code, 1, "{}", o.all());
        assert!(
            o.stderr.contains(said) && !o.stderr.contains("--overwrite"),
            "{}",
            o.all()
        );
        assert_eq!(std::fs::read_to_string(&list).unwrap(), other);
        let o = walk(&h, &[&one[..], &["--overwrite"]].concat());
        assert_eq!(o.code, 0, "{}", o.all());
        assert!(
            o.stderr.contains(said) && o.stderr.contains("puts version 1 of unit bravo-unit over"),
            "{}",
            o.all()
        );
        assert_restored(t, UNIT_B, &own);
    }
}

/// Ctrl-C while the third unit's first slice is read: its folder is there and
/// empty. It is not begun, and the command that goes on names it.
#[test]
fn a_unit_whose_folder_is_empty_after_a_stop_is_not_begun() {
    let t = &three_copies()[1];
    let h = walker(t);
    let ke = key(&h, Who::Escrow);
    let to = h.dest("r");
    let args = ["--restore", "--key", &ke, "--to", dest_str(&to), "--all"];
    h.flip(slice_pos(t, UNIT_A, 1), 300);
    stopped_at(&h, &args, slice_pos(t, UNIT_C, 1));
    let begun = std::fs::read_dir(to.join(UNIT_C)).map(|d| d.count());
    assert_eq!(begun.ok(), Some(0), "control: the folder is there, empty");
    mend(t, &h);
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!("{UNIT_C} (not begun)")),
        "{}",
        o.all()
    );
    let cmd = printed_command(&o.stderr);
    let o = run_printed(&h, &cmd, &ke);
    assert_eq!(o.code, 0, "{}", o.all());
    for unit in [UNIT_A, UNIT_B, UNIT_C] {
        assert_restored(t, unit, &to.join(unit));
    }
}

/// A repair whose list is a copy in a folder under its own `--to` is right: it
/// is not said to go into the folder above the list.
#[test]
fn a_repair_from_a_copy_of_the_list_under_its_folder_is_not_called_wrong() {
    let t = two();
    let h = walker(t);
    h.flip(slice_pos(t, UNIT_B, 2), 300);
    let to = h.dest("r");
    let kb = key(&h, Who::TenantB);
    let args = ["--restore", "--key", &kb, "--to", dest_str(&to)];
    assert_eq!(walk(&h, &args).code, 1);
    let copy = to.join("lists/.tapectl-damaged-files.txt");
    std::fs::create_dir(to.join("lists")).unwrap();
    std::fs::copy(to.join(".tapectl-damaged-files.txt"), &copy).unwrap();
    mend(t, &h);
    let o = walk(
        &h,
        &[&args[..], &["--paths-from", dest_str(&copy)]].concat(),
    );
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!o.all().contains("NOT repair"), "{}", o.all());
    assert_restored(t, UNIT_B, &to);
}

/// A repair into the folder above the list that leaves damage of its own: its
/// verdict names one command, the repair of the unit's folder, which ends with
/// every file there.
#[test]
fn a_repair_into_the_folder_above_that_leaves_damage_names_the_right_one_alone() {
    let t = two();
    let h = walker(t);
    h.flip(slice_pos(t, UNIT_B, 2), 300);
    let to = h.dest("r");
    let ke = key(&h, Who::Escrow);
    let args = ["--restore", "--key", &ke, "--to", dest_str(&to)];
    assert_eq!(walk(&h, &[&args[..], &["--all"]].concat()).code, 1);
    let own = to.join(UNIT_B);
    let list = own.join(".tapectl-damaged-files.txt");
    let o = walk(
        &h,
        &[&args[..], &["--paths-from", dest_str(&list)]].concat(),
    );
    assert_eq!(o.code, 1, "{}", o.all());
    let at = o.stdout.find("RESTORE INCOMPLETE").unwrap();
    let end = &o.stdout[at..];
    for words in [
        "restore them from another copy, by the last command below",
        &format!(
            "NOT into the folder {}, which was NOT repaired",
            own.display()
        ),
    ] {
        assert!(end.contains(words), "{words}\n{}", o.all());
    }
    let cmds = printed_commands(end);
    assert_eq!(cmds.len(), 1, "{}", o.all());
    mend(t, &h);
    let o = run_printed(&h, &cmds[0], &ke);
    assert_eq!(o.code, 0, "{}\n{}", cmds[0], o.all());
    assert_restored(t, UNIT_B, &own);
}

/// A regular file of `UNIT_B` and a slice that does not hold it.
fn a_file_and_another_slice(t: &Tape, h: &Heir, key_file: &str) -> (&'static str, usize) {
    let victim = "inner/mid-3.dat";
    let rows = list_rows(h, key_file, UNIT_B);
    let holds = row(&rows, victim).1;
    let other = if holds == 2 { 3 } else { 2 };
    assert!(other <= unit_slices(t, UNIT_B), "control: {rows:?}");
    (victim, other)
}

/// tar for the restore into `under`: the real one, then `victim` is lost and
/// it ends 2, with `words` on its standard error.
fn losing_tar(h: &Heir, under: &Path, victim: &str, words: &str) {
    let real = heir::host_tool("tar").unwrap();
    h.put_tool(
        "tar",
        &format!(
            "#!/bin/bash\ncase \"$*\" in\n  *\"-C {under}/{work}\"*) exec {real} \"$@\" ;;\n  *\"-C {under}\"*)\n    {real} \"$@\"\n    rm -f -- '{under}/{victim}'\n    echo '{words}' >&2\n    exit 2 ;;\nesac\nexec {real} \"$@\"\n",
            under = under.display(),
            work = work::DIR,
            real = real.display()
        ),
    );
}

fn real_tar(h: &Heir) {
    h.link_tool("tar", &heir::host_tool("tar").unwrap());
}

const TAR_FAILED_SAID: &str = "RESTORE INCOMPLETE: tar ended with a status other than 0";

/// H1: one unit, `--no-file-check`, a slice damaged AND a tar that failed: the
/// verdict says both, tar's first, and names the run with the file check, and
/// no repair. The walk (that run on the same copy, then the repair it prints
/// on the other) ends with every file. So it does with the first command given
/// twice: the second run goes on from the list, no longer knows of tar, and
/// printed the repair of the list, which ended `RESTORE COMPLETE` with tar's
/// file missing.
#[test]
fn a_tar_that_failed_is_in_the_verdict_beside_the_damaged_paths() {
    let t = two();
    for twice in [false, true] {
        let h = walker(t);
        let kb = key(&h, Who::TenantB);
        let (victim, bad) = a_file_and_another_slice(t, &h, &kb);
        h.flip(slice_pos(t, UNIT_B, bad), 300);
        let to = h.dest("r");
        losing_tar(&h, &to, victim, "tar: x: Cannot open: Permission denied");
        let args = ["--restore", "--key", &kb, "--to", dest_str(&to)];
        let unchecked = [&args[..], &["--no-file-check"]].concat();
        let mut o = walk(&h, &unchecked);
        assert_eq!(o.code, 1, "{}", o.all());
        assert!(!to.join(victim).exists(), "control");
        let tar_at = o
            .stdout
            .find(TAR_FAILED_SAID)
            .unwrap_or_else(|| panic!("tar's failure is in no verdict: {}", o.all()));
        let dam_at = o.stdout.find("are damaged or left out").unwrap();
        assert!(tar_at < dam_at, "{}", o.stdout);
        assert!(
            o.stdout[dam_at..].contains("only if the run above leaves them"),
            "{}",
            o.stdout
        );
        real_tar(&h);
        if twice {
            assert!(printed_commands(&o.stdout).is_empty(), "{}", o.stdout);
            o = walk(&h, &unchecked);
            assert_eq!(o.code, 1, "{}", o.all());
            assert!(!to.join(victim).exists(), "control: it is on no list");
        }
        unchecked_way(&o);
        let o = walk(&h, &[&args[..], &["--overwrite"]].concat());
        assert_eq!(o.code, 1, "the slice is still bad: {}", o.all());
        assert!(to.join(victim).exists(), "{}", o.all());
        let cmds = printed_commands(&o.stdout);
        assert_eq!(cmds.len(), 1, "{}", o.all());
        mend(t, &h);
        let o = run_printed(&h, &cmds[0], &kb);
        assert_eq!(o.code, 0, "{}\n{}", cmds[0], o.all());
        assert_restored(t, UNIT_B, &to);
    }
}

/// The end of an incomplete run of one unit under `--no-file-check`: no
/// command is printed, and the way on is the same one with the check.
fn unchecked_way(o: &heir::Out) {
    let way = "Run the same command again without --no-file-check and with --overwrite";
    assert_eq!(o.stdout.matches(way).count(), 1, "{}", o.all());
    assert!(printed_commands(&o.stdout).is_empty(), "{}", o.stdout);
}

/// A path restore left its path on a list, and the unit is then restored into
/// the same folder with `--no-file-check`: that run goes on from the list and
/// restores what it names alone. It printed the repair of the list, which
/// ended `RESTORE COMPLETE` with most of the unit never restored. As it says
/// now, the run with the check restores the unit whole.
#[test]
fn an_unchecked_run_that_goes_on_from_a_path_runs_list_names_the_run_with_the_check() {
    let t = two();
    let h = walker(t);
    let kb = key(&h, Who::TenantB);
    let victim = "inner/mid-3.dat";
    let bad = row(&list_rows(&h, &kb, UNIT_B), victim).1;
    h.flip(slice_pos(t, UNIT_B, bad), 300);
    let to = h.dest("r");
    let args = [
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&to),
        "--unit",
        UNIT_B,
    ];
    let o = walk(&h, &[&args[..], &["--path", victim]].concat());
    assert_eq!(o.code, 1, "{}", o.all());
    assert_eq!(damaged_list(&to), [victim], "control: {}", o.all());
    mend(t, &h);
    let o = walk(&h, &[&args[..], &["--no-file-check"]].concat());
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(!to.join("notes.txt").exists(), "control: {}", o.all());
    unchecked_way(&o);
    let o = walk(&h, &[&args[..], &["--overwrite"]].concat());
    assert_eq!(o.code, 0, "{}", o.all());
    assert_restored(t, UNIT_B, &to);
}

/// The same for named paths and for a repair: under `--no-file-check` each
/// says what the run with the check does with them, and names no repair.
#[test]
fn an_unchecked_run_of_named_paths_says_what_the_run_with_the_check_does() {
    let t = two();
    let h = walker(t);
    let kb = key(&h, Who::TenantB);
    let victim = "inner/mid-3.dat";
    let bad = row(&list_rows(&h, &kb, UNIT_B), victim).1;
    h.flip(slice_pos(t, UNIT_B, bad), 300);
    let to = h.dest("r");
    let list = to.join(".tapectl-damaged-files.txt");
    let args = ["--restore", "--key", &kb, "--to", dest_str(&to)];
    let path = ["--unit", UNIT_B, "--path", victim];
    let repair = ["--paths-from", dest_str(&list)];
    for (named, words) in [
        (
            &path[..],
            "it restores the named paths again, and checks them",
        ),
        (
            &repair[..],
            "it restores again what the list names, and checks it",
        ),
    ] {
        let o = walk(&h, &[&args[..], named, &["--no-file-check"]].concat());
        assert_eq!(o.code, 1, "{}", o.all());
        assert!(o.stdout.contains(words), "{words}\n{}", o.all());
        unchecked_way(&o);
    }
    mend(t, &h);
    let o = walk(&h, &[&args[..], &repair, &["--overwrite"]].concat());
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(!list.exists() && to.join(victim).exists(), "{}", o.all());
}

/// A path restore on a cartridge that does not hold the path's slice names the
/// repair of its list; that command, on the one that does, restores it.
#[test]
fn a_path_not_on_this_cartridge_names_the_command_that_restores_it() {
    let t = three_copies();
    let h = Heir::of_series(&[&t[0], &t[1]]);
    let ke = key(&h, Who::Escrow);
    let to = h.dest("r");
    let victim = "inner/mid-3.dat";
    for (more, command) in [
        (&[][..], true),
        (&["--no-file-check", "--overwrite"], false),
    ] {
        let args = [
            "--restore",
            "--key",
            &ke,
            "--to",
            dest_str(&to),
            "--unit",
            UNIT_B,
            "--path",
            victim,
        ];
        let o = walk(&h, &[&args[..], more].concat());
        assert_eq!(o.code, 1, "{}", o.all());
        let said = o.stdout.find("NOT ON THIS CARTRIDGE").unwrap();
        assert!(!to.join(victim).exists(), "control: {}", &o.stdout[said..]);
        let cmds = printed_commands(&o.stdout);
        assert_eq!(cmds.len(), command as usize, "{}", o.all());
        if command {
            h.load(&t[1].label);
            let o = run_printed(&h, &cmds[0], &ke);
            assert_eq!(o.code, 0, "{}\n{}", cmds[0], o.all());
            assert!(to.join(victim).exists(), "{}", o.all());
            std::fs::remove_file(to.join(victim)).unwrap();
            h.load(&t[0].label);
        } else {
            unchecked_way(&o);
        }
    }
}

/// A folder stands where the big unit's FIFO belongs, so the FIFO was read and
/// could not be made: no other copy helps, no repair is printed for that unit
/// (one is for the damaged one), and the advice fits: move the folder away and
/// go on, which then ends with the FIFO made.
#[test]
fn a_unit_with_only_a_file_not_made_has_no_repair_beside_a_damaged_one() {
    use std::os::unix::fs::FileTypeExt;
    let mut shape = Shape::two();
    shape.late_links = true;
    let t = Tape::build(&shape);
    let h = walker(&t);
    let ke = key(&h, Who::Escrow);
    h.flip(slice_pos(&t, UNIT_A, 1), 300);
    let to = h.dest("r");
    let pipe = to.join(UNIT_B).join(heir::LATE_PIPE);
    std::fs::create_dir_all(pipe.join("mine")).unwrap();
    let args = ["--restore", "--key", &ke, "--to", dest_str(&to)];
    let o = walk(&h, &[&args[..], &["--all", "--overwrite"]].concat());
    assert_eq!(o.code, 1, "{}", o.all());
    assert_eq!(
        damaged_list(&to.join(UNIT_B)),
        [heir::LATE_PIPE],
        "{}",
        o.all()
    );
    assert!(
        o.stdout
            .contains("a folder that stands where one of them belongs"),
        "{}",
        o.all()
    );
    let cmds = printed_commands(&o.stdout);
    assert_eq!(cmds.len(), 1, "{}", o.all());
    assert!(
        cmds[0].ends_with(&format!(" --to {}", to.join(UNIT_A).display())),
        "{}",
        cmds[0]
    );
    // Alone: the verdict itself says to move the folder away.
    let to = to.join(UNIT_B);
    let args = [
        "--restore",
        "--key",
        &ke,
        "--to",
        dest_str(&to),
        "--unit",
        UNIT_B,
    ];
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout
            .contains("move away a folder that stands where one belongs"),
        "{}",
        o.all()
    );
    std::fs::remove_dir_all(&pipe).unwrap();
    let o = walk(&h, &args);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(std::fs::symlink_metadata(&pipe)
        .unwrap()
        .file_type()
        .is_fifo());
}

/// H1 for several units: tar failed in one, and a list is there of another
/// (`beside`) or of the same one. One command is printed, tar's line first,
/// with the check and for the units concerned alone; run on the other copy it
/// ends with both units whole.
#[test]
fn the_unit_tar_failed_in_and_the_damaged_one_share_one_command() {
    let t = two();
    for beside in [true, false] {
        let h = walker(t);
        let ke = key(&h, Who::Escrow);
        h.flip(slice_pos(t, if beside { UNIT_A } else { UNIT_B }, 1), 300);
        let to = h.dest("r");
        losing_tar(
            &h,
            &to.join(UNIT_B),
            "notes.txt",
            "tar: x: Cannot open: Permission denied",
        );
        let args = ["--restore", "--key", &ke, "--to", dest_str(&to), "--all"];
        let o = walk(&h, &[&args[..], &["--no-file-check"]].concat());
        assert_eq!(o.code, 1, "{}", o.all());
        assert!(!to.join(UNIT_B).join("notes.txt").exists(), "control");
        assert!(
            o.stdout
                .contains(&format!("{TAR_FAILED_SAID} for unit(s) {UNIT_B}, ")),
            "{}",
            o.all()
        );
        let cmds = printed_commands(&o.stdout);
        assert_eq!(cmds.len(), 1, "{}", o.all());
        let want = if beside {
            format!(
                " --unit {UNIT_A} --unit {UNIT_B} --to {} --overwrite",
                to.display()
            )
        } else {
            format!(
                " --unit {UNIT_B} --to {} --overwrite",
                to.join(UNIT_B).display()
            )
        };
        assert!(cmds[0].ends_with(&want), "{want}\n{}", cmds[0]);
        assert!(!cmds[0].contains("--no-file-check"), "{}", cmds[0]);
        assert!(
            o.stdout
                .contains("restore them from another copy only if the run above leaves them"),
            "{}",
            o.all()
        );
        real_tar(&h);
        mend(t, &h);
        let o = run_printed(&h, &cmds[0], &ke);
        assert_eq!(o.code, 0, "{}\n{}", cmds[0], o.all());
        for unit in [UNIT_A, UNIT_B] {
            assert_restored(t, unit, &to.join(unit));
        }
    }
}

/// H1 at `quit`: the run that stopped says tar's failure too.
#[test]
fn a_tar_that_failed_is_said_when_the_heir_quits() {
    let t = &three_copies()[0];
    let h = Heir::of(t);
    let ke = key(&h, Who::Escrow);
    let to = h.dest("r");
    losing_tar(&h, &to, "empty", "tar: x: Cannot open: Permission denied");
    let o = h.run_prompted(
        &[
            "--restore",
            "--key",
            &ke,
            "--unit",
            UNIT_B,
            "--to",
            dest_str(&to),
            "--no-file-check",
        ],
        |_, _| Some("quit".to_string()),
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(o.stdout.contains("RESTORE STOPPED at your request"));
    assert!(o.stdout.contains(TAR_FAILED_SAID), "{}", o.all());
}

/// The note under H1: a tar given no member at all ends 2 with "This does not
/// look like a tar archive". That is said of nothing: with every slice of the
/// unit left out, neither the note nor the verdict speaks of tar.
#[test]
fn a_tar_given_nothing_is_not_said_to_have_failed() {
    let t = two();
    assert_eq!(unit_slices(t, UNIT_A), 1, "control");
    for check in [true, false] {
        let h = walker(t);
        h.flip(slice_pos(t, UNIT_A, 1), 300);
        let to = h.dest("r");
        let ka = key(&h, Who::TenantA);
        let mut args = vec!["--restore", "--key", &ka, "--to", dest_str(&to)];
        if !check {
            args.push("--no-file-check");
        }
        let o = walk(&h, &args);
        assert_eq!(o.code, 1, "{}", o.all());
        assert!(o.stdout.contains("are damaged or left out"), "{}", o.all());
        assert!(!o.all().contains("tar ended with"), "{}", o.all());
        let cmds = printed_commands(&o.stdout).len();
        assert_eq!(cmds, check as usize, "{}", o.all());
    }
}

const ROOM: &str = "tar: ./x: Cannot write: No space left on device";

/// H5, one unit: a full destination under `--no-file-check`, with a slice left
/// out for a reason of its own. The unit's list is there, so the way on is the
/// same command WITHOUT `--no-file-check`: it goes on from the list and checks
/// every file, so the file tar lost, which is on no list, comes back. What the
/// tape could not give is not called room's. The walk ends with every file.
#[test]
fn a_full_destination_without_the_check_goes_on_from_the_list_with_it() {
    let t = two();
    let h = walker(t);
    let kb = key(&h, Who::TenantB);
    let (victim, bad) = a_file_and_another_slice(t, &h, &kb);
    h.flip(slice_pos(t, UNIT_B, bad), 300);
    let to = h.dest("r");
    losing_tar(&h, &to, victim, ROOM);
    let args = ["--restore", "--key", &kb, "--to", dest_str(&to)];
    let o = walk(&h, &[&args[..], &["--no-file-check"]].concat());
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(!to.join(victim).exists(), "control");
    // The slices the WARNING gives a reason of their own: the damaged one, and
    // the rest of the long member it is part of.
    let reasons: Vec<&str> = o
        .stderr
        .lines()
        .filter(|l| l.starts_with("         slice "))
        .collect();
    let other = reasons
        .iter()
        .filter(|l| !l.contains("tar stopped"))
        .count();
    assert!(
        reasons
            .iter()
            .any(|l| l.contains(&format!("slice {bad}: "))),
        "control: {reasons:?}"
    );
    let at = o
        .stdout
        .find("is full: ")
        .unwrap_or_else(|| panic!("{}", o.all()));
    let end = &o.stdout[at..];
    for needle in [
        "run the same command again without --no-file-check: it continues from the damaged-file list",
        "checks every file of the unit, on the list or not, and restores each that is missing or differs",
        &format!("But {other} slice(s) of the unit were left out for another reason"),
    ] {
        assert!(end.contains(needle), "{needle:?}\n{}", o.all());
    }
    real_tar(&h);
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "the slice is still bad: {}", o.all());
    assert!(to.join(victim).exists(), "{}", o.all());
    let cmds = printed_commands(&o.stdout);
    assert_eq!(cmds.len(), 1, "{}", o.all());
    mend(t, &h);
    let o = run_printed(&h, &cmds[0], &kb);
    assert_eq!(o.code, 0, "{}\n{}", cmds[0], o.all());
    assert_restored(t, UNIT_B, &to);
}

/// H5, several units: the destination fills in the second of three. The
/// printed command carries no `--no-file-check` (nor `--overwrite`), says
/// what it does, and ends, run as printed, with every file of the last two.
#[test]
fn a_full_destination_of_several_without_the_check_prints_the_command_with_it() {
    let t = &three_copies()[1];
    let h = walker(t);
    let ke = key(&h, Who::Escrow);
    let (victim, bad) = a_file_and_another_slice(t, &h, &ke);
    h.flip(slice_pos(t, UNIT_B, bad), 300);
    let to = h.dest("r");
    losing_tar(&h, &to.join(UNIT_B), victim, ROOM);
    let o = walk(
        &h,
        &[
            "--restore",
            "--key",
            &ke,
            "--to",
            dest_str(&to),
            "--all",
            "--no-file-check",
        ],
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert_restored(t, UNIT_A, &to.join(UNIT_A));
    let cmds = printed_commands(&o.stdout);
    assert_eq!(cmds.len(), 1, "{}", o.all());
    assert!(
        cmds[0].ends_with(&format!(
            " --unit {UNIT_B} --unit {UNIT_C} --to {}",
            to.display()
        )),
        "{}",
        cmds[0]
    );
    assert!(
        o.stdout
            .contains("It is given without --no-file-check. It checks every file of the unit"),
        "{}",
        o.stdout
    );
    real_tar(&h);
    mend(t, &h);
    let o = run_printed(&h, &cmds[0], &ke);
    assert_eq!(o.code, 0, "{}\n{}", cmds[0], o.all());
    for unit in [UNIT_A, UNIT_B, UNIT_C] {
        assert_restored(t, unit, &to.join(unit));
    }
}

/// The filed item of ADR-0012 item 368: the command `units_left` names for
/// units that hold a list carries no `--no-file-check`, and says why. Here the
/// same command is given again after a run that left one of two units with a
/// list; as printed it ends with the file tar lost, which is on no list. The
/// other unit has no list and is whole: it is said to be, and not restored
/// again.
#[test]
fn the_units_left_are_gone_on_with_from_their_lists_with_the_check() {
    let t = two();
    let h = walker(t);
    let ke = key(&h, Who::Escrow);
    let (victim, bad) = a_file_and_another_slice(t, &h, &ke);
    h.flip(slice_pos(t, UNIT_B, bad), 300);
    let to = h.dest("r");
    losing_tar(&h, &to.join(UNIT_B), victim, "tar: x: Cannot open");
    let args = [
        "--restore",
        "--key",
        &ke,
        "--to",
        dest_str(&to),
        "--all",
        "--no-file-check",
    ];
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "{}", o.all());
    real_tar(&h);
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("The unit(s) left to restore here: "),
        "control: {}",
        o.all()
    );
    let cmds = printed_commands(&o.stderr);
    assert_eq!(cmds.len(), 1, "{}", o.all());
    assert!(
        o.stderr.contains(&format!("{UNIT_A}: whole: ")),
        "{}",
        o.all()
    );
    let own = format!(" --unit {UNIT_B} --to {}", to.join(UNIT_B).display());
    assert!(cmds[0].ends_with(&own), "{}", cmds[0]);
    assert!(
        o.stderr
            .contains("It is given without --no-file-check: it checks every file of the unit"),
        "{}",
        o.all()
    );
    mend(t, &h);
    for cmd in &cmds {
        assert!(!cmd.contains("--no-file-check"), "{cmd}");
        let o = run_printed(&h, cmd, &ke);
        assert_eq!(o.code, 0, "{cmd}\n{}", o.all());
    }
    for unit in [UNIT_A, UNIT_B] {
        assert_restored(t, unit, &to.join(unit));
    }
}

/// H5 where the unit a run stopped in has no list and one after it, not begun,
/// holds a list of an earlier run: the command carries `--overwrite` for the
/// first, and `--no-file-check` as it was given. That run cannot end complete
/// (a list it goes on from without the check is kept), and names the run with
/// the check, which ends with every file of both.
#[test]
fn a_stopped_run_before_a_later_units_list_comes_to_the_check() {
    let t = two();
    let h = walker(t);
    let ke = key(&h, Who::Escrow);
    h.flip(slice_pos(t, UNIT_B, 2), 300);
    let to = h.dest("r");
    let args = ["--restore", "--key", &ke, "--to", dest_str(&to), "--all"];
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "control: {}", o.all());
    assert!(!damaged_list(&to.join(UNIT_B)).is_empty(), "{}", o.all());
    std::fs::remove_dir_all(to.join(UNIT_A)).unwrap();
    let fault = faults::copy_full(work::PLAIN_CUT);
    h.inject(&fault);
    let o = walk(&h, &[&args[..], &["--no-file-check"]].concat());
    h.assert_fired(&fault, "the plain cut fills");
    let cmds = printed_commands(&o.stderr);
    assert_eq!(cmds.len(), 1, "{}", o.all());
    assert!(
        cmds[0].ends_with(&format!(
            " --unit {UNIT_A} --unit {UNIT_B} --to {} --no-file-check --overwrite",
            to.display()
        )),
        "{}",
        cmds[0]
    );
    h.link_tool(fault.tool(), &heir::host_tool(fault.tool()).unwrap());
    mend(t, &h);
    let o = run_printed(&h, &cmds[0], &ke);
    assert_eq!(o.code, 1, "{}\n{}", cmds[0], o.all());
    let cmds = printed_commands(&o.stdout);
    assert_eq!(cmds.len(), 1, "{}", o.all());
    assert!(!cmds[0].contains("--no-file-check"), "{}", cmds[0]);
    let o = run_printed(&h, &cmds[0], &ke);
    assert_eq!(o.code, 0, "{}\n{}", cmds[0], o.all());
    for unit in [UNIT_A, UNIT_B] {
        assert_restored(t, unit, &to.join(unit));
    }
}

/// The functions `others_missing` needs, over `rows` (kind, path) in `dest`,
/// with `awk` counted: what it lists, and how often awk was started.
fn others_missing_run(dir: &Path, dest: &Path, rows: &[(&str, String)]) -> (Vec<String>, usize) {
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let zero = "0".repeat(64);
    let table: String = rows
        .iter()
        .map(|(k, p)| format!("{k}\t1\t0\t512\t1\t{zero}\t{p}\t\n"))
        .collect();
    std::fs::write(work.join("rows"), table).unwrap();
    let out = with_parts(
        &[
            "AWK_UNESC",
            "unesc",
            "fresh_list",
            "write_held",
            "rows_read",
            "others_missing",
        ],
        &format!(
            "die_io() {{ echo \"die_io: $*\" >&2; exit 3; }}\n\
             WORK={w}; : >\"$WORK/awks\"\n\
             awk() {{ echo x >>\"$WORK/awks\"; command awk \"$@\"; }}\n\
             others_missing \"$WORK/rows\" {d} \"$WORK/out\" named\n\
             cat \"$WORK/awks\"",
            w = work.display(),
            d = dest.display()
        ),
    );
    let listed = std::fs::read_to_string(work.join("out")).unwrap();
    (
        listed.lines().map(str::to_string).collect(),
        out.lines().count(),
    )
}

/// H7: a name with no backslash is its own bytes, so no awk is started for it:
/// 300 folders cost what one does. The control: a name with one costs one.
#[test]
fn a_folder_whose_name_holds_no_backslash_starts_no_awk() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("dest");
    let plain: Vec<(&str, String)> = (0..300).map(|i| ("d", format!("d{i}"))).collect();
    for (_, p) in &plain {
        std::fs::create_dir_all(dest.join(p)).unwrap();
    }
    std::fs::create_dir_all(dest.join("back\\slash")).unwrap();
    let (listed, one) = others_missing_run(dir.path(), &dest, &plain[..1]);
    assert!(listed.is_empty(), "{listed:?}");
    let (listed, all) = others_missing_run(dir.path(), &dest, &plain);
    assert!(listed.is_empty(), "{listed:?}");
    assert_eq!(all, one, "awk runs for 300 folders and for one");
    let mut odd = plain.clone();
    odd.push(("d", "back\\\\slash".into()));
    odd.push(("d", "gone\\\\slash".into()));
    let (listed, with) = others_missing_run(dir.path(), &dest, &odd);
    assert_eq!(listed, ["gone\\\\slash"]);
    assert_eq!(with, one + 2, "control: a backslash is unescaped by awk");
}

/// The filed item of ADR-0012 item 368: a FIFO or a device is there only when
/// what is there is one: a regular file of its name, or a link to one, is not.
#[test]
fn a_special_file_is_there_only_as_its_own_kind() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    for name in ["p-file", "c-file", "b-file", "l-file"] {
        std::fs::write(dest.join(name), "").unwrap();
    }
    let made = std::process::Command::new("mkfifo")
        .arg(dest.join("p-ok"))
        .status();
    assert!(made.unwrap().success());
    std::os::unix::fs::symlink("p-ok", dest.join("p-link")).unwrap();
    std::os::unix::fs::symlink("/dev/null", dest.join("c-link")).unwrap();
    std::os::unix::fs::symlink("nowhere", dest.join("l-ok")).unwrap();
    std::fs::create_dir(dest.join("d-ok")).unwrap();
    let rows: Vec<(&str, String)> = [
        ("p", "p-ok"),
        ("p", "p-file"),
        ("p", "p-link"),
        ("c", "c-file"),
        ("c", "c-link"),
        ("b", "b-file"),
        ("l", "l-ok"),
        ("l", "l-file"),
        ("d", "d-ok"),
    ]
    .map(|(k, p)| (k, p.to_string()))
    .to_vec();
    let (listed, _) = others_missing_run(dir.path(), &dest, &rows);
    assert_eq!(
        listed,
        ["p-file", "p-link", "c-file", "c-link", "b-file", "l-file"]
    );
    // A device that is one, on any host: the host's own /dev/null, as root of
    // the unit's folder.
    let (listed, _) = others_missing_run(dir.path(), Path::new("/dev"), &[("c", "null".into())]);
    assert!(listed.is_empty(), "{listed:?}");
}

/// A tape of two units; the big one's root holds an archived damaged-file
/// list, another unit's or (`own`) one with this very unit's header.
fn with_an_archived_list(own: bool) -> &'static Tape {
    static T: [OnceLock<Tape>; 2] = [OnceLock::new(), OnceLock::new()];
    T[own as usize].get_or_init(|| {
        let mut shape = Shape::two();
        shape.list_member = Some(own);
        Tape::build(&shape)
    })
}

/// Ctrl-C while the script reads tape file `pos`.
fn stopped_at(h: &Heir, args: &[&str], pos: usize) -> heir::Out {
    let o = signalled_at(h, args, pos, "INT");
    assert_eq!(o.code, 130, "{}", o.all());
    o
}

/// The bytes of the unit's own file of the list's name.
fn archived_list(t: &Tape) -> Vec<u8> {
    let own = |f: &&(String, Vec<u8>)| f.0 == heir::LIST_MEMBER.0;
    unit_files(t, UNIT_B).iter().find(own).unwrap().1.clone()
}

/// `sig` at the second read of tape file `pos`, which comes after a first one
/// and a read of `after` (the last pass of a repair).
fn signalled_in_the_last_pass(h: &Heir, args: &[&str], after: usize, pos: usize, sig: &str) {
    let held = faults::held_read(pos);
    let slow = h.root.path().join("state/dd.slow");
    let ops = h.root.path().join("state/ops");
    let _ = std::fs::remove_file(&slow);
    std::fs::write(&ops, "").unwrap();
    let env = [&held.env()[..], &[NO_DEVICE]].concat();
    let mut r = h.spawn(args, &env);
    held.wait(h, &mut r);
    std::fs::remove_file(&slow).unwrap();
    held.release(h);
    held.wait(h, &mut r);
    let read = std::fs::read_to_string(&ops).unwrap();
    assert!(
        read.lines().any(|l| l == format!("dd {after}")),
        "control: the first pass is over: {read}"
    );
    r.send(sig, false);
    held.release(h);
    let o = r.finish();
    assert_ne!(o.code, 0, "{}", o.all());
}

fn signalled_at(h: &Heir, args: &[&str], pos: usize, sig: &str) -> heir::Out {
    let held = faults::held_read(pos);
    // What an earlier held read of this drive left.
    let _ = std::fs::remove_file(h.root.path().join("state/dd.slow"));
    let env = [&held.env()[..], &[NO_DEVICE]].concat();
    let mut r = h.spawn(args, &env);
    held.wait(h, &mut r);
    r.send(sig, false);
    held.release(h);
    r.finish()
}

/// H6: a folder an incomplete restore left, archived as it stood, holds that
/// run's `.tapectl-damaged-files.txt`: a file of the unit. A whole restore
/// leaves it there. A run that leaves damage writes its own list over it, says
/// so, and names it on that list, so the run that finishes the list restores
/// it; that run removes nothing. With the file check and without it, and also
/// where the archived list has this unit's own header.
#[test]
fn a_units_own_damaged_file_list_is_restored_by_the_run_that_finishes_this_ones() {
    let name = heir::LIST_MEMBER.0;
    for (own, check) in [(false, true), (false, false), (true, true), (true, false)] {
        let what = format!("own header {own}, check {check}");
        let t = with_an_archived_list(own);
        let h = walker(t);
        let kb = key(&h, Who::TenantB);
        let to = h.dest("whole");
        let o = walk(&h, &["--restore", "--key", &kb, "--to", dest_str(&to)]);
        assert_eq!(o.code, 0, "{what}: {}", o.all());
        assert_restored(t, UNIT_B, &to);

        let rows = list_rows(&h, &kb, UNIT_B);
        let bad = if row(&rows, name).1 == 2 { 3 } else { 2 };
        h.flip(slice_pos(t, UNIT_B, bad), 300);
        let to = h.dest("damaged");
        let args = ["--restore", "--key", &kb, "--to", dest_str(&to)];
        let more: &[&str] = if check { &[] } else { &["--no-file-check"] };
        let mut o = walk(&h, &[&args[..], more].concat());
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        let listed = damaged_list(&to);
        for r in rows.iter().filter(|r| r.0 == "f" && r.1 == bad) {
            assert!(listed.contains(&r.3), "{what}: {} in {listed:?}", r.3);
        }
        assert!(listed.contains(&name.to_string()), "{what}: {listed:?}");
        assert!(
            !listed.contains(&"older/file.bin".to_string()),
            "{what}: this run's list, not the archived one: {listed:?}"
        );
        let said = "This run's list lies in its place and names it too";
        assert_eq!(o.stderr.matches(said).count(), 1, "{what}: {}", o.all());
        if !check {
            assert!(
                printed_commands(&o.stdout).is_empty(),
                "{what}: {}",
                o.all()
            );
            o = walk(&h, &[&args[..], &["--overwrite"]].concat());
            assert_eq!(o.code, 1, "{what}, the slice is bad: {}", o.all());
        }
        let cmds = printed_commands(&o.stdout);
        assert_eq!(cmds.len(), 1, "{what}: {}", o.all());
        mend(t, &h);
        let o = run_printed(&h, &cmds[0], &kb);
        assert_eq!(o.code, 0, "{what}: {}", o.all());
        assert!(
            o.stdout
                .contains("is finished with (the unit holds a file of that name itself")
                && !o.stdout.contains("is removed: nothing is left"),
            "{what}: {}",
            o.all()
        );
        assert_restored(t, UNIT_B, &to);
    }
}

/// A read of the damaged-file list, or of the named paths, that fails is never
/// "nothing is left": a repair of a unit that holds a file of the list's name
/// itself, and a run with `--no-file-check` whose list names no path of the
/// unit, end with the work directory's FATAL and no verdict, the list as it was.
/// The same command again, the fault gone, ends as it should.
#[test]
fn a_list_that_cannot_be_read_is_never_an_empty_one() {
    use faults::{Nth, Site};
    let sed = |n| Nth {
        site: site::UNIT_LIST_PATHS,
        n,
    };
    let grep = |args| Nth {
        site: Site { tool: "grep", args },
        n: 1,
    };
    let named = "'-xF .tapectl-damaged-files.txt '*/want.paths";
    let rest = "'-vxF .tapectl-damaged-files.txt '*/want.paths";
    for (what, at, status, words) in [
        (
            "the count",
            sed(3),
            4,
            "could not count the paths the damaged-file list names",
        ),
        (
            "the own name",
            grep(named),
            2,
            "could not read the list of the named paths",
        ),
        (
            "the rest",
            grep(rest),
            2,
            "could not write the list of the named paths",
        ),
    ] {
        let t = with_an_archived_list(false);
        let h = walker(t);
        let kb = key(&h, Who::TenantB);
        let rows = list_rows(&h, &kb, UNIT_B);
        let bad = if row(&rows, heir::LIST_MEMBER.0).1 == 2 {
            3
        } else {
            2
        };
        h.flip(slice_pos(t, UNIT_B, bad), 300);
        let to = h.dest("own");
        let o = walk(&h, &["--restore", "--key", &kb, "--to", dest_str(&to)]);
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        let before = damaged_list(&to);
        assert_eq!(before.len(), 2, "{what}, control: {before:?}");
        mend(t, &h);
        let list = to.join(heir::LIST_MEMBER.0);
        let args = [
            "--restore",
            "--key",
            &kb,
            "--paths-from",
            list.to_str().unwrap(),
            "--to",
            dest_str(&to),
        ];
        h.inject(&faults::nth_call(at, &format!("    exit {status}")));
        let o = walk(&h, &args);
        assert!(
            !state_mark(&h, "acted").is_empty(),
            "{what}: no fault acted"
        );
        assert_eq!(o.code, 1, "{what}: {}", o.all());
        assert!(o.stderr.contains(words), "{what}: {}", o.all());
        assert!(!o.stdout.contains("RESTORE "), "{what}: {}", o.all());
        assert_eq!(damaged_list(&to), before, "{what}");
        // The stand-in acts once: its count goes on.
        let o = walk(&h, &args);
        assert_eq!(o.code, 0, "{what}: {}", o.all());
        assert_restored(t, UNIT_B, &to);
    }

    let t = two();
    let h = walker(t);
    let kb = key(&h, Who::TenantB);
    let to = h.dest("none");
    let args = ["--restore", "--key", &kb, "--to", dest_str(&to)];
    let o = walk(&h, &args);
    assert_eq!(o.code, 0, "{}", o.all());
    let list = to.join(heir::LIST_MEMBER.0);
    let uuid = &t.unit_uuids[UNIT_B];
    let text =
        format!("#tapectl-damaged-files\t1\tunit={UNIT_B}\tuuid={uuid}\tversion=1\nno/such/path\n");
    std::fs::write(&list, &text).unwrap();
    let args = [&args[..], &["--no-file-check"]].concat();
    h.inject(&faults::nth_call(sed(1), "    exit 4"));
    let o = walk(&h, &args);
    assert!(
        !state_mark(&h, "acted").is_empty(),
        "no fault acted: {}",
        o.all()
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr.contains("could not count the paths"),
        "{}",
        o.all()
    );
    assert!(!o.stdout.contains("RESTORE "), "{}", o.all());
    assert_eq!(std::fs::read_to_string(&list).unwrap(), text);
    let o = walk(&h, &args);
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stdout.contains("RESTORE INCOMPLETE: 1 path"),
        "{}",
        o.all()
    );
}

/// bash's `read` ends a loop on a read error as it does at the end of the file.
/// So every loop a verdict rests on is held to the lines of its list, and a
/// loop that read fewer ends the run: no COMPLETE and no "whole". A stand-in
/// cannot fail bash's own read, so here the count that follows the loop is one
/// more than the list has. (`--verify` has the same guard and is not here: on
/// a good read its loop stops at the seal's line, before any count.)
#[test]
fn a_list_read_short_is_never_one_that_ended() {
    let t = two();
    let more = |h: &Heir, list: &str, n: usize| {
        let real = heir::host_tool("wc").unwrap();
        h.put_tool(
            "wc",
            &format!(
                r#"#!/bin/bash
case "$("{link}" /proc/self/fd/0)" in
*/{list})
  echo x >>"$FAKE_TAPE/wc.count"
  if [ "$("{real}" -l <"$FAKE_TAPE/wc.count")" -eq {n} ]; then
    echo wc >>"$FAKE_TAPE/acted"
    echo $(($("{real}" -l) + 1))
    exit 0
  fi ;;
esac
exec "{real}" "$@"
"#,
                real = real.display(),
                link = heir::host_tool("readlink").unwrap().display()
            ),
        );
    };
    let link = format!("{UNIT_A}-small.txt");
    let whole = ["--all"];
    let nfc = ["--all", "--no-file-check"];
    let path = ["--unit", UNIT_A, "--path", &link];
    let path_nfc = ["--unit", UNIT_A, "--path", &link, "--no-file-check"];
    let mut bad = Vec::new();
    // `there`: 1 the unit is there with a list of one path, 2 with none.
    for (list, n, there, args, words) in [
        ("chosen.txt", 1, 0, &["--list"][..], "the units chosen"),
        ("chosen.txt", 1, 0, &whole[..], "the units chosen"),
        ("chosen.txt", 2, 2, &whole[..], "the units chosen"),
        ("lost.sorted", 2, 0, &whole[..], "the lost units"),
        (
            "other.rows",
            2,
            1,
            &whole[..],
            "the folders, links and special files",
        ),
        ("want.sorted", 2, 0, &path[..], "the named paths"),
        ("brought.rows", 2, 0, &path[..], "the first names brought"),
        ("wanted.rows", 2, 0, &path[..], "the rows to feed"),
        ("wanted.rows", 3, 0, &path_nfc[..], "the rows fed"),
        ("wanted.rows", 2, 1, &nfc[..], "the rows to feed"),
    ] {
        let what = format!("{list} {n} {args:?}");
        let h = walker(t);
        let to = h.dest("out");
        let k = key(
            &h,
            if there == 2 {
                Who::Operator
            } else {
                Who::TenantA
            },
        );
        let unit = if there == 2 {
            to.join(UNIT_A)
        } else {
            to.clone()
        };
        if there > 0 {
            let ka = key(&h, Who::TenantA);
            restore_unit_into(&h, &ka, UNIT_A, &unit);
        }
        // Beside a unit with no list, another stopped short.
        if there > 0 {
            let u = if there == 1 { UNIT_A } else { UNIT_B };
            let dir = if there == 1 { to.clone() } else { to.join(u) };
            let uuid = &t.unit_uuids[u];
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(heir::LIST_MEMBER.0),
                format!(
                    "#tapectl-damaged-files\t1\tunit={u}\tuuid={uuid}\tversion=1\n{u}-small.txt\n"
                ),
            )
            .unwrap();
        }
        more(&h, list, n);
        let mut all = match args {
            ["--list"] => vec!["--key", &k],
            _ => vec!["--restore", "--key", &k, "--to", dest_str(&to)],
        };
        all.extend(args);
        let o = walk(&h, &all);
        let said = format!("FATAL: could not read the list of {words} to its end");
        leg(
            &mut bad,
            !state_mark(&h, "acted").is_empty(),
            &what,
            "no fault acted",
        );
        leg(
            &mut bad,
            o.code == 1 && o.stderr.contains(&said),
            &what,
            &o.all(),
        );
        leg(
            &mut bad,
            !o.stdout.contains("RESTORE "),
            &what,
            &format!("a verdict: {}", o.all()),
        );
    }
    assert!(
        bad.is_empty(),
        "{} failure(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// This unit's list, where `head` cannot read it, is never "another
/// restore's": the run ends, and the list stays as it was.
#[test]
fn a_damaged_file_list_that_cannot_be_read_is_not_anothers() {
    let t = two();
    let h = walker(t);
    let kb = key(&h, Who::TenantB);
    let to = h.dest("out");
    let args = [
        "--restore",
        "--key",
        &kb,
        "--to",
        dest_str(&to),
        "--no-file-check",
    ];
    let o = walk(&h, &args);
    assert_eq!(o.code, 0, "{}", o.all());
    let list = to.join(heir::LIST_MEMBER.0);
    let uuid = &t.unit_uuids[UNIT_B];
    let text = format!(
        "#tapectl-damaged-files\t1\tunit={UNIT_B}\tuuid={uuid}\tversion=1\n{UNIT_B}-large.bin\n"
    );
    std::fs::write(&list, &text).unwrap();
    let head = faults::Nth {
        site: faults::Site {
            tool: "head",
            args: "'-n 1 '*/.tapectl-damaged-files.txt",
        },
        n: 2,
    };
    h.inject(&faults::nth_call(head, "    exit 1"));
    let o = walk(&h, &args);
    assert!(
        !state_mark(&h, "acted").is_empty(),
        "no fault acted: {}",
        o.all()
    );
    assert_eq!(o.code, 1, "{}", o.all());
    assert!(
        o.stderr
            .contains("FATAL: could not read the damaged-file list"),
        "{}",
        o.all()
    );
    assert!(!o.stdout.contains("RESTORE "), "{}", o.all());
    assert_eq!(std::fs::read_to_string(&list).unwrap(), text);
}

/// A part of a slice `tail` could not read back is a file tar never gets and
/// never misses: the run ends. `head` stops `tail` early all the time, and
/// that is no failure, also where SIGPIPE is ignored (nohup) and `tail` ends by
/// an error whose words are "Broken pipe": GNU's, uutils' and BusyBox's.
#[test]
fn a_part_that_could_not_be_read_back_ends_the_run() {
    let t = two();
    let small = format!("{UNIT_A}-small.txt");
    let real = heir::host_tool("tail").unwrap();
    for (said, ok) in [
        ("tail: read error: Input/output error", false),
        ("", false),
        ("tail: error writing 'standard output': Broken pipe", true),
        ("tail: Broken pipe", true),
        ("tail: short write: Broken pipe", true),
    ] {
        let h = walker(t);
        let give = if ok { real.to_str().unwrap() } else { ":" };
        h.put_tool(
            "tail",
            &format!(
                "#!/bin/bash\necho tail >>\"$FAKE_TAPE/acted\"\n{give} \"$@\"\n[ -z \"{said}\" ] || echo \"{said}\" >&2\nexit 1\n"
            ),
        );
        let ka = key(&h, Who::TenantA);
        let to = h.dest("out");
        let args = [
            "--restore",
            "--key",
            &ka,
            "--to",
            dest_str(&to),
            "--unit",
            UNIT_A,
            "--path",
            &small,
            "--no-file-check",
        ];
        let o = walk(&h, &args);
        assert!(
            !state_mark(&h, "acted").is_empty(),
            "{said}: no fault acted"
        );
        if ok {
            assert_eq!(o.code, 0, "{said}: {}", o.all());
            assert_eq!(std::fs::read(to.join(&small)).unwrap(), truth(t, &small));
            continue;
        }
        assert_eq!(o.code, 1, "{said}: {}", o.all());
        assert!(
            o.stderr
                .contains("FATAL: could not read a slice back from the work directory"),
            "{said}: {}",
            o.all()
        );
        assert!(
            !o.stdout.contains("RESTORE COMPLETE"),
            "{said}: {}",
            o.all()
        );
    }
}

/// The same of a whole slice. At the last one tar may have stopped reading
/// before the end of it, and that is no failure; a `cat` that could not read
/// the slice looked the same, and the run said COMPLETE without its files.
#[test]
fn a_slice_that_could_not_be_read_back_ends_the_run() {
    let t = two();
    let mut n = 1;
    loop {
        let h = walker(t);
        let kb = key(&h, Who::TenantB);
        let to = h.dest("out");
        let cat = faults::Nth {
            site: faults::Site {
                tool: "cat",
                args: "*/slice.plain",
            },
            n,
        };
        h.inject(&faults::nth_call(
            cat,
            "    echo 'cat: read error: Input/output error' >&2\n    exit 1",
        ));
        let o = walk(
            &h,
            &[
                "--restore",
                "--key",
                &kb,
                "--to",
                dest_str(&to),
                "--no-file-check",
            ],
        );
        if state_mark(&h, "acted").is_empty() {
            assert!(n > 2, "a unit of several slices");
            assert_eq!(o.code, 0, "control: {}", o.all());
            return;
        }
        assert_eq!(o.code, 1, "slice {n}: {}", o.all());
        assert!(
            o.stderr
                .contains("FATAL: could not read a slice back from the work directory"),
            "slice {n}: {}",
            o.all()
        );
        assert!(
            !o.stdout.contains("RESTORE COMPLETE"),
            "slice {n}: {}",
            o.all()
        );
        n += 1;
    }
}

/// A repair killed at its end can leave the list empty or with its header cut,
/// the files already whole. Given again it is refused, and names the run that
/// makes sure, with `--version` for a version that is not the newest: that run
/// ends whole. A list that lies elsewhere is only refused.
#[test]
fn a_list_cut_short_by_a_killed_repair_names_the_run_that_makes_sure() {
    let t = two();
    let h = walker(t);
    let kb = key(&h, Who::TenantB);
    let to = h.dest("cut");
    let o = walk(&h, &["--restore", "--key", &kb, "--to", dest_str(&to)]);
    assert_eq!(o.code, 0, "{}", o.all());
    let list = to.join(heir::LIST_MEMBER.0);
    let hint = format!(
        "restore the unit into the folder once more: --restore --key KEY --unit NAME --to {} --overwrite (and --version N, if ",
        to.display()
    );
    for (left, refusal) in [
        ("", "is not a damaged-file list"),
        (
            "#tapectl-damaged-files\t1\tunit=x",
            "has a header this RESTORE.sh cannot read",
        ),
    ] {
        let elsewhere = h.root.path().join("copied-list.txt");
        for (at, said) in [(&elsewhere, false), (&list, true)] {
            std::fs::write(at, left).unwrap();
            let from = at.to_str().unwrap();
            let args = [
                "--restore",
                "--key",
                &kb,
                "--paths-from",
                from,
                "--to",
                dest_str(&to),
            ];
            let o = walk(&h, &args);
            assert_eq!(o.code, 1, "{left:?}: {}", o.all());
            assert!(o.stderr.contains(refusal), "{left:?}: {}", o.all());
            assert_eq!(o.stderr.contains(&hint), said, "{left:?}: {}", o.all());
        }
        let args = [
            "--restore",
            "--key",
            &kb,
            "--unit",
            UNIT_B,
            "--to",
            dest_str(&to),
        ];
        let o = walk(&h, &[&args[..], &["--overwrite"]].concat());
        assert_eq!(o.code, 0, "{left:?}: {}", o.all());
        assert!(!list.exists(), "{left:?}: the cut list is gone");
        assert_restored(t, UNIT_B, &to);
    }
}

/// H6 and a Ctrl-C. In a first run it leaves the archived list where it was
/// restored, which is no list of this restore, whatever its header says: the
/// same command is refused and `--overwrite` restores the unit whole. In a run
/// that goes on from this script's list, and in a repair, tar is given the
/// archived file last, when the list names nothing else: stopped before that,
/// by Ctrl-C or a kill, the list is as it was, and the printed repair ends
/// complete. Stopped in that last pass, with other files of the same slice
/// given to tar before, the list stays and names that file. Killed after that nothing is missing, and the repair given again,
/// which cannot know it, names the run that makes sure.
#[test]
fn a_stopped_run_over_a_units_own_damaged_file_list_is_gone_on_with() {
    let name = heir::LIST_MEMBER.0;
    for own in [false, true] {
        let t = with_an_archived_list(own);
        let h = walker(t);
        let kb = key(&h, Who::TenantB);
        let rows = list_rows(&h, &kb, UNIT_B);
        let held = row(&rows, name).1;
        let slices = unit_slices(t, UNIT_B);
        assert!(held + 1 < slices, "control: {rows:?}");
        let last = slice_pos(t, UNIT_B, slices);
        let to = h.dest("first");
        let args = ["--restore", "--key", &kb, "--to", dest_str(&to)];
        stopped_at(&h, &args, last);
        assert!(to.join(name).is_file(), "control: tar wrote it");
        let o = walk(&h, &args);
        assert_eq!(o.code, 1, "{own}: {}", o.all());
        assert!(
            o.stderr
                .contains("holds no damaged-file list of this unit and version")
                && o.stderr.contains("give --overwrite"),
            "{own}: {}",
            o.all()
        );
        let o = walk(&h, &[&args[..], &["--overwrite"]].concat());
        assert_eq!(o.code, 0, "{own}: {}", o.all());
        assert_restored(t, UNIT_B, &to);

        let to = h.dest("again");
        let args = ["--restore", "--key", &kb, "--to", dest_str(&to)];
        h.flip(slice_pos(t, UNIT_B, held), 300);
        h.flip(last, 300);
        let o = walk(&h, &args);
        assert_eq!(o.code, 1, "{own}: {}", o.all());
        let list = to.join(name);
        let before = std::fs::read(&list).unwrap();
        mend(t, &h);
        let repair = [&args[..], &["--paths-from", dest_str(&list)]].concat();
        for sig in ["INT", "KILL"] {
            for args in [&args[..], &repair] {
                signalled_at(&h, args, last, sig);
                assert_eq!(
                    String::from_utf8_lossy(&std::fs::read(&list).unwrap()),
                    String::from_utf8_lossy(&before),
                    "{own}, {sig}: the list is whole"
                );
            }
        }
        let printed = printed_command(&o.stdout);
        for sig in ["INT", "TERM"] {
            std::fs::write(&list, &before).unwrap();
            signalled_in_the_last_pass(&h, &repair, last, slice_pos(t, UNIT_B, held), sig);
            assert_eq!(
                damaged_list(&to),
                [name],
                "{own}, {sig}: the list names what is left"
            );
            assert_ne!(std::fs::read(&list).unwrap(), archived_list(t), "{own}");
        }
        let o = run_printed(&h, &printed, &kb);
        assert_eq!(o.code, 0, "{own}: {}", o.all());
        assert_restored(t, UNIT_B, &to);

        std::fs::remove_file(&list).unwrap();
        let o = run_printed(&h, &printed, &kb);
        assert_eq!(o.code, 1, "{own}: {}", o.all());
        let way = format!("--unit NAME --to {} --overwrite", to.display());
        assert!(
            o.stderr.contains("does not exist") && o.stderr.contains(&way),
            "{own}, stopped as tar wrote it: {}",
            o.all()
        );
        std::fs::write(&list, archived_list(t)).unwrap();

        let o = run_printed(&h, &printed, &kb);
        assert_eq!(o.code, 1, "{own}: {}", o.all());
        let way = format!("--unit NAME --to {} --overwrite", to.display());
        assert!(o.stderr.contains(&way), "{own}: {}", o.all());
        let o = walk(
            &h,
            &[&args[..], &["--unit", UNIT_B, "--overwrite"]].concat(),
        );
        assert_eq!(o.code, 0, "{own}: {}", o.all());
        assert_restored(t, UNIT_B, &to);
    }
}

/// H6 across two cartridges, among three units: the first ends inside the big
/// unit, whose archived list has its own header. `quit` leaves this script's
/// list over it; the command that goes on, on the cartridge that holds the
/// rest, ends complete with the unit's own file back.
#[test]
fn a_units_own_damaged_file_list_comes_back_from_the_second_cartridge() {
    let mut shape = Shape::two();
    shape.units.push((UNIT_C.into(), TENANT_A, false));
    shape.copies = 2;
    shape.warning_in_slice = Some(1);
    shape.warn_tape = 0;
    shape.list_member = Some(true);
    let t = Tape::build_series(&shape);
    let h = Heir::of_series(&[&t[0], &t[1]]);
    let to = h.dest("r");
    let ke = key(&h, Who::Escrow);
    let o = quit_in_the_second_of_three(&h, &ke, &to);
    let line = printed_command(&o.stdout);
    let listed = damaged_list(&to.join(UNIT_B));
    assert!(listed.contains(&heir::LIST_MEMBER.0.into()), "{listed:?}");
    h.load(&t[1].label);
    let o = run_printed(&h, &line, &ke);
    assert_eq!(o.code, 0, "{line}\n{}", o.all());
    for unit in [UNIT_A, UNIT_B, UNIT_C] {
        assert_restored(&t[1], unit, &to.join(unit));
    }
}

/// HMT-2: `--find` says when an envelope no copy of which reads was not
/// searched, whether or not it found something, and names no owner: with a
/// tenant's key it cannot know whose it is. The exit is what it was.
#[test]
fn find_says_that_a_damaged_envelope_was_not_searched() {
    let t = two();
    let ka_opens = {
        let h = Heir::of(t);
        let o = h.run(&["--find-envelope", "--key", &key(&h, Who::TenantA)]);
        let of = |p: &usize| o.stdout.contains(&format!("envelope at file {p} "));
        t.positions_of("tenant_envelope")
            .into_iter()
            .position(|p| of(&p))
            .unwrap()
    };
    let h = walker(t);
    let ka = key(&h, Who::TenantA);
    for (text, code) in [("deep", 0), ("no such path", 1)] {
        let o = walk(&h, &["--find", text, "--key", &ka]);
        assert_eq!(o.code, code, "{}", o.all());
        assert!(!o.all().contains("NOT searched"), "control: {}", o.all());
    }
    // The operator's envelope lists no path: --find learns nothing from it.
    for kind in ["operator_envelope", "operator_envelope_backup"] {
        h.flip(t.positions_of(kind)[0], 300);
    }
    let o = walk(&h, &["--find", "deep", "--key", &ka]);
    assert_eq!(o.code, 0, "{}", o.all());
    assert!(
        o.stderr.contains(": damaged.") && !o.all().contains("NOT searched"),
        "{}",
        o.all()
    );
    let other = 1 - ka_opens;
    for kind in ["tenant_envelope", "tenant_envelope_backup"] {
        h.flip(t.positions_of(kind)[other], 300);
    }
    for (text, code) in [("deep", 0), ("no such path", 1)] {
        let o = walk(&h, &["--find", text, "--key", &ka]);
        assert_eq!(o.code, code, "{}", o.all());
        let said = o
            .stdout
            .find("1 envelope(s) on this tape are DAMAGED (see the WARNING and NOTE lines above)")
            .unwrap_or_else(|| panic!("{}", o.all()));
        assert!(
            o.stdout[said..].contains("NOT searched")
                && o.stdout[said..].contains("on another copy of this tape"),
            "{}",
            o.all()
        );
        assert!(
            !o.stdout[said..].contains(" --restore "),
            "after the command, not between the finds and it: {}",
            o.all()
        );
    }
}

/// A note of review 16: a text cut for display says so, and keeps its end
/// (which names the file); one of 120 bytes is shown whole.
#[test]
fn a_text_cut_for_display_is_marked_and_keeps_its_end() {
    let whole = format!("{}{}", "a".repeat(119), "z");
    let long = format!("{}/the-unit.bin", "a".repeat(200));
    let out = with_parts(
        &["safe_str"],
        &format!("safe_str {whole}; echo; safe_str {long}; echo"),
    );
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], whole);
    assert_eq!(lines[1].len(), 120, "{out}");
    assert!(
        lines[1].contains("a...a") && lines[1].ends_with("/the-unit.bin"),
        "{out}"
    );
}

/// A note of review 16: `tar.rc` appearing says tar has ended, so it appears
/// with the status in it: written under another name and moved, never made
/// first and filled after.
#[test]
fn tars_status_file_appears_with_the_status_in_it() {
    let t = two();
    let h = walker(t);
    let real = heir::host_tool("mv").unwrap();
    h.put_tool(
        "mv",
        &format!(
            "#!/bin/bash\ncase \"$*\" in\n  *tar.rc.new*tar.rc)\n    [ -e \"${{@: -1}}\" ] || echo \"moved $(cat \"${{@: -2:1}}\")\" >>\"$FAKE_TAPE/tar-rc\" ;;\nesac\nexec {} \"$@\"\n",
            real.display()
        ),
    );
    let to = h.dest("r");
    let ka = key(&h, Who::TenantA);
    let o = walk(&h, &["--restore", "--key", &ka, "--to", dest_str(&to)]);
    assert_eq!(o.code, 0, "{}", o.all());
    let moved = std::fs::read_to_string(h.root.path().join("state/tar-rc")).unwrap_or_default();
    assert_eq!(moved, "moved 0\n");
}
