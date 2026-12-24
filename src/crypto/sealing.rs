//! A slice's header as `stage create` proves it (ADR-0012, the reread at
//! staging): the file key age drew for the slice is noted as it is wrapped
//! ([`Noting`]), and the header read back must hold one stanza for each
//! recipient and give that very key to every key file of this host
//! ([`Opener`]).
//!
//! The payload is then opened with the noted key, so a host that keeps no
//! key file still proves every payload byte. What it cannot prove is that a
//! secret key it does not hold opens the header, the escrow key's always
//! (ADR-0005: its secret is on paper).
//!
//! No header byte changes: [`Noting`] passes its recipient's own stanzas and
//! labels on. The noted key is held in a `SecretBox`, wiped on drop, as long
//! as the slice's reread needs it.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;

use age::secrecy::{ExposeSecret, SecretBox};
use age::{DecryptError, EncryptError};
use age_core::format::{FileKey, Stanza, FILE_KEY_BYTES};

use super::identity::{AnyIdentity, IdentityKind};

/// The file key of one sealed file, copied out of age's own wrapper.
pub(crate) struct NotedKey(SecretBox<[u8; FILE_KEY_BYTES]>);

impl NotedKey {
    fn of(key: &FileKey) -> Self {
        NotedKey(SecretBox::init_with_mut(
            |noted: &mut [u8; FILE_KEY_BYTES]| noted.copy_from_slice(key.expose_secret()),
        ))
    }

    fn is(&self, key: &FileKey) -> bool {
        self.0.expose_secret() == key.expose_secret()
    }

    /// As age takes it, to check the header's MAC and open the payload.
    fn file_key(&self) -> FileKey {
        FileKey::init_with_mut(|k| k.copy_from_slice(self.0.expose_secret()))
    }
}

/// The key only by its being there: it is a secret.
impl fmt::Debug for NotedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NotedKey")
    }
}

/// A recipient that wraps as `inner` does and notes the file key it wrapped.
/// Its stanzas and labels are `inner`'s own, so the header is what it would
/// be without it.
pub(crate) struct Noting<'a> {
    inner: &'a dyn age::Recipient,
    key: RefCell<Option<NotedKey>>,
}

impl<'a> Noting<'a> {
    pub(crate) fn new(inner: &'a dyn age::Recipient) -> Self {
        Noting {
            inner,
            key: RefCell::new(None),
        }
    }

    /// The key noted, once an `Encryptor` has been made with this.
    pub(crate) fn into_key(self) -> Option<NotedKey> {
        self.key.into_inner()
    }
}

impl age::Recipient for Noting<'_> {
    fn wrap_file_key(
        &self,
        file_key: &FileKey,
    ) -> std::result::Result<(Vec<Stanza>, HashSet<String>), EncryptError> {
        *self.key.borrow_mut() = Some(NotedKey::of(file_key));
        self.inner.wrap_file_key(file_key)
    }
}

/// A key a slice is sealed to whose secret file is on this host.
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct HeldKey {
    pub(crate) alias: String,
    /// The file, as a refusal names it.
    pub(crate) file: String,
    pub(crate) public_key: String,
    pub(crate) identity: AnyIdentity,
}

/// What is wrong with a header that was read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeaderFault {
    /// Not one stanza for each recipient.
    Stanzas { found: usize, recipients: usize },
    /// The secret in `file`, `alias`'s own, does not open it.
    NotOpenedBy { alias: String, file: String },
}

/// The identity a slice is read back with: it judges the header, then gives
/// age the noted key, so that age checks the header's MAC and every payload
/// chunk with it.
pub(crate) struct Opener<'a> {
    key: &'a NotedKey,
    recipients: usize,
    held: &'a [HeldKey],
    fault: RefCell<Option<HeaderFault>>,
}

impl<'a> Opener<'a> {
    pub(crate) fn new(key: &'a NotedKey, recipients: usize, held: &'a [HeldKey]) -> Self {
        Opener {
            key,
            recipients,
            held,
            fault: RefCell::new(None),
        }
    }

    /// Why the header was refused, when this refused it.
    pub(crate) fn into_fault(self) -> Option<HeaderFault> {
        self.fault.into_inner()
    }

    fn judge(&self, stanzas: &[Stanza]) -> Option<HeaderFault> {
        // age adds a grease stanza to every header, so only the recipients'
        // own kind is counted. tapectl seals to no other (item 336).
        let tag = IdentityKind::MlKem768X25519.as_str();
        let found = stanzas.iter().filter(|s| s.tag == tag).count();
        if found != self.recipients {
            return Some(HeaderFault::Stanzas {
                found,
                recipients: self.recipients,
            });
        }
        self.held
            .iter()
            .find(|k| {
                !matches!(
                    age::Identity::unwrap_stanzas(&k.identity, stanzas),
                    Some(Ok(file_key)) if self.key.is(&file_key)
                )
            })
            .map(|k| HeaderFault::NotOpenedBy {
                alias: k.alias.clone(),
                file: k.file.clone(),
            })
    }
}

impl age::Identity for Opener<'_> {
    /// Never asked: age gives an identity the whole header
    /// (`unwrap_stanzas`), and one stanza cannot be judged alone.
    fn unwrap_stanza(&self, _: &Stanza) -> Option<std::result::Result<FileKey, DecryptError>> {
        None
    }

    fn unwrap_stanzas(
        &self,
        stanzas: &[Stanza],
    ) -> Option<std::result::Result<FileKey, DecryptError>> {
        Some(match self.judge(stanzas) {
            None => Ok(self.key.file_key()),
            Some(fault) => {
                *self.fault.borrow_mut() = Some(fault);
                Err(DecryptError::DecryptionFailed)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn held(alias: &str, id: &age::pq::Identity) -> HeldKey {
        HeldKey {
            alias: alias.into(),
            file: format!("keys/{alias}.age.key"),
            public_key: id.to_public().to_string(),
            identity: AnyIdentity::Pq(id.clone()),
        }
    }

    /// `plain` sealed to `to`, its first recipient noting the key.
    fn seal(plain: &[u8], to: &[age::pq::Recipient]) -> (Vec<u8>, NotedKey) {
        let noting = Noting::new(&to[0]);
        let encryptor = {
            let all = std::iter::once(&noting as &dyn age::Recipient)
                .chain(to[1..].iter().map(|r| r as &dyn age::Recipient));
            age::Encryptor::with_recipients(all).unwrap()
        };
        let mut out = Vec::new();
        let mut w = encryptor.wrap_output(&mut out).unwrap();
        w.write_all(plain).unwrap();
        w.finish().unwrap();
        (out, noting.into_key().expect("noted"))
    }

    fn open(cipher: &[u8], opener: &Opener<'_>) -> std::result::Result<Vec<u8>, DecryptError> {
        let mut out = Vec::new();
        age::Decryptor::new_buffered(cipher)?
            .decrypt(std::iter::once(opener as &dyn age::Identity))?
            .read_to_end(&mut out)?;
        Ok(out)
    }

    /// The header holds the recipients' own stanzas and no other: each
    /// secret opens the file as age reads it, with nothing of tapectl's in
    /// between, and the noted key opens it with no secret at all.
    #[test]
    fn a_file_sealed_with_a_noted_key_is_an_ordinary_age_file() {
        let ids: Vec<_> = (0..3).map(|_| age::pq::Identity::generate()).collect();
        let to: Vec<_> = ids.iter().map(|i| i.to_public()).collect();
        let (cipher, key) = seal(b"the cut", &to);
        for id in &ids {
            let mut out = Vec::new();
            age::Decryptor::new(&cipher[..])
                .unwrap()
                .decrypt(std::iter::once(id as &dyn age::Identity))
                .unwrap()
                .read_to_end(&mut out)
                .unwrap();
            assert_eq!(out, b"the cut");
        }
        let header = String::from_utf8_lossy(&cipher).into_owned();
        assert_eq!(header.matches("-> mlkem768x25519 ").count(), 3);

        let opener = Opener::new(&key, 3, &[]);
        assert_eq!(open(&cipher, &opener).unwrap(), b"the cut");
        assert_eq!(opener.into_fault(), None);
        let all: Vec<_> = ids.iter().map(|i| held("k", i)).collect();
        let opener = Opener::new(&key, 3, &all);
        assert_eq!(open(&cipher, &opener).unwrap(), b"the cut");
    }

    /// A recipient whose stanzas and labels are always the same, or that
    /// fails: what [`Noting`] passes on is then compared to the byte.
    struct Fixed {
        fails: bool,
    }

    impl age::Recipient for Fixed {
        fn wrap_file_key(
            &self,
            _: &FileKey,
        ) -> std::result::Result<(Vec<Stanza>, HashSet<String>), EncryptError> {
            if self.fails {
                return Err(EncryptError::Io(std::io::Error::other("the wrap failed")));
            }
            let stanza = |n: u8| Stanza {
                tag: format!("fixed-{n}"),
                args: vec!["one".into(), "two".into()],
                body: vec![n; 32],
            };
            Ok((
                vec![stanza(1), stanza(2)],
                HashSet::from(["postquantum".to_string(), "other".to_string()]),
            ))
        }
    }

    /// With the noting recipient and without it the stanzas and the labels
    /// are the same: to the byte for a recipient that wraps the same each
    /// time, and in kind, order and size for a post-quantum one, whose wrap
    /// is random.
    #[test]
    fn noting_changes_no_stanza_and_no_label() {
        use age::Recipient as _;
        let key = FileKey::init_with_mut(|k| k.fill(7));
        let fixed = Fixed { fails: false };
        let noting = Noting::new(&fixed);
        assert_eq!(
            noting.wrap_file_key(&key).unwrap(),
            fixed.wrap_file_key(&key).unwrap()
        );
        assert!(noting.into_key().expect("noted").is(&key));

        let to = age::pq::Identity::generate().to_public();
        let (with, with_labels) = Noting::new(&to).wrap_file_key(&key).unwrap();
        let (without, labels) = to.wrap_file_key(&key).unwrap();
        assert_eq!(with_labels, labels);
        assert!(
            !labels.is_empty(),
            "a post-quantum recipient states a label"
        );
        let shape = |stanzas: &[Stanza]| {
            stanzas
                .iter()
                .map(|s| {
                    (
                        s.tag.clone(),
                        s.args.iter().map(String::len).collect::<Vec<_>>(),
                        s.body.len(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(&with), shape(&without));
    }

    /// A failure of the wrapped recipient is the encryption's, as without
    /// the noting: no encryptor is made.
    #[test]
    fn a_wrap_that_fails_fails_the_encryption() {
        let failing = Fixed { fails: true };
        let noting = Noting::new(&failing);
        let with = age::Encryptor::with_recipients(std::iter::once(&noting as _));
        let without = age::Encryptor::with_recipients(std::iter::once(&failing as _));
        for made in [with, without] {
            let e = made.err().expect("no encryptor");
            assert!(e.to_string().contains("the wrap failed"), "{e}");
        }
    }

    #[test]
    fn a_stanza_too_many_or_too_few_is_refused() {
        let id = age::pq::Identity::generate();
        let (cipher, key) = seal(b"x", &[id.to_public(), id.to_public()]);
        for recipients in [1, 3] {
            let opener = Opener::new(&key, recipients, &[]);
            assert!(open(&cipher, &opener).is_err());
            assert_eq!(
                opener.into_fault(),
                Some(HeaderFault::Stanzas {
                    found: 2,
                    recipients
                })
            );
        }
    }

    /// One secret that does not open the header is refused by its name, the
    /// others opening it or not.
    #[test]
    fn a_secret_that_does_not_open_the_header_is_named() {
        let (a, b) = (age::pq::Identity::generate(), age::pq::Identity::generate());
        let (cipher, key) = seal(b"x", &[a.to_public()]);
        let keys = [held("mine", &a), held("other", &b)];
        let opener = Opener::new(&key, 1, &keys);
        assert!(open(&cipher, &opener).is_err());
        assert_eq!(
            opener.into_fault(),
            Some(HeaderFault::NotOpenedBy {
                alias: "other".into(),
                file: "keys/other.age.key".into()
            })
        );
    }

    /// A header that gives a secret ANOTHER file key than the one the
    /// payload was sealed with is refused: the wrap was wrong, whatever the
    /// secret says of itself.
    #[test]
    fn a_header_that_gives_another_file_key_is_refused() {
        let id = age::pq::Identity::generate();
        let (cipher, _) = seal(b"x", &[id.to_public()]);
        let (_, other) = seal(b"y", &[id.to_public()]);
        let keys = [held("mine", &id)];
        let opener = Opener::new(&other, 1, &keys);
        assert!(open(&cipher, &opener).is_err());
        assert!(matches!(
            opener.into_fault(),
            Some(HeaderFault::NotOpenedBy { .. })
        ));
        // With no secret on the host, the header's MAC refuses the key.
        let opener = Opener::new(&other, 1, &[]);
        assert!(open(&cipher, &opener).is_err());
        assert_eq!(opener.into_fault(), None);
    }
}
