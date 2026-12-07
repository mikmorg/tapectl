//! One age identity of either kind tapectl reads (ADR-0012 item 336, step
//! 2a): the post-quantum hybrid `mlkem768x25519` (`AGE-SECRET-KEY-PQ-1…`,
//! `age::pq`) and the classic `X25519` (`AGE-SECRET-KEY-1…`).
//!
//! Every path that loads, holds or passes an identity for decryption takes
//! an [`AnyIdentity`], so a post-quantum key opens what was sealed to it
//! wherever an X25519 key does. What tapectl WRITES is not decided here.
//!
//! An identity is a secret: the type has no `Display`, its `Debug` names the
//! kind only, and a parse error never repeats the text it was given.

use std::fmt;
use std::str::FromStr;

use age_core::format::{FileKey, Stanza};

/// The start of a post-quantum identity's encoding (`age::pq`).
pub const PQ_IDENTITY_PREFIX: &str = "AGE-SECRET-KEY-PQ-1";
/// The start of an X25519 identity's encoding.
pub const X25519_IDENTITY_PREFIX: &str = "AGE-SECRET-KEY-1";

/// An age identity tapectl can decrypt with: post-quantum or X25519.
#[derive(Clone)]
pub enum AnyIdentity {
    /// The hybrid post-quantum `mlkem768x25519` identity.
    Pq(age::pq::Identity),
    /// The classic X25519 identity.
    X25519(age::x25519::Identity),
}

/// Which kind an [`AnyIdentity`] is, named by its stanza's tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityKind {
    /// `mlkem768x25519`, post-quantum.
    MlKem768X25519,
    /// `X25519`, classic.
    X25519,
}

impl IdentityKind {
    /// The recipient stanza's tag: `"mlkem768x25519"` or `"X25519"`.
    pub fn as_str(self) -> &'static str {
        match self {
            IdentityKind::MlKem768X25519 => "mlkem768x25519",
            IdentityKind::X25519 => "X25519",
        }
    }
}

impl fmt::Display for IdentityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a text is not an [`AnyIdentity`]. Never holds the text itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseIdentityError {
    /// The text starts as an identity of `kind` and age refused it; `reason`
    /// is age's own (a fixed phrase, never the text).
    Invalid {
        kind: IdentityKind,
        reason: &'static str,
    },
    /// The text starts as neither kind.
    UnknownKind,
}

impl fmt::Display for ParseIdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // age's own words, as a parse of that kind alone has always said.
            ParseIdentityError::Invalid { reason, .. } => f.write_str(reason),
            ParseIdentityError::UnknownKind => write!(
                f,
                "not an age identity: an identity is {PQ_IDENTITY_PREFIX}… (post-quantum, \
                 mlkem768x25519) or {X25519_IDENTITY_PREFIX}… (X25519)"
            ),
        }
    }
}

impl std::error::Error for ParseIdentityError {}

impl FromStr for AnyIdentity {
    type Err = ParseIdentityError;

    /// Parse by the encoding's prefix, `AGE-SECRET-KEY-PQ-1` before
    /// `AGE-SECRET-KEY-1`, case-sensitively as age writes them.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.starts_with(PQ_IDENTITY_PREFIX) {
            s.parse::<age::pq::Identity>()
                .map(AnyIdentity::Pq)
                .map_err(|reason| ParseIdentityError::Invalid {
                    kind: IdentityKind::MlKem768X25519,
                    reason,
                })
        } else if s.starts_with(X25519_IDENTITY_PREFIX) {
            s.parse::<age::x25519::Identity>()
                .map(AnyIdentity::X25519)
                .map_err(|reason| ParseIdentityError::Invalid {
                    kind: IdentityKind::X25519,
                    reason,
                })
        } else {
            Err(ParseIdentityError::UnknownKind)
        }
    }
}

impl From<age::pq::Identity> for AnyIdentity {
    fn from(id: age::pq::Identity) -> Self {
        AnyIdentity::Pq(id)
    }
}

impl From<age::x25519::Identity> for AnyIdentity {
    fn from(id: age::x25519::Identity) -> Self {
        AnyIdentity::X25519(id)
    }
}

impl AnyIdentity {
    /// Which kind this is.
    pub fn kind(&self) -> IdentityKind {
        match self {
            AnyIdentity::Pq(_) => IdentityKind::MlKem768X25519,
            AnyIdentity::X25519(_) => IdentityKind::X25519,
        }
    }

    /// The recipient's text: `age1pq1…` for a post-quantum identity, `age1…`
    /// for an X25519 one.
    pub fn to_public(&self) -> String {
        match self {
            AnyIdentity::Pq(id) => id.to_public().to_string(),
            #[allow(deprecated)] // reading X25519 stays (item 336)
            AnyIdentity::X25519(id) => id.to_public().to_string(),
        }
    }
}

/// The kind only: an identity is a secret.
impl fmt::Debug for AnyIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AnyIdentity").field(&self.kind()).finish()
    }
}

impl age::Identity for AnyIdentity {
    fn unwrap_stanza(
        &self,
        stanza: &Stanza,
    ) -> Option<std::result::Result<FileKey, age::DecryptError>> {
        match self {
            AnyIdentity::Pq(id) => id.unwrap_stanza(stanza),
            AnyIdentity::X25519(id) => id.unwrap_stanza(stanza),
        }
    }

    fn unwrap_stanzas(
        &self,
        stanzas: &[Stanza],
    ) -> Option<std::result::Result<FileKey, age::DecryptError>> {
        match self {
            AnyIdentity::Pq(id) => id.unwrap_stanzas(stanzas),
            AnyIdentity::X25519(id) => id.unwrap_stanzas(stanzas),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;
    use std::io::{Read, Write};

    fn pq() -> (AnyIdentity, String) {
        let id = age::pq::Identity::generate();
        let secret = id.to_string().expose_secret().to_string();
        (secret.parse().unwrap(), secret)
    }

    fn x25519() -> (AnyIdentity, String) {
        #[allow(deprecated)] // a throwaway X25519 key, to read with
        let id = age::x25519::Identity::generate();
        let secret = id.to_string().expose_secret().to_string();
        (secret.parse().unwrap(), secret)
    }

    fn encrypt_to(recipient: &dyn age::Recipient, plain: &[u8]) -> Vec<u8> {
        let e = age::Encryptor::with_recipients(std::iter::once(recipient)).unwrap();
        let mut out = Vec::new();
        let mut w = e.wrap_output(&mut out).unwrap();
        w.write_all(plain).unwrap();
        w.finish().unwrap();
        out
    }

    fn decrypt(id: &AnyIdentity, cipher: &[u8]) -> std::result::Result<Vec<u8>, age::DecryptError> {
        let mut r =
            age::Decryptor::new(cipher)?.decrypt(std::iter::once(id as &dyn age::Identity))?;
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        Ok(out)
    }

    #[test]
    fn both_kinds_parse_by_their_prefix_and_say_which_they_are() {
        let (p, p_secret) = pq();
        assert!(
            p_secret.starts_with(PQ_IDENTITY_PREFIX),
            "age writes PQ upper case"
        );
        assert_eq!(p.kind(), IdentityKind::MlKem768X25519);
        assert_eq!(p.kind().as_str(), "mlkem768x25519");
        assert!(p.to_public().starts_with("age1pq1"), "{}", p.to_public());

        let (x, x_secret) = x25519();
        assert!(x_secret.starts_with(X25519_IDENTITY_PREFIX));
        assert_eq!(x.kind(), IdentityKind::X25519);
        assert_eq!(x.kind().to_string(), "X25519");
        assert!(x.to_public().starts_with("age1"));
        assert!(!x.to_public().starts_with("age1pq1"));

        // A clone is the same identity.
        assert_eq!(p.clone().to_public(), p.to_public());
        assert_eq!(x.clone().to_public(), x.to_public());
    }

    #[test]
    fn a_pq_identity_public_key_round_trips_through_age_pq_recipient() {
        let (p, _) = pq();
        let public = p.to_public();
        let recipient: age::pq::Recipient = public.parse().unwrap();
        assert_eq!(recipient.to_string(), public);
        // And the X25519 one through age's X25519 recipient.
        let (x, _) = x25519();
        #[allow(deprecated)]
        let recipient: age::x25519::Recipient = x.to_public().parse().unwrap();
        assert_eq!(recipient.to_string(), x.to_public());
    }

    #[test]
    fn the_wrong_case_and_garbage_are_refused_without_the_secret() {
        let (_, p_secret) = pq();
        let (_, x_secret) = x25519();
        let lower_pq = p_secret.to_lowercase();
        let lower_x = x_secret.to_lowercase();
        // One character of the checksum changed in each kind.
        let flip = |s: &str| {
            let mut b = s.as_bytes().to_vec();
            let n = b.len();
            b[n - 1] = if b[n - 1] == b'Q' { b'P' } else { b'Q' };
            String::from_utf8(b).unwrap()
        };
        let bad_pq = flip(&p_secret);
        let bad_x = flip(&x_secret);
        let public = pq().0.to_public();
        let cases: Vec<(&str, &str)> = vec![
            (&lower_pq, "not an age identity"),
            (&lower_x, "not an age identity"),
            (&bad_pq, ""),
            (&bad_x, ""),
            ("", "not an age identity"),
            ("hello", "not an age identity"),
            ("AGE-SECRET-KEY-1NOTREALLYAKEY", ""),
            ("AGE-SECRET-KEY-PQ-1NOTREALLYAKEY", ""),
            (&public, "not an age identity"),
        ];
        for (input, want) in cases {
            let err = input
                .parse::<AnyIdentity>()
                .err()
                .unwrap_or_else(|| panic!("input {} chars parsed", input.len()));
            let msg = err.to_string();
            assert!(msg.contains(want), "want {want:?} in {msg:?}");
            for secret in [&p_secret, &x_secret, &lower_pq, &lower_x] {
                assert!(
                    !msg.contains(secret.as_str()),
                    "the secret is echoed: {msg}"
                );
            }
            assert!(!format!("{err:?}").contains("AGE-SECRET-KEY-"), "{err:?}");
        }
        let unknown = "hello".parse::<AnyIdentity>().err().unwrap().to_string();
        assert!(
            unknown.contains(PQ_IDENTITY_PREFIX) && unknown.contains(X25519_IDENTITY_PREFIX),
            "names both accepted forms: {unknown}"
        );
        // The prefix decides the kind age is asked to parse.
        assert!(matches!(
            bad_pq.parse::<AnyIdentity>(),
            Err(ParseIdentityError::Invalid {
                kind: IdentityKind::MlKem768X25519,
                ..
            })
        ));
        assert!(matches!(
            bad_x.parse::<AnyIdentity>(),
            Err(ParseIdentityError::Invalid {
                kind: IdentityKind::X25519,
                ..
            })
        ));
    }

    #[test]
    fn debug_names_the_kind_and_never_the_secret() {
        for (id, secret) in [pq(), x25519()] {
            let shown = format!("{id:?}");
            assert!(!shown.contains(&secret), "{shown}");
            assert!(!shown.contains("AGE-SECRET-KEY"), "{shown}");
            assert!(shown.contains(&format!("{:?}", id.kind())), "{shown}");
        }
    }

    #[test]
    fn each_kind_opens_only_what_was_sealed_to_its_own_recipient() {
        let plain = b"sealed to one key".to_vec();
        let (p, _) = pq();
        let (p_other, _) = pq();
        let (x, _) = x25519();
        let p_recipient: age::pq::Recipient = p.to_public().parse().unwrap();
        #[allow(deprecated)]
        let x_recipient: age::x25519::Recipient = x.to_public().parse().unwrap();

        let to_pq = encrypt_to(&p_recipient, &plain);
        assert_eq!(decrypt(&p, &to_pq).unwrap(), plain, "PQ opens PQ");
        assert!(matches!(
            decrypt(&x, &to_pq),
            Err(age::DecryptError::NoMatchingKeys)
        ));
        assert!(matches!(
            decrypt(&p_other, &to_pq),
            Err(age::DecryptError::NoMatchingKeys)
        ));

        let to_x = encrypt_to(&x_recipient, &plain);
        assert_eq!(decrypt(&x, &to_x).unwrap(), plain, "X25519 opens X25519");
        assert!(matches!(
            decrypt(&p, &to_x),
            Err(age::DecryptError::NoMatchingKeys)
        ));

        // A list holding both kinds opens either file, in either order.
        for ids in [vec![x.clone(), p.clone()], vec![p.clone(), x.clone()]] {
            for cipher in [&to_pq, &to_x] {
                let mut r = age::Decryptor::new(&cipher[..])
                    .unwrap()
                    .decrypt(ids.iter().map(|i| i as &dyn age::Identity))
                    .unwrap();
                let mut out = Vec::new();
                r.read_to_end(&mut out).unwrap();
                assert_eq!(out, plain);
            }
        }
    }
}
