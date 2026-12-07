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

/// Parse `key` as a recipient tapectl may write to: post-quantum only.
///
/// `what` names where the key came from, for the refusal ("the key in
/// FILE", "a key of this home"). Refused, each by its own
/// [`TapectlError`] variant: an X25519 recipient
/// ([`TapectlError::X25519Recipient`], item 337), and anything else that is
/// not a post-quantum recipient ([`TapectlError::NotARecipient`]). A refusal
/// shows the key [`shorten`]ed, never whole.
pub fn parse_write_recipient(key: &str, what: &str) -> Result<age::pq::Recipient> {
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

/// The pre-flight every command that encrypts runs over the recipient set it
/// is about to use (item 336, step 2b), before it reads a source or touches
/// a drive: each key must be one [`parse_write_recipient`] accepts, the very
/// parse `staging::build_encryptor` makes, so nothing it refuses is found
/// only at the first encryption, after hours of tar or a loaded cartridge.
pub fn check_write_recipients<S: AsRef<str>>(keys: &[S]) -> Result<()> {
    for key in keys {
        parse_write_recipient(key.as_ref(), "a recipient of this write")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;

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
    fn an_x25519_recipient_is_refused_by_name_with_the_fresh_start_and_shortened() {
        let key = x25519_public();
        assert!(
            looks_x25519(&key),
            "control: age's own X25519 key has the shape"
        );
        let err = parse_write_recipient(&key, "the key in fam.pub").unwrap_err();
        assert!(
            matches!(&err, TapectlError::X25519Recipient { shown, .. } if *shown == shorten(&key)),
            "{err:?}"
        );
        let msg = err.to_string();
        for want in [
            "the key in fam.pub",
            "X25519",
            "post-quantum (mlkem768x25519)",
            "made before 2.2.0",
            "fresh start",
            "ADR-0012 item 337",
            &shorten(&key),
        ] {
            assert!(msg.contains(want), "want {want:?} in {msg}");
        }
        assert!(!msg.contains(&key), "never the whole key: {msg}");

        // The pre-flight refuses the set for its one X25519 key, whatever its place.
        let set = [pq_public(), key.clone()];
        assert!(matches!(
            check_write_recipients(&set),
            Err(TapectlError::X25519Recipient { .. })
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
