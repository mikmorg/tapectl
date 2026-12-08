//! Item 336, step 2b: everything tapectl writes is sealed to post-quantum
//! recipients only. A scanner over the bytes themselves
//! (`crypto::recipient::scan_age_headers`) finds every age header in every
//! file `stage create` leaves in staging and in every tape file `volume
//! write` writes (each slice, each tenant envelope and its backup, the
//! operator envelope and its backup), and each must hold `mlkem768x25519`
//! stanzas, one per recipient of its kind of file, and exactly one grease
//! stanza, nothing else. The positive control runs the same scanner over the
//! recorded 2.0.0 tape (read only), whose headers are X25519.

use std::fs;
use std::path::{Path, PathBuf};

use super::fixture::{noise, Home, Item, OPERATOR, TENANT, TENANT_TWO};
use crate::crypto::recipient::{scan_age_headers, ScannedHeader};
use crate::db::queries;

/// Every regular file under `dir`, recursively, sorted.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let t = e.file_type().unwrap();
            if t.is_dir() {
                todo.push(e.path());
            } else if t.is_file() {
                out.push(e.path());
            }
        }
    }
    out.sort();
    out
}

/// How many active keys `tenant` has (the escrow's is never among them).
fn keys_of(h: &Home, tenant: &str) -> usize {
    let t = queries::get_tenant_by_name(&h.conn, tenant)
        .unwrap()
        .unwrap();
    queries::get_active_keys_for_tenant(&h.conn, t.id)
        .unwrap()
        .len()
}

fn assert_post_quantum_only(what: &str, headers: &[ScannedHeader]) {
    for header in headers {
        assert!(
            header.is_post_quantum_only(),
            "{what}: the header at {} is not post-quantum only: {:?}",
            header.offset,
            header.tags
        );
    }
}

#[test]
fn every_header_stage_create_and_volume_write_make_is_post_quantum_only() {
    let mut h = Home::new("64K", None, 1);
    h.unit(
        TENANT,
        "ua",
        &[
            Item::file("a.bin", noise(150_000, 1)),
            Item::file("a.txt", b"alpha".to_vec()),
        ],
    );
    h.unit(TENANT_TWO, "ub", &[Item::file("b.txt", b"bravo".to_vec())]);
    let operator = keys_of(&h, OPERATOR);
    let slice_recipients = |tenant: &str| keys_of(&h, tenant) + operator + 1;
    let (ua_n, ub_n) = (slice_recipients(TENANT), slice_recipients(TENANT_TWO));
    assert!(ua_n >= 3 && ub_n >= 3, "a tenant, the operator, the escrow");

    // What `stage create` leaves in staging: every file scanned, and every
    // header found post-quantum only, to the unit's recipients.
    for (unit, recipients) in [("ua", ua_n), ("ub", ub_n)] {
        let before: Vec<PathBuf> = files_under(Path::new(&h.config.staging.directory));
        h.stage(unit);
        let mut headers = 0;
        for file in files_under(Path::new(&h.config.staging.directory)) {
            if before.contains(&file) {
                continue;
            }
            let found = scan_age_headers(&fs::read(&file).unwrap());
            assert_post_quantum_only(&file.display().to_string(), &found);
            for header in &found {
                assert_eq!(header.recipients(), recipients, "{}", file.display());
            }
            headers += found.len();
        }
        assert!(
            headers as i64 >= h.num_slices(unit),
            "{unit}: a header for each of its slices at least, found {headers}"
        );
    }
    assert!(h.num_slices("ua") >= 3, "ua spans slices");

    // Every tape file `volume write` writes.
    h.volume("HS-1");
    h.write("HS-1");
    let tape = &h.tapes["HS-1"].files;
    let mut at_start = Vec::new();
    for (position, file) in tape.iter().enumerate() {
        let found = scan_age_headers(file);
        assert_post_quantum_only(&format!("tape file {position}"), &found);
        for header in found {
            if header.offset == 0 {
                at_start.push((position, header.recipients()));
            } else {
                panic!("tape file {position}: an age header at {}", header.offset);
            }
        }
    }
    // Each slice, to its unit's recipients.
    let mut slices = Vec::new();
    for (unit, recipients) in [("ua", ua_n), ("ub", ub_n)] {
        for n in 1..=h.num_slices(unit) {
            let position = h.position("HS-1", unit, n);
            assert!(
                at_start.contains(&(position, recipients)),
                "{unit} slice {n} at {position}: {at_start:?}"
            );
            slices.push(position);
        }
    }
    // And the envelopes: each tenant's and its backup (the tenant, the
    // operator, the escrow), the operator's and its backup (the operator, the
    // escrow).
    let mut envelopes: Vec<usize> = at_start
        .iter()
        .filter(|(p, _)| !slices.contains(p))
        .map(|(_, n)| *n)
        .collect();
    envelopes.sort_unstable();
    let mut want = vec![ua_n, ua_n, ub_n, ub_n, operator + 1, operator + 1];
    want.sort_unstable();
    assert_eq!(
        envelopes, want,
        "two tenant envelopes and two operator envelopes, primaries and backups"
    );
}

/// Item 336, plan step 10: a unit the operator tenant owns (`tapectl setup`'s
/// default tenant for its collection) names each operator key once, in its
/// slices' headers, in the recipient list its stage set records, and in its
/// tenant envelope: the operator's keys and the escrow, not the operator's
/// keys twice.
#[test]
fn an_operator_owned_unit_names_each_operator_key_once() {
    let mut h = Home::new("64K", None, 1);
    h.unit(OPERATOR, "uo", &[Item::file("o.txt", b"oscar".to_vec())]);
    let operator = keys_of(&h, OPERATOR);
    assert!(
        operator >= 2,
        "the operator's primary and backup: {operator}"
    );
    let recipients = operator + 1;

    let before: Vec<PathBuf> = files_under(Path::new(&h.config.staging.directory));
    let stage_set = h.stage("uo");
    let json: String = h
        .conn
        .query_row(
            "SELECT key_fingerprints FROM stage_sets WHERE id = ?1",
            [stage_set],
            |r| r.get(0),
        )
        .unwrap();
    let recorded: Vec<String> = serde_json::from_str(&json).unwrap();
    let distinct: std::collections::BTreeSet<&String> = recorded.iter().collect();
    assert_eq!(
        (recorded.len(), distinct.len()),
        (recipients, recipients),
        "the recorded list: {recorded:?}"
    );
    let mut headers = 0;
    for file in files_under(Path::new(&h.config.staging.directory)) {
        if before.contains(&file) {
            continue;
        }
        for header in scan_age_headers(&fs::read(&file).unwrap()) {
            assert_eq!(header.recipients(), recipients, "{}", file.display());
            headers += 1;
        }
    }
    assert!(headers >= 1, "a staged header to read");

    h.volume("HO-1");
    h.write("HO-1");
    let mut on_tape: Vec<usize> = h.tapes["HO-1"]
        .files
        .iter()
        .flat_map(|file| scan_age_headers(file))
        .map(|header| header.recipients())
        .collect();
    on_tape.sort_unstable();
    on_tape.dedup();
    assert_eq!(
        on_tape,
        [recipients],
        "every slice and envelope on the tape, the operator tenant's included"
    );
}

/// The positive control: the same scanner over the recorded 2.0.0 tape (read
/// only, never changed) finds its headers, and they are X25519, so
/// `is_post_quantum_only` refuses each. A scanner that found nothing, or
/// passed anything, would fail here.
#[test]
fn the_scanner_finds_the_x25519_headers_of_the_recorded_tape() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recorded-2.0.0");
    let mut headers = 0;
    let mut files_with_one = 0;
    for n in 0..16 {
        let file = dir.join(format!("file-{n:03}"));
        let found = scan_age_headers(&fs::read(&file).unwrap());
        if !found.is_empty() {
            files_with_one += 1;
        }
        for header in &found {
            assert!(
                !header.is_post_quantum_only(),
                "{}: {:?}",
                file.display(),
                header.tags
            );
            assert!(
                header.tags.iter().any(|t| t == "X25519") && header.recipients() == 0,
                "{}: {:?}",
                file.display(),
                header.tags
            );
        }
        headers += found.len();
    }
    // Five slices, two tenant envelopes and the operator's, each with its
    // backup: eleven files sealed with age, one header each.
    assert_eq!(
        (files_with_one, headers),
        (11, 11),
        "{files_with_one} files, {headers} headers"
    );
    eprintln!("recorded 2.0.0 tape: {headers} X25519 headers in {files_with_one} files");
}
