//! Issue #394: the st / SG boundary (`docs/design/threat-model.md` §2).
//!
//! The st driver does every data transfer and every movement of the medium;
//! SCSI generic is used to ASK — INQUIRY (`sg_inq`), LOG SENSE (`sg_raw`
//! since #619, ADR-0012 item 332; `sg_logs` before, and still the offline
//! decoder) and READ ATTRIBUTE (`sg_read_attr`) — and, since #388 (ADR-0012 item
//! 163), to set exactly one page: the Control Data Protection page (0Ah/F0h)
//! that arms Logical Block Protection, read with `sg_modes` (MODE SENSE) and
//! written with `sg_wr_mode` (MODE SENSE, then MODE SELECT), never saved;
//! and, since 1.8.0 (ADR-0012 item 185), to ask the drive's position with one
//! raw command, READ POSITION's short form through `sg_raw`, because st's
//! `MTIOCPOS` sends a form the HP LTO-6 refuses, and (item 353, Q62) to ask
//! TEST UNIT READY through `sg_raw` when `drive poll`'s MAM read fails. No SG command moves the
//! medium, so the st driver's own position accounting can never drift under a
//! command it did not see. This pins the set of sg3-utils tools the binary's
//! source names, the LOG SENSE argv (a CDB that could be a LOG SELECT, which
//! clears the drive's counters, fails it), the page argv, the READ POSITION
//! and TEST UNIT READY argvs, and that the binary never runs `mt`.
//!
//! A source scan, deliberately: the tools are spawned from half a dozen
//! modules and several only on real hardware, so no ungated run reaches them
//! all. Adding a tool here is a decision to record in the threat model first.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[path = "common/source_walk.rs"]
#[allow(dead_code)]
mod source_walk;

/// The sg3-utils tools tapectl may run, and the SCSI command each sends.
/// `sg_wr_mode` sends a MODE SENSE before its MODE SELECT, of the Control
/// Data Protection page only (`lbp_page_argv_is_pinned_and_never_saves`).
const ALLOWED: &[(&str, &str)] = &[
    ("sg_inq", "INQUIRY"),
    // The offline decode only (`--in=FILE`, no device) since #619.
    ("sg_logs", "LOG SENSE"),
    ("sg_read_attr", "READ ATTRIBUTE"),
    ("sg_modes", "MODE SENSE"),
    ("sg_wr_mode", "MODE SELECT"),
    // ADR-0012 item 185: READ POSITION's short form
    // (`read_position_argv_is_pinned_to_one_command`); item 332: LOG SENSE
    // (`log_sense_argv_is_pinned_and_only_ever_reads`); item 353 (Q62): TEST UNIT READY
    // (`test_unit_ready_argv_is_pinned_to_one_command`). No other CDB.
    ("sg_raw", "READ POSITION, TEST UNIT READY, LOG SENSE"),
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every source file of the library and the binary, with its text.
fn sources() -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(
        files.len() > 50,
        "positive control: the scan must see the whole source tree, saw {}",
        files.len()
    );
    files
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            (p, text)
        })
        .collect()
}

/// Every `"sg_<name>"` string literal in `text`.
fn sg_literals(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(off) = text[i..].find("\"sg_") {
        let start = i + off + 1;
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'"' {
            found.insert(text[start..end].to_string());
        }
        i = start;
    }
    found
}

#[test]
fn the_scan_finds_a_tool_name() {
    // Positive control for the literal scan itself.
    assert_eq!(
        sg_literals(r#"Command::new("sg_raw").arg("x"); let s = "sg_logs";"#),
        BTreeSet::from(["sg_raw".to_string(), "sg_logs".to_string()])
    );
    assert!(sg_literals(r#""sg_device" is a field, sg_x is not quoted"#).contains("sg_device"));
}

#[test]
fn only_the_asking_tools_and_the_page_tools_are_named() {
    let allowed: BTreeSet<&str> = ALLOWED.iter().map(|(t, _)| *t).collect();
    let mut tools: BTreeSet<String> = BTreeSet::new();
    for (path, text) in sources() {
        for lit in sg_literals(&text) {
            assert!(
                allowed.contains(lit.as_str()),
                "{} names \"{lit}\": a new SCSI-generic tool crosses the st/SG boundary — \
                 record it in docs/design/threat-model.md §2 (and here) first",
                path.display()
            );
            tools.insert(lit);
        }
    }
    // Every allowed tool is really in use, so this list cannot rot into a
    // superset that would wave a removed tool's replacement through.
    assert_eq!(
        tools,
        allowed
            .iter()
            .map(|t| t.to_string())
            .collect::<BTreeSet<_>>(),
        "the tools the source names"
    );
}

#[test]
fn log_sense_argv_is_pinned_and_only_ever_reads() {
    // ADR-0012 item 332 (#619): a page is read with one raw LOG SENSE (4Dh),
    // the CDB `sg_logs` itself sent. LOG SELECT (4Ch) clears the drive's
    // counters, the health history `report health` is built from; `sg_raw`
    // can send anything, so the boundary is this argv. Every page's argv,
    // exactly — a flag or CDB byte added fails here, including a harmless
    // one, which is the point: the boundary is reviewed, not assumed.
    use tapectl::tape::log_pages::SgLogs;
    assert_eq!(
        SgLogs::read_argv("/dev/sg9", 0x2e),
        [
            "sg_raw", "-b", "-r", "65532", "-t", "60", "/dev/sg9", "4d", "00", "6e", "00", "00",
            "00", "00", "ff", "fc", "00"
        ]
    );
    for page in 0u8..=0x3f {
        let argv = SgLogs::read_argv("/dev/sg9", page);
        assert_eq!(argv[7], "4d", "LOG SENSE, never LOG SELECT: {argv:?}");
        assert_eq!(argv[8], "00", "PPC and SP clear (SP would save): {argv:?}");
        assert_eq!(argv[9], format!("{:02x}", 0x40 | page), "{argv:?}");
        for word in &argv {
            for banned in [
                "-s",
                "--send",
                "-i",
                "--infile",
                "-c",
                "--cmdfile",
                "-R",
                "--readonly",
            ] {
                assert_ne!(word, banned, "{argv:?}");
            }
        }
    }
    // The offline decode reads the page's bytes from a file (a temporary one in
    // production) and touches no device.
    assert_eq!(
        SgLogs::decode_argv("/tmp/page.bin"),
        ["sg_logs", "--in=/tmp/page.bin", "--raw", "--pdt=1"]
    );
}

#[test]
fn test_unit_ready_argv_is_pinned_to_one_command() {
    // ADR-0012 item 353 (Q62): TEST UNIT READY (CDB 00h, six zero bytes), no
    // data either way, no flag. Anything added, a data-out option above all,
    // fails here: `sg_raw` can send anything, so the boundary is this argv.
    let argv = tapectl::tape::poll::tur_argv("/dev/sg9");
    assert_eq!(
        argv,
        ["sg_raw", "/dev/sg9", "00", "00", "00", "00", "00", "00"]
    );
    for word in &argv[1..] {
        assert!(!word.starts_with('-'), "{argv:?}");
    }
}

/// ADR-0012 item 163: the one page tapectl sets, exactly. The MODE SENSE
/// reads the current values; the MODE SELECT names page 0Ah/F0h, sends no
/// block descriptor (st's block length is st's), clears PS and is never
/// saved — a saved page would survive the power cycle that is the last way
/// to clear it (item 164). Any other page is refused before a program could
/// start. A flag added to either argv fails here, as for `sg_logs`.
#[test]
fn read_position_argv_is_pinned_to_one_command() {
    // ADR-0012 item 185: the one raw CDB tapectl sends. READ POSITION (34h),
    // short form (service action 00h, never st's vendor-specific 01h, which
    // the HP LTO-6 refuses), 20 bytes back in binary, the node opened
    // read-write (the sg layer refuses the command on `-R`). Any other CDB
    // byte, flag or data-out option fails here: `sg_raw` can send anything, so
    // the boundary is this argv.
    use tapectl::tape::lbp;
    let argv = lbp::read_position_argv("/dev/sg9");
    assert_eq!(
        argv,
        [
            "sg_raw", "-b", "-r", "20", "-t", "300", "/dev/sg9", "34", "00", "00", "00", "00",
            "00", "00", "00", "00", "00"
        ]
    );
    for word in &argv {
        for banned in [
            "-s",
            "--send",
            "-i",
            "--infile",
            "-c",
            "--cmdfile",
            "-R",
            "--readonly",
        ] {
            assert_ne!(word, banned, "{argv:?}");
            assert!(!word.starts_with(&format!("{banned}=")), "{argv:?}");
        }
    }
}

#[test]
fn lbp_page_argv_is_pinned_and_never_saves() {
    use tapectl::tape::lbp::{self, ProtectionPage, LBP_R, LBP_W, METHOD_RS, RS_INFO_LEN};
    assert_eq!(
        lbp::sense_argv("/dev/sg9"),
        [
            "sg_modes",
            "--page=0x0a,0xf0",
            "--control=0",
            "--raw",
            "/dev/sg9"
        ]
    );
    let hp = ProtectionPage::from_page_bytes(&[0x4a, 0xf0, 0x00, 0x04, 0, 0, 0, 0]).unwrap();
    let arming = hp.with_protection(METHOD_RS, RS_INFO_LEN, LBP_W | LBP_R);
    let select = lbp::select_argv("/dev/sg9", &arming).unwrap();
    assert_eq!(
        select,
        [
            "sg_wr_mode",
            "--page=0x0a,0xf0",
            "--dbd",
            "--contents=4a,f0,00,04,01,04,c0,00",
            "/dev/sg9"
        ]
    );
    let clearing = lbp::select_argv("/dev/sg9", &arming.cleared()).unwrap();
    assert_eq!(clearing[3], "--contents=4a,f0,00,04,00,00,00,00");
    // PS set on the page the drive reported comes out clear.
    let savable = ProtectionPage::from_page_bytes(&[0xca, 0xf0, 0x00, 0x04, 0, 0, 0, 0]).unwrap();
    let from_savable = lbp::select_argv("/dev/sg9", &savable).unwrap();
    assert!(
        from_savable[3].starts_with("--contents=4a,"),
        "{from_savable:?}"
    );
    for argv in [lbp::sense_argv("/dev/sg9"), select, clearing, from_savable] {
        for word in &argv {
            for banned in [
                "--save", "-s", "--force", "-f", "--mask", "-m", "-6", "--six",
            ] {
                assert_ne!(word, banned, "{argv:?}");
                assert!(!word.starts_with(&format!("{banned}=")), "{argv:?}");
            }
        }
    }
    // Another page never gets as far as an argv.
    assert!(ProtectionPage::from_page_bytes(&[0x4f, 0xf0, 0x00, 0x04, 0, 0, 0, 0]).is_err());
}

/// The program each `Command::new(…)` in `text` starts, as written (a
/// literal with its quotes, or the expression), outside the file's test
/// modules and outside comments: what the binary itself can run.
fn spawned_programs(text: &str) -> Vec<String> {
    // Every `#[cfg(test)]` module dropped, whatever its name or visibility
    // and wherever it stands (issue #654, the shared cut).
    let shipped = source_walk::production_text(text);
    let mut found = Vec::new();
    for line in shipped.lines() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        let mut rest = line;
        while let Some(i) = rest.find("Command::new(") {
            let after = &rest[i + "Command::new(".len()..];
            let end = after.find(')').unwrap_or(after.len());
            // clap's `Command` builds a parser, never a process.
            if !rest[..i].ends_with("clap::") {
                found.push(after[..end].trim().to_string());
            }
            rest = &after[end..];
        }
    }
    found
}

/// Every program the binary may start, by the file that starts it and the
/// expression it names. `"mt"`, `"sg_write_attr"` and the like are absent on
/// purpose: a movement of the medium belongs to the st driver through
/// `tape::ioctl`, so st's position accounting sees it, and SCSI generic only
/// asks. `sg_raw` runs through `lbp.rs`'s `&argv[0]` for one pinned READ
/// POSITION (ADR-0012 item 185) and, through `poll.rs`, one TEST UNIT READY.
const SPAWNS: &[(&str, &str)] = &[
    ("src/tar/mod.rs", "binary"), // GNU tar, the Layout 3 writer; no device
    ("src/volume/build.rs", "\"bash\""), // `bash -n` over the generated RESTORE.sh
    ("src/host_check.rs", "\"systemctl\""), // whether contending units are active
    ("src/tape/drive_identity.rs", "\"sg_inq\""), // INQUIRY: the drive's identity
    ("src/tape/log_pages.rs", "\"sg_inq\""), // INQUIRY: a health record's header
    ("src/tape/log_pages.rs", "READ_TOOL"), // `sg_raw -V /dev/null`: its version, nothing sent
    ("src/tape/log_pages.rs", "&argv[0]"), // SgLogs::read_argv / decode_argv, pinned above
    ("src/tape/mam.rs", "MAM_TOOL"), // sg_read_attr: READ ATTRIBUTE
    // sg_modes / sg_wr_mode: the Control Data Protection page (#388, ADR-0012
    // item 163), lbp::sense_argv / select_argv, pinned below; sg_raw: READ
    // POSITION's short form (item 185), lbp::read_position_argv, pinned below.
    ("src/tape/lbp.rs", "&argv[0]"),
    // sg_raw: TEST UNIT READY (item 353, Q62), poll::tur_argv, pinned below.
    ("src/tape/poll.rs", "&argv[0]"),
    // `sh -c` over the operator's own `snapshot_command` / `release_command` of a
    // `[[collections]]` table (ADR-0012 2026-10-16 item 75): the operator's command
    // line, run as the user tapectl runs as, given the collection's name and root
    // and the snapshot's path and no device. tapectl does not choose what it runs.
    ("src/collection/hook.rs", "\"sh\""),
    // `<FILE> --version` over the static tapectl the operator hands
    // `key escrow-kit --static-binary` (ADR-0012 item 234): its version is
    // checked before the kit copies it. Stdin closed, no device named.
    ("src/crypto/escrow_kit.rs", "program"),
    // `<tool> --version` for `tar` and `age` over `drill record` (#548, D18):
    // the first line of each, kept in the drill's row. Output only, stdin
    // not read, no device named.
    ("src/cli/drill.rs", "tool"),
    // `<age|age-keygen> --version` over the programs `tapectl setup` finds on
    // PATH (ADR-0012 item 336, plan step 10): both must be 1.3 or later. The
    // first line only, stdin closed, no device named.
    ("src/setup.rs", "&path"),
    // `setup --system`'s one way to the machine (the 2.6.0 plan, 6.1):
    // `sudo`, or a look (`findmnt`, `systemctl is-active`) as the operator.
    // Each line is a step's own and shown first; none names a tool that moves
    // the medium or speaks SCSI.
    ("src/setup/system/host.rs", "&argv[0]"),
    // `tapectl rehearse` (the 2.6.0 plan, section 8): sg_read_attr as in
    // mam.rs, whose exit status it judges, and bash on the rehearsal suite,
    // which erases the one cartridge named by its serial. The suite moves the
    // tape through the tapectl it is handed and `mt`, with the drive's lock
    // held by the process that starts it.
    ("src/rehearse.rs", "reader"),
    ("src/rehearse.rs", "shell"),
];

#[test]
fn the_spawn_scan_finds_a_program() {
    // Positive control for the scan itself: a spawn is found, one in a
    // comment or in the test module is not.
    assert_eq!(
        spawned_programs(
            "Command::new(\"mt\").arg(x); Command::new(MAM_TOOL);\n\
             /// `Command::new(binary)` in a doc comment\n\
             let p = clap::Command::new(\"tapectl\");\n\
             #[cfg(test)]\nmod tests { Command::new(\"awk\") }"
        ),
        ["\"mt\"", "MAM_TOOL"]
    );
}

#[test]
fn the_binary_starts_no_program_but_the_known_ones() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for (path, text) in sources() {
        let file = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for program in spawned_programs(&text) {
            assert!(
                SPAWNS.contains(&(file.as_str(), program.as_str())),
                "{file} starts {program}: not a program the binary is known to run. If it \
                 moves the medium or speaks SCSI, it crosses the st/SG boundary — record it \
                 in docs/design/threat-model.md §2 (and here) first"
            );
            seen.insert((file.clone(), program));
        }
    }
    // Every entry is really in use, so the list cannot rot into a superset.
    assert_eq!(
        seen,
        SPAWNS
            .iter()
            .map(|(f, p)| (f.to_string(), p.to_string()))
            .collect::<BTreeSet<_>>(),
        "the programs the source starts"
    );
}
