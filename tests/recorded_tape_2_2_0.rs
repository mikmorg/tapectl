//! The recorded 2.2.0 tape (ADR-0012 item 336, plan step 9): a small tape written by tapectl
//! 2.2.0 on an mhvtl drive, kept under `tests/fixtures/recorded-2.2.0/` beside
//! `recorded-2.0.0` (`tests/recorded_tape.rs`), which every later build must read. It holds
//! the post-quantum format.
//!
//! WHAT IT HOLDS. What `recorded-2.0.0` holds, made by the same script from the same source
//! trees (two tenants, the operator and the escrow recipient; `alpha-main` of three slices,
//! `bravo-zstd` and `bravo-gzip`), sixteen tape files, File 0 to the seal, each as the heir reads
//! it. What 2.2.0 changed: every key in `keys/` is post-quantum (`AGE-SECRET-KEY-PQ-1…`,
//! `mlkem768x25519`); every age header on the tape carries `mlkem768x25519` stanzas and no
//! `X25519` one; and File 0 and the seal state `requires = ["mlkem768x25519"]`, the fence a
//! tapectl 2.0 or 2.1 and an `age` older than 1.3 stop at.
//!
//! WHAT IT PROVES, with no device and no environment variable: every check
//! `tests/recorded_tape.rs` makes of `recorded-2.0.0` (`tests/common/recorded/mod.rs`): the
//! catalog rebuild matches EXPECTED, `restore unit` and `restore file` give what EXPECTED says,
//! `volume verify` passes, and the tape's own RESTORE.sh and the tree's restore every unit
//! under the heir harness. Then what is this tape's own: the fence in File 0 and the seal, the
//! kind of every key, the stanzas of every age header (with `recorded-2.0.0` as the scan's
//! positive control), and that the tape's own RESTORE.sh refuses an `age` that says 1.2.1 and
//! reads with one that says v1.3.2. When a real `age` 1.3 or later is on `PATH`, it opens an
//! envelope and a slice of the tape to the bytes tapectl's own reader gives; when none is, the
//! test says SKIPPED and passes, unless `TAPECTL_REQUIRE_HEIR_TOOLS=1` (the Ubuntu 26.04
//! container sets it, and so does CI's heir job, which installs the pinned age v1.3.2; ADR-0012
//! item 339), where a missing or older `age` fails it.
//!
//! THE RULE. This fixture is never re-recorded to make a test pass. A later build that
//! cannot read it has broken the format, and that is the CTO's decision, as a change to a
//! byte pin (`tests/on_tape_golden.rs`) is. A failure here names the fixture file it
//! concerns; the answer is to find what the build changed, never to record again.

#[path = "common/heir/mod.rs"]
mod heir;
#[path = "common/recorded/mod.rs"]
mod recorded;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use age::secrecy::zeroize::Zeroizing;

use tapectl::crypto::chunks::{self, Next};
use tapectl::crypto::identity::IdentityKind;
use tapectl::crypto::keys::KeyFile;
use tapectl::volume::format::{self, ParsedIndexEntry, ParsedSeal};

use heir::Heir;
use recorded::{Fixture, V2_0_0, V2_2_0 as TAPE};

/// The one feature this tape requires (item 336).
const PQ: &str = "mlkem768x25519";

// ---- the checks recorded-2.0.0 has, on this tape ----

/// The fixture says what made it: tapectl 2.2.0, the GNU tar (the test names it), the drive.
#[test]
fn recorded_md_names_the_tar_that_made_the_tape() {
    recorded::recorded_md_names_the_tar_that_made_the_tape(&TAPE);
}

/// `catalog rebuild` from the tape, with the operator's post-quantum key, gives the catalog
/// EXPECTED describes.
#[test]
fn catalog_rebuild_from_the_recorded_tape_matches_expected() {
    recorded::catalog_rebuild_from_the_recorded_tape_matches_expected(&TAPE);
}

/// `restore unit` of every unit gives every path with its recorded kind, size and sha256, and
/// the root's mode.
#[test]
fn restore_unit_of_every_recorded_unit_gives_what_expected_says() {
    recorded::restore_unit_of_every_recorded_unit_gives_what_expected_says(&TAPE);
}

/// `restore file` of a nested file and of the hard link's second name gives each with its
/// recorded size and sha256.
#[test]
fn restore_file_of_one_recorded_file_gives_what_expected_says() {
    recorded::restore_file_of_one_recorded_file_gives_what_expected_says(&TAPE);
}

/// `volume verify` (the full tier) passes on the recorded tape.
#[test]
fn volume_verify_passes_on_the_recorded_tape() {
    recorded::volume_verify_passes_on_the_recorded_tape(&TAPE);
}

/// The tape's OWN RESTORE.sh (File 2 of the fixture) restores every unit under the heir
/// harness, whose `age` stand-in reads post-quantum keys and says v1.3.2.
#[test]
fn the_recorded_tapes_own_restore_sh_restores_every_unit() {
    recorded::the_recorded_tapes_own_restore_sh_restores_every_unit(&TAPE);
}

/// The TREE's RESTORE.sh restores every unit of this tape too (ADR-0012 item 317).
#[test]
fn the_trees_restore_sh_restores_every_unit_of_the_recorded_tape() {
    recorded::the_trees_restore_sh_restores_every_unit_of_the_recorded_tape(&TAPE);
}

// ---- what is post-quantum about it ----

/// The text of a plaintext tape file, its block padding dropped.
fn plain_text(f: &Fixture, files: &[Vec<u8>], n: usize) -> String {
    String::from_utf8(format::without_nul_padding(&files[n]).to_vec())
        .unwrap_or_else(|e| panic!("{}: file-{n:03} is not UTF-8 text: {e}", f.dir().display()))
}

/// The seal marker (the tape's last file), parsed.
fn seal(f: &Fixture, files: &[Vec<u8>]) -> ParsedSeal {
    let last = files.len() - 1;
    format::parse_seal_marker(&plain_text(f, files, last)).unwrap_or_else(|e| {
        panic!(
            "{}: file-{last:03} is not a seal marker: {e}",
            f.dir().display()
        )
    })
}

/// File 0 states `requires = ["mlkem768x25519"]` and `tapectl_version = "2.2.0"`, and the
/// seal states the same `requires`; this build reads both. Control: `recorded-2.0.0`'s File 0
/// and seal state `requires = []`, so the parse is the one that tells them apart.
#[test]
fn file_0_and_the_seal_require_mlkem768x25519() {
    let files = recorded::tape_files(&TAPE);
    let ctx = TAPE.dir().display().to_string();
    let claims = format::parse_id_thunk_claims(&plain_text(&TAPE, &files, 0))
        .unwrap_or_else(|e| panic!("{ctx}: file-000's claims: {e}"));
    assert!(claims.requires_stated, "{ctx}: file-000 states requires");
    assert_eq!(claims.requires, vec![PQ.to_string()], "{ctx}: file-000");
    assert_eq!(
        claims.tapectl_version.as_deref(),
        Some("2.2.0"),
        "{ctx}: file-000's tapectl_version"
    );
    assert_eq!(
        claims.refusal("File 0"),
        None,
        "{ctx}: this build reads file-000"
    );
    let s = seal(&TAPE, &files);
    assert!(s.requires_stated, "{ctx}: the seal states requires");
    assert_eq!(s.requires, vec![PQ.to_string()], "{ctx}: the seal");
    assert_eq!(s.refusal(), None, "{ctx}: this build reads the seal");

    // Control: the 2.0.0 tape states the field, empty, in both.
    let old = recorded::tape_files(&V2_0_0);
    let octx = V2_0_0.dir().display().to_string();
    let claims = format::parse_id_thunk_claims(&plain_text(&V2_0_0, &old, 0))
        .unwrap_or_else(|e| panic!("{octx}: file-000's claims: {e}"));
    assert!(
        claims.requires_stated && claims.requires.is_empty(),
        "{octx}: file-000 states requires = [], not {:?}",
        claims.requires
    );
    assert_eq!(claims.tapectl_version.as_deref(), Some("2.0.0"), "{octx}");
    let s = seal(&V2_0_0, &old);
    assert!(
        s.requires_stated && s.requires.is_empty(),
        "{octx}: the seal states requires = [], not {:?}",
        s.requires
    );
}

/// The fixture's keys, by name.
const KEYS: [&str; 4] = ["operator", "tenant-alpha", "tenant-bravo", "escrow"];

/// Every key in `keys/` holds identities of one kind, at least one: what kind.
fn key_kinds(f: &Fixture) -> Vec<(&'static str, Vec<IdentityKind>)> {
    KEYS.iter()
        .map(|n| {
            let k = recorded::key_file(f, n);
            let kinds: Vec<IdentityKind> = k.identities().iter().map(|i| i.kind()).collect();
            assert!(
                !kinds.is_empty(),
                "{}: keys/{n}.key holds no identity",
                f.dir().display()
            );
            (*n, kinds)
        })
        .collect()
}

/// Every key of the fixture (the operator's, both tenants', the escrow identity) parses as a
/// post-quantum `mlkem768x25519` identity, and only as one. Control: `recorded-2.0.0`'s keys
/// parse as X25519, so the parse is the one that tells them apart.
#[test]
fn every_recorded_key_is_post_quantum() {
    for (n, kinds) in key_kinds(&TAPE) {
        assert!(
            kinds.iter().all(|k| *k == IdentityKind::MlKem768X25519),
            "{}: keys/{n}.key: {kinds:?}",
            TAPE.dir().display()
        );
    }
    for (n, kinds) in key_kinds(&V2_0_0) {
        assert!(
            kinds.iter().all(|k| *k == IdentityKind::X25519),
            "{}: keys/{n}.key (control): {kinds:?}",
            V2_0_0.dir().display()
        );
    }
}

/// One age header found in a tape file: where it starts and its stanzas' tags.
struct Header {
    offset: usize,
    tags: Vec<String>,
}

/// Every age header anywhere in `bytes`, by its version line, with its stanzas' tags: the
/// scan `crypto::recipient::scan_age_headers` makes for the library's own tests (which an
/// integration test cannot reach). A version line with no MAC line within 64 KiB fails.
fn scan_age_headers(bytes: &[u8], what: &str) -> Vec<Header> {
    const VERSION: &[u8] = b"age-encryption.org/v1\n";
    const LIMIT: usize = 64 * 1024;
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = bytes[from..]
        .windows(VERSION.len())
        .position(|w| w == VERSION)
        .map(|p| from + p)
    {
        let limit = (at + LIMIT).min(bytes.len());
        let mut tags = Vec::new();
        let mut line_start = at + VERSION.len();
        let mut closed = false;
        while line_start < limit {
            let Some(len) = bytes[line_start..limit].iter().position(|b| *b == b'\n') else {
                break;
            };
            let line = &bytes[line_start..line_start + len];
            if line.starts_with(b"--- ") {
                closed = true;
                break;
            }
            if let Some(rest) = line.strip_prefix(b"-> ") {
                let tag = rest.split(|b| *b == b' ').next().unwrap_or_default();
                tags.push(String::from_utf8_lossy(tag).into_owned());
            }
            line_start += len + 1;
        }
        assert!(
            closed,
            "{what}: an age header at {at} with no MAC line: {tags:?}"
        );
        found.push(Header { offset: at, tags });
        from = at + VERSION.len();
    }
    found
}

/// Each tape file's age headers, by position; the positions with none (File 0 to the front
/// index, the seal) must have none and every other exactly one, at its start (an envelope or
/// a slice is one age file).
fn headers_by_position(f: &Fixture) -> Vec<(usize, Vec<String>)> {
    let files = recorded::tape_files(f);
    let s = seal(f, &files);
    let mut out = Vec::new();
    for (n, bytes) in files.iter().enumerate() {
        let what = format!("{}: file-{n:03}", f.dir().display());
        let found = scan_age_headers(bytes, &what);
        let plain = n <= 3 || n == files.len() - 1;
        if plain {
            assert!(
                found.is_empty(),
                "{what} is a plaintext file and holds {} age headers",
                found.len()
            );
            continue;
        }
        let kind = s
            .files
            .iter()
            .find(|e| e.position as usize == n)
            .map(|e| e.type_label.as_str())
            .unwrap_or("?");
        assert!(
            matches!(
                kind,
                "tenant_envelope"
                    | "tenant_envelope_backup"
                    | "operator_envelope"
                    | "operator_envelope_backup"
                    | "data_slice"
            ),
            "{what}: the seal names it {kind:?}, not an envelope or a slice"
        );
        assert_eq!(
            found.len(),
            1,
            "{what} ({kind}) holds {} age headers, not one",
            found.len()
        );
        assert_eq!(found[0].offset, 0, "{what} ({kind}): the age file's start");
        out.push((n, found.into_iter().next().unwrap().tags));
    }
    assert_eq!(
        out.len(),
        11,
        "{}: two tenant envelopes, their backups, the operator envelope, its backup and five \
         slices",
        f.dir().display()
    );
    out
}

/// Every age header on the tape, envelopes and slices alike (eleven, one per file), carries
/// one or more `mlkem768x25519` stanzas, exactly one grease stanza, and nothing else: no
/// `X25519` stanza anywhere. Control: the same scan of `recorded-2.0.0` finds an `X25519`
/// stanza in each of its eleven headers and no `mlkem768x25519` one, so the scan sees stanzas.
#[test]
fn every_age_header_on_the_recorded_tape_is_post_quantum_only() {
    for (n, tags) in headers_by_position(&TAPE) {
        let what = format!("{}: file-{n:03}", TAPE.dir().display());
        let pq = tags.iter().filter(|t| *t == PQ).count();
        let grease = tags.iter().filter(|t| t.ends_with("-grease")).count();
        assert!(
            pq >= 1 && grease == 1 && pq + grease == tags.len(),
            "{what}: the header's stanzas are {tags:?}, not {PQ} and one grease"
        );
        assert!(!tags.iter().any(|t| t == "X25519"), "{what}: {tags:?}");
    }
    for (n, tags) in headers_by_position(&V2_0_0) {
        let what = format!("{}: file-{n:03} (control)", V2_0_0.dir().display());
        assert!(tags.iter().any(|t| t == "X25519"), "{what}: {tags:?}");
        assert!(!tags.iter().any(|t| t == PQ), "{what}: {tags:?}");
    }
}

/// Put an `age` on the harness's PATH that says `version` to `--version` and is the stand-in
/// otherwise (as `tests/heir_restore.rs` does).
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

/// The tape's own RESTORE.sh (File 2), as the heir reads it.
fn own_script(files: &[Vec<u8>]) -> Vec<u8> {
    let mut script = files[2].clone();
    while script.last() == Some(&0) {
        script.pop();
    }
    assert!(
        script.starts_with(b"#!"),
        "{}: File 2 of the recorded tape is not the script",
        TAPE.dir().join("file-002").display()
    );
    script
}

/// The tape's OWN RESTORE.sh refuses an `age` that says 1.2.1, naming that version, the
/// requirement and that nothing sealed was read, and leaves nothing in `--to`; with an `age`
/// that says v1.3.2 the same run restores the unit to what EXPECTED says. The script is the
/// tape's, so its words are the ones the heir of this tape will read.
#[test]
fn the_recorded_tapes_own_restore_sh_refuses_age_1_2_1_and_reads_with_v1_3_2() {
    let files = recorded::tape_files(&TAPE);
    let script = own_script(&files);
    let want = recorded::expected(&TAPE);
    let u = want.unit.iter().find(|u| u.name == "alpha-main").unwrap();
    let keys = recorded::recorded_keys(&TAPE);
    let key_refs: Vec<(&'static str, &Path)> =
        keys.iter().map(|(n, p)| (*n, p.as_path())).collect();
    let ctx = TAPE.dir().display().to_string();

    let h = Heir::recorded(&files, &script, &want.tape.label, &key_refs);
    age_saying(&h, "1.2.1");
    let key = h.keys[recorded::key_name_of(&TAPE, &u.tenant)]
        .to_string_lossy()
        .into_owned();
    let dest = h.dest("out-old-age");
    let out = h.run(&[
        "--restore",
        "--key",
        &key,
        "--to",
        dest.to_str().unwrap(),
        "--unit",
        &u.name,
    ]);
    assert_eq!(out.code, 1, "{ctx}: age 1.2.1: {}", out.all());
    let age = h.bin().join("age");
    for needle in [
        format!(
            "the age this script runs is version 1.2.1 ({})",
            age.display()
        ),
        format!("File 0 requires {PQ}"),
        "only age 1.3 or later can read".to_string(),
        "Nothing of this tape's envelopes or slices has been read.".to_string(),
    ] {
        assert!(
            out.stderr.contains(&needle),
            "{ctx}: age 1.2.1: the refusal names {needle:?}\n{}",
            out.stderr
        );
    }
    assert!(
        fs::read_dir(&dest).map(|d| d.count() == 0).unwrap_or(true),
        "{ctx}: age 1.2.1: nothing is left in --to"
    );

    let h = Heir::recorded(&files, &script, &want.tape.label, &key_refs);
    age_saying(&h, "v1.3.2");
    let key = h.keys[recorded::key_name_of(&TAPE, &u.tenant)]
        .to_string_lossy()
        .into_owned();
    let dest = h.dest("out-new-age");
    let out = h.run(&[
        "--restore",
        "--key",
        &key,
        "--to",
        dest.to_str().unwrap(),
        "--unit",
        &u.name,
    ]);
    assert_eq!(out.code, 0, "{ctx}: age v1.3.2: {}", out.all());
    assert!(
        !out.stderr.contains("age 1.3"),
        "{ctx}: age v1.3.2 is not refused: {}",
        out.stderr
    );
    recorded::assert_unit_restored(&TAPE, u, &dest, "the tape's own RESTORE.sh, age v1.3.2");
}

// ---- the real age ----

fn heir_tools_required() -> bool {
    std::env::var("TAPECTL_REQUIRE_HEIR_TOOLS").is_ok_and(|v| v == "1")
}

/// `age --version`'s first word, a leading `v` dropped, as (major, minor), as RESTORE.sh reads
/// it; `None` when it does not parse.
fn parse_age_version(text: &str) -> Option<(u64, u64)> {
    let word = text.split_whitespace().next()?;
    let word = word.strip_prefix('v').unwrap_or(word);
    let mut parts = word.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor_text = parts.next()?;
    let digits: String = minor_text
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    Some((major, digits.parse().ok()?))
}

/// A real `age` 1.3 or later on `PATH`, or why there is none.
fn real_age() -> Result<(PathBuf, String), String> {
    let Some(age) = heir::host_tool("age") else {
        return Err("no `age` is on PATH".to_string());
    };
    let out = Command::new(&age)
        .arg("--version")
        .output()
        .map_err(|e| format!("{} --version: {e}", age.display()))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    match parse_age_version(&text) {
        Some(v) if v >= (1, 3) => Ok((age, text)),
        Some(_) => Err(format!(
            "the `age` on PATH ({}) is version {text}, older than 1.3: it cannot read a \
             post-quantum key",
            age.display()
        )),
        None => Err(format!(
            "the `age` on PATH ({}) gives a version that does not parse: {text:?}",
            age.display()
        )),
    }
}

/// The age file at tape position `e.position`, cut to the size the seal states and checked
/// against the sha256 it states (the padding after it is not age's).
fn cut_age_file(files: &[Vec<u8>], e: &ParsedIndexEntry) -> Vec<u8> {
    let ctx = format!(
        "{}: file-{:03} ({})",
        TAPE.dir().display(),
        e.position,
        e.type_label
    );
    let size = e
        .size_bytes
        .unwrap_or_else(|| panic!("{ctx}: the seal states no size")) as usize;
    let bytes = files[e.position as usize][..size].to_vec();
    assert_eq!(
        Some(recorded::sha256_hex(&bytes)),
        e.sha256_encrypted,
        "{ctx}: the cut is not the file the seal hashes"
    );
    bytes
}

/// What tapectl's own reader (`crypto::chunks::open`) gives for an age file, with the
/// fixture's identities: every chunk authentic.
fn tapectl_opens(bytes: &[u8], keys: &[KeyFile], what: &str) -> Vec<u8> {
    let identities = KeyFile::all_identities(keys);
    let mut reader = chunks::open(bytes, &identities, bytes.len() as u64)
        .unwrap_or_else(|e| panic!("{what}: tapectl's reader: {e}"));
    let mut plain = Vec::new();
    let mut buf: Zeroizing<Vec<u8>> = Zeroizing::default();
    loop {
        match reader.next(&mut buf).unwrap() {
            Next::Authentic => plain.extend_from_slice(&buf),
            Next::Damaged { plain_len } => {
                panic!("{what}: tapectl's reader: a chunk of {plain_len} bytes is damaged")
            }
            Next::End => break,
        }
    }
    plain
}

/// The REAL `age` (Go age 1.3 or later, when one is on `PATH`) opens an envelope of each kind
/// and the first slice of the recorded tape with the fixture's keys (`age -d -i KEY ... FILE`),
/// each to the same bytes tapectl's own reader gives. Item 336: the real age decrypts tapectl's
/// slices and envelopes. Each age file is cut to the size the seal states, as RESTORE.sh cuts
/// it. With no such `age` the test says SKIPPED and passes, unless
/// `TAPECTL_REQUIRE_HEIR_TOOLS=1`, where it fails, naming what it found.
#[test]
fn a_real_age_1_3_or_later_opens_envelopes_and_a_slice_as_tapectl_does() {
    let (age, version) = match real_age() {
        Ok(found) => found,
        Err(why) => {
            assert!(
                !heir_tools_required(),
                "TAPECTL_REQUIRE_HEIR_TOOLS=1 and no real age 1.3 or later: {why}"
            );
            eprintln!(
                "SKIPPED: the real-age check of {}: {why}. Put Go age 1.3 or later on PATH \
                 to run it (TAPECTL_REQUIRE_HEIR_TOOLS=1 makes this a failure).",
                TAPE.name
            );
            return;
        }
    };
    eprintln!("the real age: {} ({version})", age.display());
    let files = recorded::tape_files(&TAPE);
    let s = seal(&TAPE, &files);
    let keys: Vec<KeyFile> = KEYS.iter().map(|n| recorded::key_file(&TAPE, n)).collect();
    let tmp = tempfile::tempdir().unwrap();
    for type_label in ["tenant_envelope", "operator_envelope", "data_slice"] {
        let e = s
            .files
            .iter()
            .find(|e| e.type_label == type_label)
            .unwrap_or_else(|| panic!("{}: the seal names no {type_label}", TAPE.dir().display()));
        let what = format!(
            "{}: file-{:03} ({type_label})",
            TAPE.dir().display(),
            e.position
        );
        let bytes = cut_age_file(&files, e);
        let file = tmp.path().join(format!("file-{:03}.age", e.position));
        fs::write(&file, &bytes).unwrap();
        let mut cmd = Command::new(&age);
        cmd.arg("-d");
        for n in KEYS {
            cmd.arg("-i").arg(recorded::key_path(&TAPE, n));
        }
        let out = cmd.arg(&file).output().unwrap();
        assert!(
            out.status.success(),
            "{what}: the real age ({version}) failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let ours = tapectl_opens(&bytes, &keys, &what);
        assert!(!ours.is_empty(), "{what}: an empty plaintext");
        assert!(
            out.stdout == ours,
            "{what}: the real age gives {} bytes (sha256 {}), tapectl {} bytes (sha256 {})",
            out.stdout.len(),
            recorded::sha256_hex(&out.stdout),
            ours.len(),
            recorded::sha256_hex(&ours)
        );
        eprintln!(
            "{what}: the real age and tapectl give the same {} bytes",
            ours.len()
        );
    }
}
