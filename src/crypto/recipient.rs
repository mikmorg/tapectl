//! The recipients tapectl WRITES to (ADR-0012 items 336 and 337, step 2b).
//!
//! Everything tapectl encrypts (a slice, a tenant envelope, the operator
//! envelope, the kit's `catalog.db.age`) is sealed to age's post-quantum
//! `mlkem768x25519` recipients only (`age1pq1…`, [`age::pq::Recipient`]).
//! age refuses to mix post-quantum and X25519 recipients in one file, and a
//! 2.0 or 2.1 home's keys are X25519, so such a home is read and never
//! written from (item 337): an X25519 recipient offered for any write is
//! refused by name, pointing at the fresh start.
//!
//! [`parse_write_recipient`] is the one parser every write path uses
//! (`staging::build_encryptor`, key import, `--escrow-public-key`), and
//! [`check_write_recipients`] is the shared pre-flight a command runs over
//! the recipient set it is about to use, before it reads a source or touches
//! a drive.
//!
//! Reading is not decided here: `crypto::identity::AnyIdentity` still opens
//! X25519 files (the recorded 2.0.0 tape).

use crate::error::{Result, TapectlError};

/// The start of a post-quantum recipient's encoding (Bech32 HRP `age1pq`).
pub const PQ_RECIPIENT_PREFIX: &str = "age1pq1";

/// How many characters of a public key a refusal, a table or a log line
/// shows. A post-quantum key is 1959 characters; its first 24 are `age1pq1`
/// and 17 of its data, enough to tell keys apart by eye.
pub const SHOWN_KEY_CHARS: usize = 24;

/// An age header's fixed part: the version line (`age-encryption.org/v1`,
/// 22 bytes) and the MAC line (`--- ` and 43 base64 characters, 48), measured
/// in step 2b of item 336.
pub const AGE_HEADER_FIXED_BYTES: u64 = 22 + 48;

/// One `mlkem768x25519` stanza, measured identical on every draw in step 2b
/// of item 336: its argument line of 1,513 bytes (`-> mlkem768x25519 ` and
/// the 1,120-byte encapsulation in 1,494 base64 characters) and its 32-byte
/// body's line of 44.
pub const PQ_STANZA_BYTES: u64 = 1_513 + 44;

/// The largest grease stanza age adds to every header: age-core 0.13's
/// `grease_the_joint` draws a tag of up to 8 characters plus `-grease`, up
/// to 4 arguments of up to 8 characters each, and a body of up to 99 bytes;
/// the argument line is then at most 55 bytes and the body's lines 135.
pub const AGE_GREASE_MAX_BYTES: u64 = 55 + 135;

/// age's payload nonce, written right after the header.
pub const AGE_NONCE_BYTES: u64 = 16;

/// The most an age header to `n` post-quantum recipients and its nonce can
/// take: the fixed part, `n` stanzas, the largest grease, the nonce.
pub const fn header_and_nonce_bytes(n: u64) -> u64 {
    AGE_HEADER_FIXED_BYTES + PQ_STANZA_BYTES * n + AGE_GREASE_MAX_BYTES + AGE_NONCE_BYTES
}

/// The largest `n` whose [`header_and_nonce_bytes`] fits in `limit`.
const fn max_recipients_within(limit: u64) -> u64 {
    (limit - header_and_nonce_bytes(0)) / PQ_STANZA_BYTES
}

/// The most recipients one file tapectl writes may be sealed to (item 336,
/// step 2b): the largest count whose header and nonce always fit in
/// [`super::MAX_AGE_HEADER_BYTES`], so `catalog rebuild`'s attest can read
/// every header it meets. 41 at 64 KiB; a home's usual file has 5 (two
/// tenant keys, two operator keys, the escrow).
pub const MAX_RECIPIENTS: usize = max_recipients_within(super::MAX_AGE_HEADER_BYTES) as usize;

const _: () = {
    let max = super::MAX_AGE_HEADER_BYTES;
    assert!(header_and_nonce_bytes(MAX_RECIPIENTS as u64) <= max);
    assert!(header_and_nonce_bytes(MAX_RECIPIENTS as u64 + 1) > max);
};

/// `key` shortened for display: its first [`SHOWN_KEY_CHARS`] characters,
/// with `…` when anything was cut. Never the whole of a long key.
pub fn shorten(key: &str) -> String {
    let mut chars = key.chars();
    let head: String = chars.by_ref().take(SHOWN_KEY_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Whether `key` has the shape of an age X25519 recipient: `age1` and 58
/// Bech32 data characters (no checksum check: without age's `legacy` feature
/// tapectl cannot parse one, and a mistyped X25519 key is still X25519).
pub fn looks_x25519(key: &str) -> bool {
    const BECH32: &str = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    key.len() == 62
        && key
            .strip_prefix("age1")
            .is_some_and(|data| data.chars().all(|c| BECH32.contains(c)))
}

/// Parse `key`, a key OFFERED to tapectl (`key import`, a value typed on the
/// command line), as a recipient tapectl may write to: post-quantum only.
///
/// `what` names where the key came from, for the refusal ("the key in
/// FILE", "the value given"). Refused, each by its own [`TapectlError`]
/// variant: an X25519 recipient ([`TapectlError::X25519Recipient`], whose
/// remedy is a post-quantum key in its place: anyone can still make an
/// X25519 key today), and anything else that is not a post-quantum recipient
/// ([`TapectlError::NotARecipient`]). A refusal shows the key [`shorten`]ed,
/// never whole.
pub fn parse_write_recipient(key: &str, what: &str) -> Result<age::pq::Recipient> {
    parse(key, what, false)
}

/// [`parse_write_recipient`] for a key the home's own catalog holds: an
/// X25519 one there was made before 2.2.0, and its refusal names the fresh
/// start (item 337). `staging::build_encryptor` and
/// [`check_write_recipients`] parse with it.
pub fn parse_home_recipient(key: &str, what: &str) -> Result<age::pq::Recipient> {
    parse(key, what, true)
}

fn parse(key: &str, what: &str, home: bool) -> Result<age::pq::Recipient> {
    if key.to_ascii_uppercase().starts_with("AGE-SECRET-KEY-") {
        // Not one character of it is shown: it is a secret.
        return Err(TapectlError::NotARecipient {
            what: what.to_string(),
            shown: "a secret key, not shown".to_string(),
            reason: "that is a secret key, not a public key (a recipient starts age1pq1)"
                .to_string(),
        });
    }
    if key.starts_with(PQ_RECIPIENT_PREFIX) {
        return key
            .parse::<age::pq::Recipient>()
            .map_err(|reason| TapectlError::NotARecipient {
                what: what.to_string(),
                shown: shorten(key),
                reason: format!(
                    "{reason}: a post-quantum public key is age1pq1 followed by 1952 \
                     characters, with a checksum; check it against the copy it came from"
                ),
            });
    }
    if looks_x25519(key) {
        return Err(TapectlError::X25519Recipient {
            what: what.to_string(),
            shown: shorten(key),
            home,
        });
    }
    Err(TapectlError::NotARecipient {
        what: what.to_string(),
        shown: shorten(key),
        reason: "tapectl writes only to post-quantum (mlkem768x25519) recipients, whose \
                 public keys start age1pq1"
            .to_string(),
    })
}

/// `keys` with each exact repeat dropped, every key where it first appears
/// (item 336, plan step 10). Every recipient list tapectl seals a file to is
/// made through it: a slice's (`queries::recipient_list_with_escrow`) and an
/// envelope's (`volume::build::envelope_recipients`). A unit the operator
/// tenant owns, as `tapectl setup` makes by default, chains the operator's
/// keys twice (the tenant's, then the operator's); each is one recipient, so
/// none counts twice toward [`MAX_RECIPIENTS`] or gives age a stanza twice. A
/// list with nothing repeated comes back as it went in, in the same order.
pub fn distinct_recipients<I: IntoIterator<Item = String>>(keys: I) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in keys {
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

/// The pre-flight every command that encrypts runs over each recipient list
/// it is about to seal one file to (item 336, step 2b), before it reads a
/// source or touches a drive: each key must be one [`parse_home_recipient`]
/// accepts, the very parse `staging::build_encryptor` makes, and the list no
/// longer than [`MAX_RECIPIENTS`] ([`TapectlError::TooManyRecipients`]), so
/// nothing is refused only at the first encryption, after hours of tar or a
/// loaded cartridge, and no header outgrows what the attest reads.
pub fn check_write_recipients<S: AsRef<str>>(keys: &[S]) -> Result<()> {
    for key in keys {
        parse_home_recipient(key.as_ref(), "a recipient of this write")?;
    }
    if keys.len() > MAX_RECIPIENTS {
        return Err(TapectlError::TooManyRecipients {
            count: keys.len(),
            limit: MAX_RECIPIENTS,
        });
    }
    Ok(())
}

/// One age header found by [`scan_age_headers`]: where it starts and the tag
/// of each of its stanzas, in order.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct ScannedHeader {
    pub(crate) offset: usize,
    pub(crate) tags: Vec<String>,
}

#[cfg(test)]
impl ScannedHeader {
    /// What everything tapectl writes must be (item 336, step 2b): one or
    /// more `mlkem768x25519` stanzas and exactly one grease stanza, nothing
    /// else.
    pub(crate) fn is_post_quantum_only(&self) -> bool {
        let pq = self.tags.iter().filter(|t| *t == "mlkem768x25519").count();
        let grease = self.tags.iter().filter(|t| t.ends_with("-grease")).count();
        pq >= 1 && grease == 1 && pq + grease == self.tags.len()
    }

    /// How many `mlkem768x25519` stanzas the header has.
    pub(crate) fn recipients(&self) -> usize {
        self.tags.iter().filter(|t| *t == "mlkem768x25519").count()
    }
}

/// Every age header anywhere in `bytes`, by its version line
/// (`age-encryption.org/v1`): a test's scanner over tape files, staging
/// files and kit files, which finds headers wherever they are, at a file's
/// start or inside a tar. A version line with no MAC line within
/// [`crate::crypto::MAX_AGE_HEADER_BYTES`] fails the test.
#[cfg(test)]
pub(crate) fn scan_age_headers(bytes: &[u8]) -> Vec<ScannedHeader> {
    const VERSION: &[u8] = b"age-encryption.org/v1\n";
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = bytes[from..]
        .windows(VERSION.len())
        .position(|w| w == VERSION)
        .map(|p| from + p)
    {
        let limit = (at + crate::crypto::MAX_AGE_HEADER_BYTES as usize).min(bytes.len());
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
        assert!(closed, "an age header at {at} with no MAC line: {tags:?}");
        found.push(ScannedHeader { offset: at, tags });
        from = at + VERSION.len();
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;

    #[test]
    fn distinct_recipients_drops_repeats_and_keeps_first_order() {
        let list = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        assert_eq!(
            distinct_recipients(list(&["p", "b", "p", "b", "e"])),
            list(&["p", "b", "e"])
        );
        assert_eq!(
            distinct_recipients(list(&["t", "p", "b", "e"])),
            list(&["t", "p", "b", "e"])
        );
        assert_eq!(
            distinct_recipients(list(&["e", "t", "e"])),
            list(&["e", "t"])
        );
        assert!(distinct_recipients(Vec::new()).is_empty());
    }

    fn pq_public() -> String {
        age::pq::Identity::generate().to_public().to_string()
    }

    fn x25519_public() -> String {
        #[allow(deprecated)] // an X25519 key, to be refused
        let id = age::x25519::Identity::generate();
        id.to_public().to_string()
    }

    #[test]
    fn a_post_quantum_recipient_parses_and_is_1959_characters() {
        let key = pq_public();
        assert_eq!(key.len(), 1959, "the length the messages state");
        assert!(key.starts_with(PQ_RECIPIENT_PREFIX));
        assert_eq!(
            parse_write_recipient(&key, "k").unwrap().to_string(),
            key,
            "the parse keeps the key"
        );
        check_write_recipients(&[key.clone(), pq_public()]).unwrap();
    }

    #[test]
    fn an_x25519_recipient_is_refused_by_name_shortened_with_the_remedy_for_its_origin() {
        let key = x25519_public();
        assert!(
            looks_x25519(&key),
            "control: age's own X25519 key has the shape"
        );
        // Offered (`key import`, a value given): anyone can make an X25519
        // key today, so the remedy is a post-quantum key, not the fresh start.
        let err = parse_write_recipient(&key, "the key in fam.pub").unwrap_err();
        assert!(
            matches!(&err, TapectlError::X25519Recipient { shown, home: false, .. }
                if *shown == shorten(&key)),
            "{err:?}"
        );
        let msg = err.to_string();
        for want in [
            "the key in fam.pub",
            "X25519",
            "post-quantum (mlkem768x25519)",
            "age-keygen -pq",
            "ADR-0012 items 336 and 337",
            &shorten(&key),
        ] {
            assert!(msg.contains(want), "want {want:?} in {msg}");
        }
        for never in ["made before 2.2.0", "fresh start", &key] {
            assert!(!msg.contains(never), "not {never:?} in {msg}");
        }

        // Held by the home's own catalog: made before 2.2.0, the fresh start.
        let err = parse_home_recipient(&key, "a key of this home").unwrap_err();
        assert!(
            matches!(&err, TapectlError::X25519Recipient { home: true, .. }),
            "{err:?}"
        );
        let msg = err.to_string();
        for want in [
            "a key of this home",
            "made before 2.2.0",
            "fresh start",
            "ADR-0012 item 337",
            &shorten(&key),
        ] {
            assert!(msg.contains(want), "want {want:?} in {msg}");
        }
        assert!(!msg.contains(&key), "never the whole key: {msg}");

        // The pre-flight refuses the set for its one X25519 key, whatever its
        // place, as a key of the home.
        let set = [pq_public(), key.clone()];
        assert!(matches!(
            check_write_recipients(&set),
            Err(TapectlError::X25519Recipient { home: true, .. })
        ));
        // A mistyped X25519 key is still refused as X25519, not as garbage.
        let mut typo = key.clone();
        typo.pop();
        typo.push(if key.ends_with('q') { 'p' } else { 'q' });
        assert!(matches!(
            parse_write_recipient(&typo, "k"),
            Err(TapectlError::X25519Recipient { .. })
        ));
    }

    /// Item 336, step 2b: the ceiling is derived, not typed, and is 41 at
    /// 64 KiB; one more recipient than it is refused by the pre-flight with a
    /// typed error naming the count and the limit, and the ceiling itself
    /// passes.
    #[test]
    fn the_pre_flight_refuses_more_recipients_than_the_header_ceiling_holds() {
        assert_eq!(crate::crypto::MAX_AGE_HEADER_BYTES, 65_536);
        assert_eq!(header_and_nonce_bytes(0), 70 + 190 + 16);
        assert_eq!(MAX_RECIPIENTS, 41, "(65,536 - 276) / 1,557, rounded down");

        let keys: Vec<String> = (0..=MAX_RECIPIENTS).map(|_| pq_public()).collect();
        check_write_recipients(&keys[..MAX_RECIPIENTS]).unwrap();
        let err = check_write_recipients(&keys).unwrap_err();
        assert!(
            matches!(
                err,
                TapectlError::TooManyRecipients {
                    count: 42,
                    limit: 41
                }
            ),
            "{err:?}"
        );
        let msg = err.to_string();
        for want in [
            "42 recipients",
            "the 41",
            "65536 bytes",
            "ADR-0012 item 336",
            "key rotate --tenant NAME",
        ] {
            assert!(msg.contains(want), "want {want:?} in {msg}");
        }
        // build_encryptor, the last door, refuses the same count.
        assert!(matches!(
            crate::staging::build_encryptor(&keys),
            Err(TapectlError::TooManyRecipients {
                count: 42,
                limit: 41
            })
        ));
    }

    /// Item 336, step 2b, with real headers, not arithmetic alone: a file
    /// sealed to [`MAX_RECIPIENTS`] post-quantum recipients, over many draws
    /// of age's grease, has a header and nonce within
    /// [`crate::crypto::MAX_AGE_HEADER_BYTES`], its non-grease part exactly
    /// [`AGE_HEADER_FIXED_BYTES`] plus [`PQ_STANZA_BYTES`] per recipient, its
    /// grease within [`AGE_GREASE_MAX_BYTES`]; and the first
    /// `MAX_AGE_HEADER_BYTES` of the file (what `catalog rebuild`'s attest
    /// reads) open with the last recipient's identity through
    /// `age::Decryptor::new_buffered`, as the attest opens them, on every
    /// draw (step 4: the unbuffered read took about 2 s an open here).
    #[test]
    fn a_header_to_the_most_recipients_fits_and_opens_within_what_the_attest_reads() {
        use std::io::{Read, Write};
        let ids: Vec<age::pq::Identity> = (0..MAX_RECIPIENTS)
            .map(|_| age::pq::Identity::generate())
            .collect();
        let keys: Vec<String> = ids.iter().map(|i| i.to_public().to_string()).collect();
        let limit = crate::crypto::MAX_AGE_HEADER_BYTES as usize;
        let payload = vec![0x5au8; 2 * limit];
        let mut largest = 0usize;
        for draw in 0..40 {
            let mut ct = Vec::new();
            let mut w = crate::staging::build_encryptor(&keys)
                .unwrap()
                .wrap_output(&mut ct)
                .unwrap();
            w.write_all(&payload).unwrap();
            w.finish().unwrap();

            let mac = ct.windows(5).position(|w| w == b"\n--- ").unwrap() + 1;
            let header_end = mac + ct[mac..].iter().position(|&b| b == b'\n').unwrap() + 1;
            let text = std::str::from_utf8(&ct[..header_end]).unwrap();
            let stanzas: Vec<&str> = text.split("\n-> ").skip(1).collect();
            assert_eq!(
                stanzas.len(),
                MAX_RECIPIENTS + 1,
                "draw {draw}: n and a grease"
            );
            let grease: Vec<&&str> = stanzas
                .iter()
                .filter(|s| s.split([' ', '\n']).next().unwrap().ends_with("-grease"))
                .collect();
            assert_eq!(grease.len(), 1, "draw {draw}: one grease");
            // "-> " and the stanza's text to the next "\n-> " or "\n---".
            let grease_bytes = 3 + grease[0].split("\n---").next().unwrap().len() + 1;
            assert!(
                grease_bytes as u64 <= AGE_GREASE_MAX_BYTES,
                "draw {draw}: grease {grease_bytes}"
            );
            assert_eq!(
                (header_end - grease_bytes) as u64,
                AGE_HEADER_FIXED_BYTES + PQ_STANZA_BYTES * MAX_RECIPIENTS as u64,
                "draw {draw}: the measured part"
            );
            let with_nonce = header_end + AGE_NONCE_BYTES as usize;
            assert!(
                with_nonce as u64 <= header_and_nonce_bytes(MAX_RECIPIENTS as u64)
                    && with_nonce <= limit,
                "draw {draw}: {with_nonce}"
            );
            largest = largest.max(with_nonce);

            // As the attest does: the header parsed and unwrapped from the
            // head alone (the payload's first chunk runs past it), by age's
            // buffered header read (step 4).
            let head = &ct[..limit];
            let last = ids.last().unwrap();
            age::Decryptor::new_buffered(std::io::Cursor::new(head))
                .unwrap()
                .decrypt(std::iter::once(last as &dyn age::Identity))
                .unwrap_or_else(|e| panic!("draw {draw}: the attest's read opens: {e}"));
            if draw == 0 {
                // And the whole file opens to the payload (control).
                let mut r = age::Decryptor::new_buffered(std::io::Cursor::new(&ct))
                    .unwrap()
                    .decrypt(std::iter::once(last as &dyn age::Identity))
                    .unwrap();
                let mut all = Vec::new();
                r.read_to_end(&mut all).unwrap();
                assert!(all == payload, "the payload round-trips");
            }
        }
        eprintln!(
            "{MAX_RECIPIENTS} recipients: largest header and nonce {largest} of {limit} \
             (bound {})",
            header_and_nonce_bytes(MAX_RECIPIENTS as u64)
        );
    }

    #[test]
    fn garbage_and_a_broken_post_quantum_key_are_not_age_recipients() {
        let pq = pq_public();
        let mut broken = pq.clone();
        broken.pop();
        broken.push(if pq.ends_with('q') { 'p' } else { 'q' });
        let secret = age::pq::Identity::generate()
            .to_string()
            .expose_secret()
            .to_string();
        for (what, key) in [
            ("one character changed", broken.as_str()),
            ("only the prefix", "age1"),
            ("too long for X25519", &*format!("age1{}", "q".repeat(65))),
            ("not a key", "not-an-age-key"),
            ("empty", ""),
            (
                "a plugin recipient",
                "age1yubikey1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq",
            ),
        ] {
            let err = parse_write_recipient(key, "the value given").unwrap_err();
            assert!(
                matches!(err, TapectlError::NotARecipient { .. }),
                "{what}: {err:?}"
            );
            let msg = err.to_string();
            assert!(msg.contains("is not an age recipient"), "{what}: {msg}");
            assert!(msg.contains(&shorten(key)), "{what}: shows the key: {msg}");
            if key.chars().count() > SHOWN_KEY_CHARS {
                assert!(!msg.contains(key), "{what}: never whole: {msg}");
            }
        }
        // A secret offered as a recipient: refused, and none of it shown.
        let err = parse_write_recipient(&secret, "the value given").unwrap_err();
        assert!(matches!(err, TapectlError::NotARecipient { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("secret key"), "{msg}");
        assert!(!msg.contains(&secret[..20]), "no part of a secret: {msg}");
        assert!(!format!("{err:?}").contains(&secret[..20]), "{err:?}");
    }

    #[test]
    fn shorten_keeps_short_text_and_cuts_long_text_with_an_ellipsis() {
        assert_eq!(shorten("age1"), "age1");
        let key = pq_public();
        let shown = shorten(&key);
        assert_eq!(shown.chars().count(), SHOWN_KEY_CHARS + 1);
        assert!(shown.starts_with("age1pq1") && shown.ends_with('…'));
        assert!(key.starts_with(shown.trim_end_matches('…')));
        let exactly: String = "q".repeat(SHOWN_KEY_CHARS);
        assert_eq!(shorten(&exactly), exactly);
    }
}
