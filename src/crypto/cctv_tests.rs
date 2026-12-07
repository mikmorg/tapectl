//! The community age test vectors for the post-quantum hybrid recipient
//! (C2SP/CCTV, `tests/fixtures/cctv-age/`, whose README names the commit),
//! read through tapectl's own decrypt paths (ADR-0012 item 336, plan step 4):
//!
//! - the envelope's open, [`decrypt_envelope`] (what `unpack_envelope` and so
//!   every envelope read, `catalog rebuild`'s included, goes through), read
//!   to the end;
//! - the slice read's, [`chunks::open`] read chunk by chunk to the end, and
//!   the file key its `KeyGrab` unwraps ([`chunks::unwrapped_file_key`]),
//!   classified as a restore classifies it ([`is_no_matching_key`]).
//!
//! A lib test, not an integration file: the key `KeyGrab` notes and the
//! envelope's age open are crate-private.
//!
//! What is strict: a vector that does not say `success` never decrypts on
//! either path. Where `age` names a failure otherwise than the vector does,
//! the vector is listed below with age's words, so a change in either shows.

use std::collections::BTreeSet;
use std::io::{Cursor, Read};

use age::secrecy::zeroize::Zeroizing;
use sha2::{Digest, Sha256};

use crate::crypto::chunks::{self, Next};
use crate::crypto::identity::{AnyIdentity, IdentityKind, PQ_IDENTITY_PREFIX};
use crate::volume::envelope::{decrypt_envelope, OpenError};
use crate::volume::restore::is_no_matching_key;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cctv-age");

/// Every vector the directory holds; the test fails on one more or one less.
const VECTORS: [&str; 19] = [
    "armor_hybrid",
    "hybrid",
    "hybrid_and_x25519",
    "hybrid_bad_tag",
    "hybrid_currupted_enc_mlkem",
    "hybrid_currupted_enc_x25519",
    "hybrid_extra_argument",
    "hybrid_grease",
    "hybrid_identity",
    "hybrid_long_file_key",
    "hybrid_long_share",
    "hybrid_low_order",
    "hybrid_multiple_recipients",
    "hybrid_no_match",
    "hybrid_not_canonical_body",
    "hybrid_not_canonical_enc",
    "hybrid_short_share",
    "hybrid_uppercase",
    "hybrid_x25519_arg",
];

/// `header failure` vectors that age 0.13 reports as "no identity matched"
/// rather than a header error. They still never decrypt; this list pins
/// which they are, so a change in age's classification shows here.
const HEADER_FAILURE_AGE_CALLS_NO_MATCH: &[&str] = &[];

/// What each path says of each vector today, in tapectl's words (age's
/// inside them), as [`Outcome::short`] gives them: the regression pin for a
/// change in how the header is read (step 4's buffered read) or in age.
/// Every `header failure` is a refusal that is not "no match" on both paths;
/// `hybrid_not_canonical_body` is age's "Unknown age format" (its parser
/// does not take the stanza as v1), the rest "Header is invalid".
/// `armor_hybrid` is refused as a header: tapectl reads no armor.
const OUTCOMES: [(&str, &str, &str); 19] = [
    ("armor_hybrid", "failed (encryption error: envelope decryptor: Header is invalid)", "failed (encryption error: decryptor: Header is invalid)"),
    ("hybrid", "decrypted", "decrypted"),
    ("hybrid_and_x25519", "decrypted", "decrypted"),
    ("hybrid_bad_tag", "no match (not a recipient)", "no match (encryption error: decrypt: No matching keys found)"),
    ("hybrid_currupted_enc_mlkem", "no match (not a recipient)", "no match (encryption error: decrypt: No matching keys found)"),
    ("hybrid_currupted_enc_x25519", "no match (not a recipient)", "no match (encryption error: decrypt: No matching keys found)"),
    ("hybrid_extra_argument", "failed (encryption error: envelope at position 0: decrypt failed: Header is invalid)", "failed (encryption error: decrypt: Header is invalid)"),
    ("hybrid_grease", "decrypted", "decrypted"),
    ("hybrid_identity", "failed (encryption error: envelope at position 0: decrypt failed: Header is invalid)", "failed (encryption error: decrypt: Header is invalid)"),
    ("hybrid_long_file_key", "failed (encryption error: envelope at position 0: decrypt failed: Header is invalid)", "failed (encryption error: decrypt: Header is invalid)"),
    ("hybrid_long_share", "failed (encryption error: envelope at position 0: decrypt failed: Header is invalid)", "failed (encryption error: decrypt: Header is invalid)"),
    ("hybrid_low_order", "failed (encryption error: envelope at position 0: decrypt failed: Header is invalid)", "failed (encryption error: decrypt: Header is invalid)"),
    ("hybrid_multiple_recipients", "decrypted", "decrypted"),
    ("hybrid_no_match", "no match (not a recipient)", "no match (encryption error: decrypt: No matching keys found)"),
    ("hybrid_not_canonical_body", "failed (encryption error: envelope decryptor: Unknown age format.\nHave you tried upgrading to the latest version?)", "failed (encryption error: decryptor: Unknown age format.\nHave you tried upgrading to the latest version?)"),
    ("hybrid_not_canonical_enc", "failed (encryption error: envelope at position 0: decrypt failed: Header is invalid)", "failed (encryption error: decrypt: Header is invalid)"),
    ("hybrid_short_share", "failed (encryption error: envelope at position 0: decrypt failed: Header is invalid)", "failed (encryption error: decrypt: Header is invalid)"),
    ("hybrid_uppercase", "no match (not a recipient)", "no match (encryption error: decrypt: No matching keys found)"),
    ("hybrid_x25519_arg", "failed (encryption error: envelope at position 0: decrypt failed: Header is invalid)", "failed (encryption error: decrypt: Header is invalid)"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Success,
    NoMatch,
    HeaderFailure,
}

struct Vector {
    name: String,
    expect: Expect,
    /// The plaintext's sha256, lowercase hex (`success` only).
    payload: Option<String>,
    file_key: String,
    identities: Vec<AnyIdentity>,
    armored: bool,
    /// The age file, inflated if the vector was zlib-compressed.
    age: Vec<u8>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn parse(name: &str, bytes: &[u8]) -> Vector {
    let split = bytes
        .windows(2)
        .position(|w| w == b"\n\n")
        .unwrap_or_else(|| panic!("{name}: no blank line after the header"));
    let header = std::str::from_utf8(&bytes[..split])
        .unwrap_or_else(|e| panic!("{name}: header is not UTF-8: {e}"));
    let body = &bytes[split + 2..];
    let (mut expect, mut payload, mut file_key) = (None, None, None);
    let (mut identities, mut armored, mut zlib) = (Vec::new(), false, false);
    for line in header.lines() {
        let (key, value) = line
            .split_once(": ")
            .unwrap_or_else(|| panic!("{name}: header line {line:?}"));
        match key {
            "expect" => {
                expect = Some(match value {
                    "success" => Expect::Success,
                    "no match" => Expect::NoMatch,
                    "header failure" => Expect::HeaderFailure,
                    other => panic!("{name}: expect {other:?} is not one these vectors use"),
                })
            }
            "payload" => payload = Some(value.to_string()),
            "file key" => file_key = Some(value.to_string()),
            "identity" => {
                let id: AnyIdentity = value
                    .parse()
                    .unwrap_or_else(|e| panic!("{name}: identity does not parse: {e}"));
                let by_prefix = if value.starts_with(PQ_IDENTITY_PREFIX) {
                    IdentityKind::MlKem768X25519
                } else {
                    IdentityKind::X25519
                };
                assert_eq!(id.kind(), by_prefix, "{name}: identity kind");
                identities.push(id);
            }
            "armored" => armored = value == "yes",
            "compressed" => {
                assert_eq!(value, "zlib", "{name}: compression");
                zlib = true;
            }
            "comment" => {}
            other => panic!("{name}: header key {other:?} is not one these vectors use"),
        }
    }
    assert!(
        identities
            .iter()
            .any(|id| id.kind() == IdentityKind::MlKem768X25519),
        "{name}: a hybrid vector names a post-quantum identity"
    );
    let age = if zlib {
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(body)
            .read_to_end(&mut out)
            .unwrap_or_else(|e| panic!("{name}: zlib: {e}"));
        out
    } else {
        body.to_vec()
    };
    Vector {
        name: name.to_string(),
        expect: expect.unwrap_or_else(|| panic!("{name}: no expect")),
        payload,
        file_key: file_key.unwrap_or_else(|| panic!("{name}: no file key")),
        identities,
        armored,
        age,
    }
}

fn load(name: &str) -> Vector {
    let path = format!("{DIR}/{name}");
    parse(
        name,
        &std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}")),
    )
}

/// What one path made of a vector.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// Decrypted to the end: the plaintext's sha256, and the file key where
    /// the path exposes it.
    Decrypted {
        payload: String,
        file_key: Option<String>,
    },
    /// "Not a recipient", in tapectl's own terms for that path.
    NoMatch(String),
    /// Any other refusal, in tapectl's words.
    Failed(String),
}

impl Outcome {
    fn short(&self) -> String {
        match self {
            Outcome::Decrypted { .. } => "decrypted".to_string(),
            Outcome::NoMatch(e) => format!("no match ({e})"),
            Outcome::Failed(e) => format!("failed ({e})"),
        }
    }
}

fn envelope_path(v: &Vector) -> Outcome {
    match decrypt_envelope(Cursor::new(&v.age), &v.identities, 0) {
        Ok(mut reader) => {
            let mut plain = Vec::new();
            match reader.read_to_end(&mut plain) {
                Ok(_) => Outcome::Decrypted {
                    payload: sha256_hex(&plain),
                    file_key: None,
                },
                Err(e) => Outcome::Failed(format!("payload: {e}")),
            }
        }
        Err(OpenError::NoMatchingKey) => Outcome::NoMatch("not a recipient".to_string()),
        Err(OpenError::Failed(e)) => Outcome::Failed(e.to_string()),
    }
}

fn slice_path(v: &Vector) -> Outcome {
    let key = chunks::unwrapped_file_key(Cursor::new(&v.age), &v.identities);
    let opened = chunks::open(Cursor::new(&v.age), &v.identities, v.age.len() as u64);
    let classify = |e: &crate::error::TapectlError| {
        if is_no_matching_key(e) {
            Outcome::NoMatch(e.to_string())
        } else {
            Outcome::Failed(e.to_string())
        }
    };
    let mut reader = match (opened, &key) {
        (Ok(reader), Ok(_)) => reader,
        (Err(e), Err(k)) => {
            assert_eq!(
                e.to_string(),
                k.to_string(),
                "{}: the open and its key read refuse alike",
                v.name
            );
            return classify(&e);
        }
        (opened, key) => panic!(
            "{}: the open ({}) and its key read ({}) disagree",
            v.name,
            if opened.is_ok() { "opened" } else { "refused" },
            if key.is_ok() { "a key" } else { "refused" },
        ),
    };
    let (mut plain, mut buf) = (Vec::new(), Zeroizing::new(Vec::new()));
    loop {
        let index = reader.index();
        match reader.next(&mut buf) {
            Ok(Next::Authentic) => plain.extend_from_slice(&buf),
            Ok(Next::Damaged { .. }) => return Outcome::Failed(format!("chunk {index} damaged")),
            Ok(Next::End) => break,
            Err(e) => return Outcome::Failed(format!("chunk {index}: {e}")),
        }
    }
    Outcome::Decrypted {
        payload: sha256_hex(&plain),
        file_key: Some(hex(&key.unwrap())),
    }
}

/// Both paths' outcomes for `v`, or why they are not what the vector says.
fn check(v: &Vector) -> Result<(Outcome, Outcome), String> {
    let (env, slice) = (envelope_path(v), slice_path(v));
    let name = &v.name;
    for (path, got) in [("envelope", &env), ("slice", &slice)] {
        // The non-negotiable part: nothing but `success` ever decrypts.
        if v.armored || v.expect != Expect::Success {
            if let Outcome::Decrypted { .. } = got {
                return Err(format!("{name}: the {path} path decrypted it"));
            }
        }
        if v.armored {
            continue; // tapectl reads no armor: it must not decrypt, as above
        }
        match (v.expect, got) {
            (Expect::Success, Outcome::Decrypted { payload, file_key }) => {
                let want = v.payload.as_deref().unwrap_or_default();
                if payload != want {
                    return Err(format!(
                        "{name}: the {path} path's plaintext is {payload}, the vector's {want}"
                    ));
                }
                if let Some(key) = file_key {
                    if *key != v.file_key {
                        return Err(format!(
                            "{name}: the {path} path unwrapped key {key}, the vector's {}",
                            v.file_key
                        ));
                    }
                }
            }
            (Expect::NoMatch, Outcome::NoMatch(_)) => {}
            (Expect::HeaderFailure, Outcome::Failed(_))
                if !HEADER_FAILURE_AGE_CALLS_NO_MATCH.contains(&name.as_str()) => {}
            (Expect::HeaderFailure, Outcome::NoMatch(_))
                if HEADER_FAILURE_AGE_CALLS_NO_MATCH.contains(&name.as_str()) => {}
            (expect, got) => {
                return Err(format!(
                    "{name}: expect {expect:?}, the {path} path: {}",
                    got.short()
                ))
            }
        }
    }
    Ok((env, slice))
}

#[test]
fn every_hybrid_vector_reads_as_the_vector_says_through_both_paths() {
    let found: BTreeSet<String> = std::fs::read_dir(DIR)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != "README.md" && n != ".gitattributes")
        .collect();
    let want: BTreeSet<String> = VECTORS.iter().map(|s| s.to_string()).collect();
    assert_eq!(found, want, "the vectors in {DIR}");
    assert_eq!(found.len(), 19);

    let mut failures = Vec::new();
    let mut tried = 0;
    for name in &found {
        let v = load(name);
        tried += 1;
        match check(&v) {
            Ok((env, slice)) => {
                eprintln!(
                    "cctv {name:<28} expect {:<13} envelope: {} | slice: {}",
                    format!("{:?}", v.expect),
                    env.short(),
                    slice.short()
                );
                let pinned = OUTCOMES
                    .iter()
                    .find(|(n, _, _)| n == name)
                    .unwrap_or_else(|| panic!("{name}: no pinned outcome"));
                if (env.short().as_str(), slice.short().as_str()) != (pinned.1, pinned.2) {
                    failures.push(format!(
                        "{name}: now envelope {:?}, slice {:?}; pinned {:?}, {:?}",
                        env.short(),
                        slice.short(),
                        pinned.1,
                        pinned.2
                    ));
                }
            }
            Err(e) => failures.push(e),
        }
    }
    assert_eq!(tried, 19, "every vector was read");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The comparator's positive control: the `hybrid` vector passes, and each
/// of a payload byte flipped, a wrong plaintext hash and a wrong file key
/// turns it red.
#[test]
fn the_vector_check_goes_red_on_a_flipped_byte_a_wrong_hash_or_a_wrong_key() {
    let good = load("hybrid");
    assert!(check(&good).is_ok(), "the control's own vector passes");

    let mut flipped = load("hybrid");
    let last = flipped.age.len() - 1;
    flipped.age[last] ^= 0x01;
    let err = check(&flipped).expect_err("a flipped payload byte");
    assert!(err.contains("path"), "{err}");

    let mut wrong_hash = load("hybrid");
    let p = wrong_hash.payload.as_mut().unwrap();
    let first = if p.starts_with('0') { "1" } else { "0" };
    p.replace_range(..1, first);
    let err = check(&wrong_hash).expect_err("a wrong plaintext hash");
    assert!(err.contains("plaintext"), "{err}");

    let mut wrong_key = load("hybrid");
    let first = if wrong_key.file_key.starts_with('0') {
        "1"
    } else {
        "0"
    };
    wrong_key.file_key.replace_range(..1, first);
    let err = check(&wrong_key).expect_err("a wrong file key");
    assert!(err.contains("unwrapped key"), "{err}");
}
