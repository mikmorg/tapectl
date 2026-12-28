use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use age::secrecy::ExposeSecret;
use rusqlite::Connection;

use crate::crypto::identity::{AnyIdentity, IdentityKind, ParseIdentityError};
use crate::error::{Result, TapectlError};

/// Generated keypair with public key, secret key string, and fingerprint.
pub struct GeneratedKeypair {
    pub public_key: String,
    pub secret_key: String,
    /// Fingerprint: the full public key string (age1pq1...) serves as the
    /// fingerprint. Shown shortened (`crypto::recipient::shorten`), never whole.
    pub fingerprint: String,
}

/// Generate a post-quantum age keypair (`mlkem768x25519`, ADR-0012 item
/// 336): the secret is `AGE-SECRET-KEY-PQ-1…`, the public key `age1pq1…`
/// (1959 characters). Every key tapectl mints comes from here: tenant,
/// operator and escrow alike.
pub fn generate_keypair() -> GeneratedKeypair {
    let secret = age::pq::Identity::generate();
    let public = secret.to_public();
    let public_str = public.to_string();
    let secret_str = secret.to_string().expose_secret().to_string();

    GeneratedKeypair {
        fingerprint: public_str.clone(),
        public_key: public_str,
        secret_key: secret_str,
    }
}

/// Save a public key to a file.
pub fn save_public_key(path: &Path, public_key: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{public_key}\n"))?;
    Ok(())
}

/// `save_public_key` that refuses an existing file (`O_EXCL`): the file is this
/// call's own or the call fails and writes nothing.
fn save_public_key_new(path: &Path, public_key: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(format!("{public_key}\n").as_bytes())
}

/// `save_secret_key` that refuses an existing file (`O_EXCL`).
fn save_secret_key_new(path: &Path, secret_key: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(format!("{secret_key}\n").as_bytes())?;
    crate::staging::make_durable(&file, path).map_err(|e| std::io::Error::other(e.to_string()))
}

/// Save a secret key to a file with restrictive permissions, replacing any
/// file there, synced with its directory entry before it returns. Test-only:
/// every production mint goes through `save_secret_key_new` (which refuses an
/// existing file, A-6, #613) or [`save_adopted_keypair`]; this overwriting
/// form is what the tests use to lay down a key file.
#[cfg(test)]
pub(crate) fn save_secret_key(path: &Path, secret_key: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(format!("{secret_key}\n").as_bytes())?;
    crate::staging::make_durable(&file, path)
}

const SECRET_KEY_PREFIX: &str = "AGE-SECRET-KEY-";

/// Whether `text` begins as an age secret key does, in either case.
fn begins_a_secret_key(text: &str) -> bool {
    text.get(..SECRET_KEY_PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(SECRET_KEY_PREFIX))
}

/// What a secret key given on a command line has become, whatever refuses it.
const SEEN: &str = "Treat that key as seen: it is in this shell's history, it was in the \
     process list, and sudo logs it where sudo ran this";

/// Refuse a key file's path that is itself a secret key (`--key
/// AGE-SECRET-KEY-…`, or `--key "$(cat FILE)"`, comments and all), before
/// anything reads or repeats it: every refusal that names the path would put
/// the secret on the screen, in `--json` and in the session log.
fn refuse_a_secret_as_a_path(path: &Path) -> Result<()> {
    let given = path.to_string_lossy();
    if !given.lines().any(|l| begins_a_secret_key(l.trim_start())) {
        return Ok(());
    }
    Err(TapectlError::Encryption(format!(
        "that is a secret key itself, where the path of the file that holds it belongs; it was \
         not read and is not shown. {SEEN}. Put the key alone on a line of a file that only you \
         can read, and give that file"
    )))
}

/// `text` with every secret key in it cut to its prefix: for a session log
/// that a tapectl before 2.5.0 let one into, which `status` reads aloud.
pub fn without_secret_keys(text: &str) -> std::borrow::Cow<'_, str> {
    let upper = text.to_ascii_uppercase();
    if !upper.contains(SECRET_KEY_PREFIX) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(at) = upper[from..].find(SECRET_KEY_PREFIX) {
        let key = from + at;
        let rest = key + SECRET_KEY_PREFIX.len();
        let end = text[rest..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .map_or(text.len(), |n| rest + n);
        out.push_str(&text[from..rest]);
        // A message may name the prefix (`AGE-SECRET-KEY-PQ-1…`), which is no
        // key: a key has 58 characters after it.
        out.push_str(match end - rest {
            0..16 => &text[rest..end],
            _ => "(not shown)",
        });
        from = end;
    }
    out.push_str(&text[from..]);
    out.into()
}

/// Resolve a public key argument that may be either a literal `age1...`
/// string or a path to a file containing one. `key import --escrow <pubkey>`
/// accepts both: an operator retyping a printed key has no file to point at,
/// while the common case (a `.pub` file from another tool) should still
/// work. Falls back to `read_public_key`'s file-based path and its
/// validation (and its error) when the value doesn't look like a literal key.
pub fn read_or_parse_public_key(value: &str) -> Result<String> {
    let trimmed = value.trim();
    if begins_a_secret_key(trimmed) {
        // Never echo it: it is a secret.
        return Err(TapectlError::Encryption(format!(
            "that is a secret key, not a public key (a recipient starts age1pq1); its \
             public half is what `age-keygen -y` writes from it. {SEEN}"
        )));
    }
    if trimmed.starts_with("age1") {
        return parse_recipient(trimmed, "the value given");
    }
    let key = read_public_key(Path::new(value))?;
    parse_recipient(&key, &format!("the key in {value}"))
}

/// Parse `key` as a recipient tapectl writes to (#533): the prefix alone
/// accepts a mistyped key, which ADR-0005 then makes permanent as the escrow
/// row. Post-quantum only (ADR-0012 items 336 and 337): an X25519 key is
/// refused by name, by the parse every encryption makes.
fn parse_recipient(key: &str, what: &str) -> Result<String> {
    crate::crypto::recipient::parse_write_recipient(key, what)?;
    Ok(key.to_string())
}

/// Read a public key from a file.
pub fn read_public_key(path: &Path) -> Result<String> {
    refuse_a_secret_as_a_path(path)?;
    let content = fs::read_to_string(path)?;
    // UX-10 (ADR-0012 item 339): a secret key file (as `age-keygen` writes
    // one: comments, then the AGE-SECRET-KEY- line) is named as one, with
    // the command that writes its public half. Never echoed.
    if secret_key_line(&content).is_some() || content.trim().starts_with("AGE-SECRET-KEY-") {
        return Err(TapectlError::Encryption(format!(
            "{p} is a secret key (it holds a line starting AGE-SECRET-KEY-), not a public \
             key: import its public half, which `age-keygen -y {p} > {p}.pub` writes (age 1.3 \
             or later), and give {p}.pub",
            p = path.display()
        )));
    }
    let key = content.trim().to_string();
    if !key.starts_with("age1") {
        return Err(TapectlError::Encryption(format!(
            "invalid public key in {}: does not start with age1",
            path.display()
        )));
    }
    Ok(key)
}

/// Read a secret key from a file.
pub fn read_secret_key(path: &Path) -> Result<String> {
    let content = fs::read_to_string(path)?;
    secret_key_line(&content).ok_or_else(|| {
        TapectlError::Encryption(format!("no secret key found in {}", path.display()))
    })
}

/// The secret key line [`read_secret_key`] takes from a key file's text:
/// the first line starting with `AGE-SECRET-KEY-`, trimmed. The one rule
/// every reader of `keys/` uses, so adoption (#424) can check that the file
/// it stores is read back as the identity it validated.
fn secret_key_line(content: &str) -> Option<String> {
    content
        .lines()
        .find(|l| l.starts_with("AGE-SECRET-KEY-"))
        .map(|l| l.trim().to_string())
}

/// The most an identity file offered for adoption, or given with `--key`,
/// may hold. One age identity with age-keygen's comment lines is about 200
/// bytes; anything near this is not an identity file.
const ADOPT_MAX_BYTES: usize = 64 * 1024;

/// An existing post-quantum age identity file, validated for adoption as a
/// tenant's key (issue #424, ADR-0012 2026-10-12 item 42; post-quantum only
/// since item 337).
///
/// Holds the file's bytes exactly as read, so the copy stored under `keys/`
/// is byte-identical to what the key holder kept, and the public key derived
/// from its one identity. `Debug` never shows the bytes.
pub struct AdoptableIdentity {
    bytes: Vec<u8>,
    /// The `age1…` public key of the file's one identity.
    pub public_key: String,
}

impl std::fmt::Debug for AdoptableIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Shortened (item 336): a post-quantum public key is 1959 characters.
        f.debug_struct("AdoptableIdentity")
            .field(
                "public_key",
                &crate::crypto::recipient::shorten(&self.public_key),
            )
            .finish_non_exhaustive()
    }
}

impl AdoptableIdentity {
    /// The identity file's bytes, exactly as read.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Read and validate an identity file offered for adoption (#424).
///
/// Refuses, naming the reason, anything but a single native post-quantum
/// age identity (`AGE-SECRET-KEY-PQ-1…`): no identity, more than one, an
/// X25519 identity (ADR-0012 items 336 and 337), a malformed
/// identity line, a plugin identity, a public key, an age-encrypted
/// (passphrase protected) file, or any other non-comment line. Blank lines
/// and `#` comments (what `age-keygen -o` writes around the key) are allowed
/// and kept.
pub fn read_adoptable_identity(path: &Path) -> Result<AdoptableIdentity> {
    refuse_a_secret_as_a_path(path)?;
    let refuse = |why: String| {
        TapectlError::Encryption(format!(
            "{} is not a single post-quantum age identity: {why}",
            path.display()
        ))
    };
    let meta = fs::metadata(path)
        .map_err(|e| TapectlError::Encryption(format!("cannot read {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(refuse("it is not a regular file".into()));
    }
    if meta.len() > ADOPT_MAX_BYTES as u64 {
        return Err(refuse(format!(
            "it is {} bytes, far more than an identity file holds",
            meta.len()
        )));
    }
    let bytes = fs::read(path)
        .map_err(|e| TapectlError::Encryption(format!("cannot read {}: {e}", path.display())))?;
    parse_adoptable_identity(bytes).map_err(refuse)
}

/// Why an identity file is not one: the line-level findings the adoption
/// reader and the `--key` reader share, each rendering them for its own
/// purpose.
#[derive(Debug, PartialEq, Eq)]
enum IdentityFault {
    /// An age-encrypted file (a passphrase-protected identity).
    Encrypted,
    NotText,
    /// A plugin identity, on this 1-based line.
    Plugin(usize),
    /// A public key, on this line.
    PublicKey(usize),
    /// Neither a comment nor an identity, on this line.
    NotAnIdentityLine(usize),
    /// An `AGE-SECRET-KEY-` line that does not parse, on this line, and the
    /// kind its prefix names (`None`: neither kind's prefix).
    Invalid(usize, Option<IdentityKind>),
    /// A valid identity of a kind this reader refuses, on this line.
    Refused(usize, IdentityKind),
}

/// Which kinds of identity a scan of an identity file accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Accept {
    /// Post-quantum and X25519 alike: what every reader for decryption takes.
    AnyKind,
    /// Post-quantum alone: adoption makes a key that will be written to, and
    /// 2.2.0 writes only post-quantum (ADR-0012 items 336 and 337).
    PqOnly,
}

/// Every native identity in `bytes` of a kind `accept` takes, in file order.
/// Blank lines and `#` comments (what `age-keygen -o` writes around the key)
/// are skipped; anything else that is not an identity, an identity of a kind
/// `accept` refuses included, is a fault. Holding no identity is not one: the
/// caller decides what an empty file means.
fn scan_identity_lines(
    bytes: &[u8],
    accept: Accept,
) -> std::result::Result<Vec<AnyIdentity>, IdentityFault> {
    if bytes.starts_with(b"age-encryption.org/") {
        return Err(IdentityFault::Encrypted);
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(IdentityFault::NotText);
    };
    let mut identities: Vec<AnyIdentity> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let n = i + 1;
        let line = raw.trim_end();
        let lead = line.trim_start();
        if lead.is_empty() || lead.starts_with('#') {
            continue;
        }
        if lead.starts_with("-----BEGIN AGE ENCRYPTED FILE-----") {
            return Err(IdentityFault::Encrypted);
        }
        if lead.starts_with("AGE-PLUGIN-") {
            return Err(IdentityFault::Plugin(n));
        }
        if lead.starts_with("age1") {
            return Err(IdentityFault::PublicKey(n));
        }
        if !line.starts_with("AGE-SECRET-KEY-") {
            return Err(IdentityFault::NotAnIdentityLine(n));
        }
        match line.parse::<AnyIdentity>() {
            Ok(id) if accept == Accept::AnyKind || id.kind() == IdentityKind::MlKem768X25519 => {
                identities.push(id)
            }
            Ok(id) => return Err(IdentityFault::Refused(n, id.kind())),
            // A malformed X25519 line is still X25519 to a reader that
            // refuses the kind: it is refused for its kind, not its typo.
            Err(ParseIdentityError::Invalid {
                kind: IdentityKind::X25519,
                ..
            }) if accept == Accept::PqOnly => {
                return Err(IdentityFault::Refused(n, IdentityKind::X25519))
            }
            Err(ParseIdentityError::Invalid { kind, .. }) => {
                return Err(IdentityFault::Invalid(n, Some(kind)))
            }
            Err(ParseIdentityError::UnknownKind) => return Err(IdentityFault::Invalid(n, None)),
        }
    }
    Ok(identities)
}

/// The pure half of [`read_adoptable_identity`]: `Err` is the reason.
fn parse_adoptable_identity(bytes: Vec<u8>) -> std::result::Result<AdoptableIdentity, String> {
    const ENCRYPTED: &str = "it is an age-encrypted file (a passphrase-protected identity?) — \
                             decrypt it with `age -d` first and adopt the plain identity file";
    let mut identities =
        scan_identity_lines(&bytes, Accept::PqOnly).map_err(|fault| match fault {
            IdentityFault::Encrypted => ENCRYPTED.to_string(),
            IdentityFault::NotText => "it is not a text file".to_string(),
            IdentityFault::Plugin(n) => format!(
                "line {n} is a plugin identity — tapectl adopts only native post-quantum \
                 identities (AGE-SECRET-KEY-PQ-1…)"
            ),
            IdentityFault::PublicKey(n) => format!(
                "line {n} is a public key — adoption needs the SECRET identity file \
                 (AGE-SECRET-KEY-PQ-1…); `tapectl key import` registers a public key"
            ),
            IdentityFault::NotAnIdentityLine(n) => {
                format!(
                    "line {n} is neither a comment nor an age identity at the start of its line"
                )
            }
            IdentityFault::Refused(n, kind) => format!(
                "line {n} is an {kind} identity (AGE-SECRET-KEY-1…): tapectl 2.2.0 adopts \
                 only post-quantum (mlkem768x25519) identities, AGE-SECRET-KEY-PQ-1…, since \
                 everything it writes is sealed to post-quantum keys; adopt a post-quantum \
                 identity in its place (`age-keygen -pq`, age 1.3 or later, makes one) \
                 (ADR-0012 items 336 and 337)"
            ),
            IdentityFault::Invalid(n, kind) => invalid_identity_line(n, kind),
        })?;
    let identity = match identities.len() {
        0 => return Err("it holds no age identity".into()),
        1 => identities.pop().expect("one"),
        k => {
            return Err(format!(
                "it holds {k} identities — adopt exactly one, from a file of its own"
            ))
        }
    };
    // What every reader of `keys/` will take from the stored copy must be
    // this very identity, or the adopted file would load as something else.
    let text = std::str::from_utf8(&bytes).expect("the scan accepted it as text");
    let read_back = secret_key_line(text)
        .and_then(|s| s.parse::<AnyIdentity>().ok())
        .map(|id| id.to_public());
    let public_key = identity.to_public();
    if read_back.as_deref() != Some(public_key.as_str()) {
        return Err("its identity line would not be read back as written".into());
    }
    Ok(AdoptableIdentity { bytes, public_key })
}

/// Why line `n`, an `AGE-SECRET-KEY-` line, is not a valid identity: named
/// for the kind its prefix claims, both kinds named when it claims neither
/// (PQ first). Never repeats the line.
fn invalid_identity_line(n: usize, kind: Option<IdentityKind>) -> String {
    match kind {
        Some(IdentityKind::MlKem768X25519) => format!(
            "line {n} is not a valid age post-quantum identity: it starts \
             AGE-SECRET-KEY-PQ-1 and does not parse as one (a damaged or mistyped key?)"
        ),
        Some(IdentityKind::X25519) => format!(
            "line {n} is not a valid age X25519 identity: it starts AGE-SECRET-KEY-1 and \
             does not parse as one (a damaged or mistyped key?)"
        ),
        None => format!(
            "line {n} is not a valid age identity: neither post-quantum \
             (AGE-SECRET-KEY-PQ-1…) nor X25519 (AGE-SECRET-KEY-1…)"
        ),
    }
}

/// An age identity file given to one command with `--key FILE` (ADR-0012
/// 2026-10-19 item 107): read, parsed, and held for that command's
/// decryption only.
///
/// It is never copied into the home's `keys/`, never registered as a key
/// of any tenant, and never the operator's or the escrow's identity
/// (ADR-0005: no command replaces a registered escrow identity), so an
/// heir holding only the escrow secret can read a tape without any of
/// that. `Debug` shows the path and the count, never a secret.
#[derive(Clone)]
pub struct KeyFile {
    path: std::path::PathBuf,
    identities: Vec<AnyIdentity>,
}

impl std::fmt::Debug for KeyFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyFile")
            .field("path", &self.path)
            .field("identities", &self.identities.len())
            .finish()
    }
}

impl KeyFile {
    /// Read and parse the identity file at `path`: one or more native
    /// identities, post-quantum (`AGE-SECRET-KEY-PQ-1…`) or X25519
    /// (`AGE-SECRET-KEY-1…`), with blank lines and `#` comments allowed, as
    /// `age-keygen -o` writes them.
    ///
    /// Refused, naming the file and why: one that cannot be read, is too
    /// large to be an identity file, is age-encrypted, holds a plugin
    /// identity or a public key, has any other non-comment line, or holds
    /// no identity at all. A refusal never echoes a line of the file.
    pub fn read(path: &Path) -> Result<KeyFile> {
        refuse_a_secret_as_a_path(path)?;
        let refuse = |why: String| {
            TapectlError::Encryption(format!(
                "--key {} is not an age identity file (post-quantum or X25519): {why}",
                path.display()
            ))
        };
        let unreadable = |e: std::io::Error| {
            TapectlError::Encryption(format!("--key: cannot read {}: {e}", path.display()))
        };
        let mut bytes = Vec::new();
        {
            use std::io::Read;
            fs::File::open(path)
                .map_err(unreadable)?
                .take(ADOPT_MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(unreadable)?;
        }
        if bytes.len() > ADOPT_MAX_BYTES {
            return Err(refuse(
                "it is far more than an identity file holds".to_string(),
            ));
        }
        let identities = scan_identity_lines(&bytes, Accept::AnyKind).map_err(|fault| {
            refuse(match fault {
                IdentityFault::Encrypted => "it is an age-encrypted file (a passphrase-protected \
                     identity?) — decrypt it with `age -d` first and give the plain identity file"
                    .to_string(),
                IdentityFault::NotText => "it is not a text file".to_string(),
                IdentityFault::Plugin(n) => format!(
                    "line {n} is a plugin identity — tapectl reads only native identities, \
                     post-quantum (AGE-SECRET-KEY-PQ-1…) or X25519 (AGE-SECRET-KEY-1…)"
                ),
                IdentityFault::PublicKey(n) => format!(
                    "line {n} is a public key — --key needs the SECRET identity file \
                     (AGE-SECRET-KEY-PQ-1… or AGE-SECRET-KEY-1…)"
                ),
                IdentityFault::NotAnIdentityLine(n) => format!(
                    "line {n} is neither a comment nor an age identity at the start of its line"
                ),
                IdentityFault::Invalid(n, kind) => invalid_identity_line(n, kind),
                // `--key` reads with every kind (`Accept::AnyKind`).
                IdentityFault::Refused(n, kind) => {
                    format!("line {n} is an {kind} identity, a kind this reader refuses")
                }
            })
        })?;
        if identities.is_empty() {
            return Err(refuse("it holds no age identity".to_string()));
        }
        Ok(KeyFile {
            path: path.to_path_buf(),
            identities,
        })
    }

    /// Read every file named, in order, stopping at the first refusal. The
    /// one place a command's `--key` list becomes identities, called before
    /// the drive is opened.
    pub fn read_all(paths: &[std::path::PathBuf]) -> Result<Vec<KeyFile>> {
        paths.iter().map(|p| KeyFile::read(p)).collect()
    }

    /// The file this came from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The identities in the file, in file order.
    pub fn identities(&self) -> &[AnyIdentity] {
        &self.identities
    }

    /// Every identity of every file, for trial decryption.
    pub fn all_identities(files: &[KeyFile]) -> Vec<AnyIdentity> {
        files
            .iter()
            .flat_map(|f| f.identities.iter().cloned())
            .collect()
    }

    /// The files' paths as one line, in the order given: how a refusal
    /// names the keys that were tried.
    pub fn describe(files: &[KeyFile]) -> String {
        files
            .iter()
            .map(|f| f.path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Store an adopted identity (#424) where a minted one lives: the secret at
/// `keys/<tenant>-<alias>.age.key`, its bytes exactly as given, created mode
/// 0600 by this process as a minted one is; the public half beside
/// it as `.age.pub`. Refuses to replace either file. On a failure part-way,
/// removes what it wrote.
pub fn save_adopted_keypair(
    keys_dir: &Path,
    tenant_name: &str,
    alias: &str,
    identity: &AdoptableIdentity,
) -> Result<()> {
    let (pub_path, key_path) = key_paths(keys_dir, tenant_name, alias);
    if pub_path.exists() || key_path.exists() {
        return Err(TapectlError::KeyAlreadyExists(format!(
            "{tenant_name}-{alias}"
        )));
    }
    fs::create_dir_all(keys_dir)?;
    let write_secret = || -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&key_path)?;
        file.write_all(identity.bytes())?;
        // As a minted key: the file and its directory entry reach the disk.
        crate::staging::make_durable(&file, &key_path)
            .map_err(|e| std::io::Error::other(e.to_string()))
    };
    // Each file is ours to remove only if this call created it (item 356
    // W1, as `generate_and_save`): AlreadyExists means a racing writer's.
    if let Err(e) = write_secret() {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = fs::remove_file(&key_path);
        }
        return Err(e.into());
    }
    if let Err(e) = save_public_key_new(&pub_path, &identity.public_key) {
        let _ = fs::remove_file(&key_path);
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = fs::remove_file(&pub_path);
        }
        return Err(e.into());
    }
    Ok(())
}

/// One key the catalog records whose file under `keys/` is another key, is
/// missing or cannot be read (C-1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFileFinding {
    /// The key's alias, which names its file.
    pub alias: String,
    /// The file is there and is another key: what is sealed to this one does
    /// not open, and nothing said so. The others are for the operator to
    /// judge: a key can be kept off this host on purpose.
    pub wrong: bool,
    pub message: String,
    /// The way on.
    pub action: String,
}

/// Every key of the catalog, the escrow recipient aside, against its file
/// `keys/<alias>.age.key`: one statement, and one small file read a key.
///
/// A key with no file is a finding only where the catalog says that the file
/// was here (`secret_on_host`): not a public key given to `key import`, and
/// not a row from before 2.5.0, which does not say. The escrow secret is on
/// paper, never here (ADR-0005). Nor is a key rotated out a finding once no
/// tape in service holds data sealed to it (`sealed_to`, asked by public
/// key; a tape whose recipients are not known counts): nothing new is sealed
/// to it either, so a private half that is gone for good ends with `key
/// rotate` and, in time, its tapes.
///
/// `shown` is what the messages call the keys folder
/// ([`crate::config::TapectlPaths::keys_shown`]).
pub fn key_file_findings(
    conn: &Connection,
    keys_dir: &Path,
    shown: &str,
    sealed_to: &dyn Fn(&str) -> bool,
) -> Result<Vec<KeyFileFinding>> {
    // `SELECT *`: a backup of schema 1, asked before `db import` migrates
    // it, has no `secret_on_host`, which then says nothing.
    let mut stmt = conn.prepare(
        "SELECT encryption_keys.*,
                (SELECT name FROM tenants WHERE id = encryption_keys.tenant_id) AS tenant
           FROM encryption_keys WHERE is_escrow = 0 ORDER BY alias",
    )?;
    let says_where = stmt.column_index("secret_on_host").is_ok();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>("alias")?,
                r.get::<_, String>("public_key")?,
                r.get::<_, bool>("is_active")?,
                r.get::<_, Option<String>>("tenant")?,
                if says_where {
                    r.get::<_, Option<bool>>("secret_on_host")?
                } else {
                    None
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut found = Vec::new();
    for (alias, public_key, active, tenant, on_host) in rows {
        if !active && !sealed_to(&public_key) {
            continue;
        }
        let file = format!("{alias}.age.key");
        let (wrong, message) = match held_key(&keys_dir.join(&file)) {
            Held::Key(identity) if identity.to_public() == public_key => continue,
            Held::Key(_) => (
                true,
                format!(
                    "the key file {shown}/{file} is not the key the catalog records as \"{alias}\": \
                     {} tapes are sealed to the recorded key, and this file does not open them",
                    if active { "new" } else { "older" }
                ),
            ),
            Held::Unreadable(why) => (
                false,
                format!("the key file {shown}/{file} cannot be read: {why}"),
            ),
            Held::Missing if on_host == Some(true) => (
                false,
                if active {
                    format!(
                        "the private half of \"{alias}\" is not on this host: what is sealed to \
                         it alone cannot be opened here"
                    )
                } else {
                    format!(
                        "the private half of \"{alias}\", a key no longer active, is not on this \
                         host: older tapes sealed to it alone cannot be opened here"
                    )
                },
            ),
            Held::Missing => continue,
        };
        let tenant = tenant.filter(|_| active);
        let action = put_back(keys_dir, &file, wrong, tenant.as_deref());
        found.push(KeyFileFinding {
            action,
            alias,
            wrong,
            message,
        });
    }
    Ok(found)
}

/// The way on from a key file that is another key (`wrong`), is missing or
/// cannot be read: its own file back, or, for an active key of `tenant`, a
/// new one.
fn put_back(keys_dir: &Path, file: &str, wrong: bool, tenant: Option<&str>) -> String {
    let mut action = format!(
        "{}put {file} back into {} from a backup made with --include-keys",
        if wrong {
            "keep the file that is there under another name, and "
        } else {
            ""
        },
        keys_dir.display()
    );
    if let Some(tenant) = tenant {
        action.push_str(&format!(
            "; if no copy of it is left, `tapectl key rotate --tenant {tenant}`"
        ));
    }
    action.push_str(" (docs/keys-and-recovery.md, runbook C, step 9)");
    action
}

/// The secret files this host holds of the keys a stage seals to, and the
/// keys of which it holds none.
#[derive(Default)]
pub(crate) struct SecretsHere {
    pub(crate) held: Vec<crate::crypto::sealing::HeldKey>,
    /// Each key's alias, and why its file does not serve when one is there.
    pub(crate) without: Vec<(String, Option<String>)>,
}

/// The files in the keys folder of `keys`, each with its tenant's name. A file
/// that is another key is refused, naming the way on (C-1): what is sealed
/// to the key it stands for would not open with it. A file that is not there
/// or cannot be read is no refusal: a host may keep its secrets elsewhere.
pub(crate) fn secrets_here(
    keys: &[(crate::db::models::EncryptionKey, String)],
    paths: &crate::config::TapectlPaths,
) -> Result<SecretsHere> {
    let (keys_dir, shown) = (&paths.keys_dir, paths.keys_shown());
    let mut here = SecretsHere::default();
    for (key, tenant) in keys {
        let alias = &key.alias;
        let file = format!("{alias}.age.key");
        match held_key(&keys_dir.join(&file)) {
            Held::Key(identity) if identity.to_public() == key.public_key => {
                here.held.push(crate::crypto::sealing::HeldKey {
                    alias: alias.clone(),
                    file: format!("{shown}/{file}"),
                    public_key: key.public_key.clone(),
                    identity,
                })
            }
            Held::Key(_) => {
                return Err(TapectlError::Encryption(format!(
                "the key file {shown}/{file} is not the key the catalog records as \"{alias}\": \
                     the slices would be sealed to the recorded key, and this file would not open \
                     them. Nothing was staged. To go on, {}",
                put_back(keys_dir, &file, true, Some(tenant))
            )))
            }
            Held::Missing => here.without.push((alias.clone(), None)),
            Held::Unreadable(why) => here.without.push((alias.clone(), Some(why))),
        }
    }
    Ok(here)
}

/// What a key file holds, as every reader of `keys/` reads it
/// ([`read_secret_key`]).
enum Held {
    Key(AnyIdentity),
    Missing,
    Unreadable(String),
}

fn held_key(path: &Path) -> Held {
    match fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Held::Missing,
        Err(e) => return Held::Unreadable(e.to_string()),
        Ok(m) if !m.is_file() => return Held::Unreadable("it is not a file".into()),
        Ok(_) => {}
    }
    let secret = match fs::read_to_string(path) {
        Ok(text) => secret_key_line(&text),
        Err(e) => return Held::Unreadable(e.to_string()),
    };
    match secret.map(|s| s.parse::<AnyIdentity>()) {
        Some(Ok(identity)) => Held::Key(identity),
        Some(Err(e)) => Held::Unreadable(e.to_string()),
        None => Held::Unreadable("it holds no secret key".into()),
    }
}

/// Derive the key file paths for a given tenant + alias.
pub fn key_paths(
    keys_dir: &Path,
    tenant_name: &str,
    alias: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = format!("{tenant_name}-{alias}");
    let pub_path = keys_dir.join(format!("{base}.age.pub"));
    let key_path = keys_dir.join(format!("{base}.age.key"));
    (pub_path, key_path)
}

/// Which key files under `keys/` belong to which tenant (issue #350).
///
/// A key file is `{alias}.age.key`, and an alias is `{tenant}-{short}` — but
/// tenant names may themselves contain `-`, so a file name alone cannot say
/// whether `family-old-primary` is tenant `family`'s key `old-primary` or
/// tenant `family-old`'s key `primary`. The rules, in order:
///
/// 1. **The key's own row settles it.** `encryption_keys.alias` is exactly
///    the file stem (unique across tenants), and its `tenant_id` is the
///    answer. Deactivated rows count: a key a rotation retired still
///    decrypts everything written before it. This is the ordinary case —
///    every key `tenant add`, `key generate` and `key rotate` write has a row
///    — and it is where `family` stops loading `family-old`'s keys.
/// 2. **With no row, the plain `{tenant}-` prefix decides**, exactly as the
///    old scan did, so an ambiguous file goes to EVERY tenant whose name
///    prefixes it. This is the `catalog rebuild` case: a rebuild recreates
///    tenant rows but deliberately no key rows (no tape records a recipient
///    list, #137), and then nothing on this machine can say whose
///    `family-old-laptop.age.key` is. Guessing — the longest matching tenant
///    name, say — would hand `family`'s own `old-laptop` key to `family-old`
///    and leave a restore of `family` unable to open what was written only
///    to it. An extra identity costs one failed trial decryption; a missing
///    one costs the data. So after a rebuild, ownership is exact again only
///    once each key is back in the catalog (`key import`).
///
/// Rule 1 only ever takes a file AWAY from the prefix scan, and only when a
/// row names another tenant; rule 2 is the prefix scan. So a tenant's own
/// key file is never withheld from it.
pub struct KeyOwners {
    by_alias: HashMap<String, String>,
}

impl KeyOwners {
    /// Read every key alias the catalog knows, with its tenant.
    pub fn from_catalog(conn: &Connection) -> Result<Self> {
        let mut by_alias = HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT k.alias, t.name FROM encryption_keys k JOIN tenants t ON t.id = k.tenant_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (alias, tenant) = row?;
            by_alias.insert(alias, tenant);
        }
        Ok(Self { by_alias })
    }

    /// Whether key file stem `stem` is `tenant`'s, by the rules above.
    fn is_owned_by(&self, stem: &str, tenant: &str) -> bool {
        match self.by_alias.get(stem) {
            Some(owner) => owner == tenant,
            None => stem
                .strip_prefix(tenant)
                .is_some_and(|rest| rest.starts_with('-')),
        }
    }
}

/// What [`load_tenant_identities`] loaded, and the key files it
/// had to skip.
pub struct LoadedIdentities {
    pub identities: Vec<AnyIdentity>,
    /// Each key file that could not be read or parsed, with why.
    pub skipped: Vec<(std::path::PathBuf, String)>,
}

impl LoadedIdentities {
    /// The skipped files, `<path> (<why>)`, `; `-separated, for a refusal.
    pub fn skipped_list(&self) -> String {
        self.skipped
            .iter()
            .map(|(p, why)| format!("{} ({why})", p.display()))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Load every secret key file under `keys_dir` that belongs to
/// `tenant_name`, by [`KeyOwners`]' rules — exactly its own while the
/// catalog has key rows, every file it might own when it has none — as age
/// identities of either kind, for trial decryption. Deactivated keys are included (they
/// still open what was written before a rotation). Files are read from disk,
/// never from the database: the catalog only says whose a file is.
///
/// No key file is an empty [`LoadedIdentities`] — the caller decides
/// whether that's an error. A key file that cannot be read or parsed is
/// skipped with a warning and handed back in [`LoadedIdentities::skipped`],
/// never refused over here: a caller that loads more than one tenant's keys
/// refuses only when none loads at all, naming every file skipped (a
/// restore, T7). A `keys_dir` that cannot be read is an error naming it; one
/// that does not exist holds no keys.
pub fn load_tenant_identities(
    conn: &Connection,
    keys_dir: &Path,
    tenant_name: &str,
) -> Result<LoadedIdentities> {
    let owners = KeyOwners::from_catalog(conn)?;
    load_identities_owned_by(keys_dir, tenant_name, &owners)
}

/// [`load_tenant_identities`] with the ownership map supplied —
/// the pure half, so the rules are testable without a catalog.
fn load_identities_owned_by(
    keys_dir: &Path,
    tenant_name: &str,
    owners: &KeyOwners,
) -> Result<LoadedIdentities> {
    let unreadable = |e: std::io::Error| {
        TapectlError::Encryption(format!(
            "cannot read the keys directory {}: {e}",
            keys_dir.display()
        ))
    };
    let entries = match fs::read_dir(keys_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LoadedIdentities {
                identities: Vec::new(),
                skipped: Vec::new(),
            })
        }
        Err(e) => return Err(unreadable(e)),
    };
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    for entry in entries {
        let path = entry.map_err(unreadable)?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".age.key"))
            .is_some_and(|stem| owners.is_owned_by(stem, tenant_name))
        {
            paths.push(path);
        }
    }
    paths.sort();

    let mut loaded = LoadedIdentities {
        identities: Vec::with_capacity(paths.len()),
        skipped: Vec::new(),
    };
    for path in paths {
        let identity = read_secret_key(&path).and_then(|secret_str| {
            secret_str.parse::<AnyIdentity>().map_err(|e| {
                TapectlError::Encryption(format!("invalid key in {}: {e}", path.display()))
            })
        });
        match identity {
            Ok(identity) => loaded.identities.push(identity),
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "skipping a key file of tenant \"{tenant_name}\" that cannot be read or parsed"
                );
                loaded.skipped.push((path, e.to_string()));
            }
        }
    }
    Ok(loaded)
}

/// Generate a keypair, save to disk, and return the generated data.
pub fn generate_and_save(
    keys_dir: &Path,
    tenant_name: &str,
    alias: &str,
) -> Result<GeneratedKeypair> {
    let kp = generate_keypair();
    let (pub_path, key_path) = key_paths(keys_dir, tenant_name, alias);

    // T3: the refusal names the file in the way, so the operator can see
    // what to move.
    let in_the_way: Vec<String> = [&pub_path, &key_path]
        .into_iter()
        .filter(|p| p.exists())
        .map(|p| p.display().to_string())
        .collect();
    if !in_the_way.is_empty() {
        return Err(TapectlError::KeyAlreadyExists(format!(
            "{tenant_name}-{alias} ({})",
            in_the_way.join(", ")
        )));
    }

    // W1 (review round 6): both files are created with O_EXCL, so a racing
    // writer's file is never truncated, and a failure removes only the files
    // this call created.
    let taken = |p: &Path, e: std::io::Error| -> TapectlError {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            TapectlError::KeyAlreadyExists(format!("{tenant_name}-{alias} ({})", p.display()))
        } else {
            e.into()
        }
    };
    save_public_key_new(&pub_path, &kp.public_key).map_err(|e| taken(&pub_path, e))?;
    if let Err(e) = save_secret_key_new(&key_path, &kp.secret_key) {
        // Item 354 Q65: no stray .pub from a pair that was never complete.
        let _ = fs::remove_file(&pub_path);
        // The secret file is ours to remove only if this call created it.
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = fs::remove_file(&key_path);
        }
        return Err(taken(&key_path, e));
    }

    Ok(kp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// W1: the writers behind `generate_and_save` create exclusively: an
    /// existing file is neither truncated nor replaced.
    #[test]
    fn the_exclusive_key_writers_never_touch_an_existing_file() {
        let tmp = TempDir::new().unwrap();
        for (name, f) in [
            (
                "a.pub",
                save_public_key_new as fn(&Path, &str) -> std::io::Result<()>,
            ),
            ("a.key", save_secret_key_new),
        ] {
            let path = tmp.path().join(name);
            fs::write(&path, "winner\n").unwrap();
            let e = f(&path, "loser").unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read_to_string(&path).unwrap(), "winner\n");
        }
    }

    /// Review 18 K3: a secret given where a key file's path belongs is
    /// refused by every reader of one, unread and not repeated. A file whose
    /// name only holds the words is a file.
    #[test]
    fn a_secret_given_as_a_path_is_refused_and_not_repeated() {
        let kp = generate_keypair();
        let body = kp.secret_key.rsplit("PQ-1").next().unwrap();
        for given in [
            kp.secret_key.clone(),
            kp.secret_key.to_ascii_lowercase(),
            format!("# created: today\n# public key: x\n{}\n", kp.secret_key),
        ] {
            let path = Path::new(&given);
            for err in [
                KeyFile::read(path).unwrap_err(),
                read_adoptable_identity(path).unwrap_err(),
                read_public_key(path).unwrap_err(),
            ] {
                let said = err.to_string();
                assert!(said.contains("that is a secret key itself"), "{said}");
                assert!(said.contains("Treat that key as seen"), "{said}");
                assert!(!said.to_uppercase().contains(body), "never repeated");
            }
        }
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("AGE-SECRET-KEY-of-mine.key");
        fs::write(&file, &kp.secret_key).unwrap();
        assert_eq!(KeyFile::read(&file).unwrap().identities().len(), 1);
    }

    #[test]
    fn a_secret_key_in_a_text_is_cut_to_its_prefix() {
        let kp = generate_keypair();
        for key in [&kp.secret_key, &kp.secret_key.to_ascii_lowercase()] {
            let said =
                without_secret_keys(&format!("é: cannot read {key}: No such; {key}")).into_owned();
            assert_eq!(said.matches("(not shown)").count(), 2, "{said}");
            assert!(said.starts_with("é: cannot read ") && said.contains(": No such; "));
            assert!(!said.contains(&key[20..]), "{said}");
        }
        for said in ["nothing", "the SECRET file (AGE-SECRET-KEY-PQ-1… or …)"] {
            assert_eq!(without_secret_keys(said), said);
        }
    }

    /// Item 336: every key tapectl mints is post-quantum.
    #[test]
    fn generate_keypair_produces_post_quantum_age_keys() {
        let kp = generate_keypair();
        assert!(kp.public_key.starts_with("age1pq1"), "{}", kp.public_key);
        assert_eq!(kp.public_key.len(), 1959);
        assert!(kp.secret_key.starts_with("AGE-SECRET-KEY-PQ-1"));
        assert_eq!(kp.fingerprint, kp.public_key);
        let id: AnyIdentity = kp.secret_key.parse().unwrap();
        assert_eq!(id.kind(), IdentityKind::MlKem768X25519);
        assert_eq!(id.to_public(), kp.public_key);
        crate::crypto::recipient::parse_write_recipient(&kp.public_key, "k").unwrap();
    }

    /// UX-10 (item 339): a secret key file given where a public key is
    /// asked for is named as a secret key, with the command that writes its
    /// public half, and the secret is never echoed: a bare secret line, and
    /// a file as `age-keygen` writes it (comments first).
    #[test]
    fn a_secret_key_file_given_as_a_public_key_names_age_keygen_y() {
        let tmp = TempDir::new().unwrap();
        let kp = generate_keypair();
        for (name, text) in [
            ("bare.key", format!("{}\n", kp.secret_key)),
            (
                "keygen.key",
                format!(
                    "# created: 2026-12-08T00:00:00Z\n# public key: {}\n{}\n",
                    kp.public_key, kp.secret_key
                ),
            ),
        ] {
            let f = tmp.path().join(name);
            fs::write(&f, text).unwrap();
            for err in [
                read_public_key(&f).unwrap_err().to_string(),
                read_or_parse_public_key(f.to_str().unwrap())
                    .unwrap_err()
                    .to_string(),
            ] {
                assert!(err.contains("is a secret key"), "{err}");
                assert!(
                    err.contains(&format!("age-keygen -y {0} > {0}.pub", f.display())),
                    "{err}"
                );
                assert!(!err.contains(&kp.secret_key), "never echoed");
            }
        }
        let err = read_or_parse_public_key(&kp.secret_key)
            .unwrap_err()
            .to_string();
        assert!(err.contains("age-keygen -y"), "{err}");
        assert!(!err.contains(&kp.secret_key), "never echoed");
    }

    #[test]
    fn generate_keypair_produces_distinct_keys() {
        let a = generate_keypair();
        let b = generate_keypair();
        assert_ne!(a.public_key, b.public_key);
        assert_ne!(a.secret_key, b.secret_key);
    }

    #[test]
    fn public_key_round_trip() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("k.age.pub");
        let kp = generate_keypair();
        save_public_key(&path, &kp.public_key).unwrap();
        let read = read_public_key(&path).unwrap();
        assert_eq!(read, kp.public_key);
    }

    #[test]
    fn secret_key_round_trip_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("k.age.key");
        let kp = generate_keypair();
        save_secret_key(&path, &kp.secret_key).unwrap();
        let read = read_secret_key(&path).unwrap();
        assert_eq!(read, kp.secret_key);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "secret key file must be 0600");
    }

    #[test]
    fn read_or_parse_public_key_accepts_literal_string() {
        let kp = generate_keypair();
        let resolved = read_or_parse_public_key(&kp.public_key).unwrap();
        assert_eq!(resolved, kp.public_key);
    }

    #[test]
    fn read_or_parse_public_key_trims_whitespace_on_literal() {
        let kp = generate_keypair();
        let padded = format!("  {}  \n", kp.public_key);
        let resolved = read_or_parse_public_key(&padded).unwrap();
        assert_eq!(resolved, kp.public_key);
    }

    #[test]
    fn read_or_parse_public_key_accepts_file_path() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("k.age.pub");
        let kp = generate_keypair();
        save_public_key(&path, &kp.public_key).unwrap();
        let resolved = read_or_parse_public_key(path.to_str().unwrap()).unwrap();
        assert_eq!(resolved, kp.public_key);
    }

    #[test]
    fn read_or_parse_public_key_errors_on_missing_path() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("ghost.pub");
        assert!(read_or_parse_public_key(path.to_str().unwrap()).is_err());
    }

    #[test]
    fn read_public_key_rejects_non_age() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("bad.pub");
        fs::write(&path, "not a real key\n").unwrap();
        assert!(read_public_key(&path).is_err());
    }

    #[test]
    fn read_secret_key_rejects_file_without_marker() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("bad.key");
        fs::write(&path, "# comment\nno key here\n").unwrap();
        let err = read_secret_key(&path).unwrap_err();
        assert!(matches!(err, TapectlError::Encryption(_)));
    }

    #[test]
    fn read_secret_key_on_missing_file_errors() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("ghost.key");
        assert!(read_secret_key(&path).is_err());
    }

    #[test]
    fn read_secret_key_tolerates_surrounding_lines() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("wrapped.key");
        let kp = generate_keypair();
        let content = format!("# created: now\n# alias: primary\n{}\n", kp.secret_key);
        fs::write(&path, content).unwrap();
        let read = read_secret_key(&path).unwrap();
        assert_eq!(read, kp.secret_key);
    }

    // --- adoption (#424) ----------------------------------------------------

    /// An identity file shaped as `age-keygen -o` writes one: two comment
    /// lines, then the key.
    fn keygen_file(dir: &Path, name: &str) -> (std::path::PathBuf, String) {
        let kp = generate_keypair();
        let path = dir.join(name);
        fs::write(
            &path,
            format!(
                "# created: 2026-10-12T00:00:00Z\n# public key: {}\n{}\n",
                kp.public_key, kp.secret_key
            ),
        )
        .unwrap();
        (path, kp.public_key)
    }

    fn refusal(dir: &Path, content: &[u8]) -> String {
        let path = dir.join("offered.key");
        fs::write(&path, content).unwrap();
        read_adoptable_identity(&path).unwrap_err().to_string()
    }

    #[test]
    fn an_age_keygen_file_is_adoptable_and_kept_byte_for_byte() {
        let tmp = TempDir::new().unwrap();
        let (path, public) = keygen_file(tmp.path(), "fam.key");
        let id = read_adoptable_identity(&path).unwrap();
        assert_eq!(id.public_key, public);
        assert_eq!(id.bytes(), fs::read(&path).unwrap().as_slice());
        assert!(
            !format!("{id:?}").contains("AGE-SECRET-KEY"),
            "Debug must not show the secret"
        );
    }

    #[test]
    fn a_bare_key_line_without_newline_or_comments_is_adoptable() {
        let tmp = TempDir::new().unwrap();
        let kp = generate_keypair();
        let path = tmp.path().join("bare.key");
        fs::write(&path, &kp.secret_key).unwrap();
        assert_eq!(
            read_adoptable_identity(&path).unwrap().public_key,
            kp.public_key
        );
    }

    /// Item 337: adoption takes exactly one post-quantum identity. Every
    /// case the X25519-era test had is kept (two identities, a public key, a
    /// plugin line, garbage), and an X25519 identity, valid or damaged, is
    /// now refused for being X25519.
    #[test]
    fn adoption_refuses_anything_but_one_post_quantum_identity_naming_why() {
        let tmp = TempDir::new().unwrap();
        let a = generate_keypair();
        let b = generate_keypair();
        let (_, x_secret) = x25519_keypair();
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (b"# only a comment\n\n".to_vec(), "holds no age identity"),
            (b"".to_vec(), "holds no age identity"),
            (
                format!("{}\n{}\n", a.secret_key, b.secret_key).into_bytes(),
                "holds 2 identities",
            ),
            (
                format!("{}\n", a.public_key).into_bytes(),
                "is a public key",
            ),
            (b"AGE-PLUGIN-YUBIKEY-1QQQQQQ\n".to_vec(), "plugin identity"),
            (
                b"AGE-SECRET-KEY-1NOTREALLYAKEY\n".to_vec(),
                "line 1 is an X25519 identity",
            ),
            (
                b"AGE-SECRET-KEY-PQ-1NOTREALLYAKEY\n".to_vec(),
                "line 1 is not a valid age post-quantum identity",
            ),
            (
                b"AGE-SECRET-KEY-2NOTREALLYAKEY\n".to_vec(),
                "line 1 is not a valid age identity: neither post-quantum",
            ),
            (
                format!("{x_secret}\n").into_bytes(),
                "line 1 is an X25519 identity (AGE-SECRET-KEY-1…): tapectl 2.2.0 adopts only",
            ),
            (
                format!("# ok\nhello\n{}\n", a.secret_key).into_bytes(),
                "line 2 is neither a comment nor an age identity",
            ),
            (
                format!("  {}\n", a.secret_key).into_bytes(),
                "line 1 is neither a comment nor an age identity",
            ),
            (
                b"age-encryption.org/v1\n-> scrypt xyz 18\n".to_vec(),
                "age-encrypted file",
            ),
            (
                b"-----BEGIN AGE ENCRYPTED FILE-----\nYWdl\n".to_vec(),
                "age-encrypted file",
            ),
            (vec![0xff, 0xfe, 0x00, 0x41], "not a text file"),
        ];
        for (content, want) in cases {
            let msg = refusal(tmp.path(), &content);
            assert!(
                msg.contains("is not a single post-quantum age identity"),
                "{msg}"
            );
            assert!(msg.contains(want), "want {want:?} in: {msg}");
            for secret in [&a.secret_key, &b.secret_key, &x_secret] {
                assert!(
                    !msg.contains(secret.as_str()),
                    "a refusal never echoes a secret"
                );
            }
        }
    }

    /// A post-quantum identity's (public, secret) text, as `age-keygen -pq`
    /// writes them.
    fn pq_keypair() -> (String, String) {
        let id = age::pq::Identity::generate();
        (
            id.to_public().to_string(),
            id.to_string().expose_secret().to_string(),
        )
    }

    /// An X25519 identity's (public, secret) text, as a 2.0 or 2.1 home's
    /// `keys/` holds them: read, never minted (item 336).
    fn x25519_keypair() -> (String, String) {
        #[allow(deprecated)] // an X25519 key on purpose: the read side and the refusals
        let id = age::x25519::Identity::generate();
        (
            id.to_public().to_string(),
            id.to_string().expose_secret().to_string(),
        )
    }

    /// Item 337: an X25519 identity is refused for adoption by name, with a
    /// post-quantum identity as the remedy, alone or after a post-quantum line; the post-quantum
    /// line alone is adopted (the control).
    #[test]
    fn adoption_refuses_an_x25519_identity_by_name_alone_or_after_a_post_quantum_one() {
        let tmp = TempDir::new().unwrap();
        let (_, secret) = x25519_keypair();
        let (pq_public, pq_secret) = pq_keypair();
        for (content, want) in [
            (format!("{secret}\n"), "line 1 is an X25519 identity"),
            (
                format!("{pq_secret}\n{secret}\n"),
                "line 2 is an X25519 identity",
            ),
        ] {
            let msg = refusal(tmp.path(), content.as_bytes());
            assert!(
                msg.contains("is not a single post-quantum age identity"),
                "{msg}"
            );
            assert!(msg.contains(want), "want {want:?} in: {msg}");
            for words in ["age-keygen -pq", "ADR-0012 items 336 and 337"] {
                assert!(msg.contains(words), "want {words:?} in: {msg}");
            }
            // Anyone can make an X25519 key today: not "made before 2.2.0".
            for words in ["made before 2.2.0", "fresh start"] {
                assert!(!msg.contains(words), "not {words:?} in: {msg}");
            }
            assert!(
                !msg.contains(&secret) && !msg.contains(&pq_secret),
                "a refusal never echoes a secret"
            );
        }
        let path = tmp.path().join("pq.key");
        fs::write(&path, format!("{pq_secret}\n")).unwrap();
        assert_eq!(
            read_adoptable_identity(&path).unwrap().public_key,
            pq_public
        );
    }

    #[test]
    fn adoption_refuses_a_missing_file_a_directory_and_an_oversized_file() {
        let tmp = TempDir::new().unwrap();
        assert!(read_adoptable_identity(&tmp.path().join("ghost.key"))
            .unwrap_err()
            .to_string()
            .contains("cannot read"));
        assert!(read_adoptable_identity(tmp.path())
            .unwrap_err()
            .to_string()
            .contains("not a regular file"));
        let big = tmp.path().join("big.key");
        fs::write(&big, vec![b'#'; ADOPT_MAX_BYTES + 1]).unwrap();
        assert!(read_adoptable_identity(&big)
            .unwrap_err()
            .to_string()
            .contains("far more than an identity file holds"));
    }

    // --- `--key FILE` (ADR-0012 2026-10-19 item 107) ------------------------

    fn key_refusal(dir: &Path, content: &[u8]) -> String {
        let path = dir.join("offered.key");
        fs::write(&path, content).unwrap();
        KeyFile::read(&path).unwrap_err().to_string()
    }

    #[test]
    fn a_key_file_reads_as_age_keygen_writes_it_and_names_only_its_path_in_debug() {
        let tmp = TempDir::new().unwrap();
        let (path, public) = keygen_file(tmp.path(), "heir.key");
        let file = KeyFile::read(&path).unwrap();
        assert_eq!(file.path(), path.as_path());
        assert_eq!(file.identities().len(), 1);
        assert_eq!(file.identities()[0].to_public(), public);
        let shown = format!("{file:?}");
        assert!(shown.contains("heir.key"), "{shown}");
        assert!(!shown.contains("AGE-SECRET-KEY"), "{shown}");
        assert!(!shown.contains(&public), "{shown}");
    }

    /// An identity file may hold several (age's own `-i` takes them), and a
    /// bare key line without a newline is a file too.
    #[test]
    fn a_key_file_may_hold_several_identities_or_a_bare_line() {
        let tmp = TempDir::new().unwrap();
        let (a, b) = (generate_keypair(), generate_keypair());
        let two = tmp.path().join("two.key");
        fs::write(
            &two,
            format!("# first\n{}\n\n{}\n", a.secret_key, b.secret_key),
        )
        .unwrap();
        let file = KeyFile::read(&two).unwrap();
        let publics: Vec<String> = file.identities().iter().map(|i| i.to_public()).collect();
        assert_eq!(publics, [a.public_key.clone(), b.public_key.clone()]);

        let bare = tmp.path().join("bare.key");
        fs::write(&bare, &a.secret_key).unwrap();
        assert_eq!(KeyFile::read(&bare).unwrap().identities().len(), 1);

        let all = KeyFile::all_identities(&[file, KeyFile::read(&bare).unwrap()]);
        assert_eq!(all.len(), 3, "every identity of every file, in order");
    }

    #[test]
    fn a_key_file_that_is_not_an_identity_is_refused_by_name_and_never_echoed() {
        let tmp = TempDir::new().unwrap();
        let a = generate_keypair();
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (b"# only a comment\n\n".to_vec(), "holds no age identity"),
            (b"".to_vec(), "holds no age identity"),
            (
                format!("{}\n", a.public_key).into_bytes(),
                "is a public key",
            ),
            (b"AGE-PLUGIN-YUBIKEY-1QQQQQQ\n".to_vec(), "plugin identity"),
            (
                b"AGE-SECRET-KEY-1NOTREALLYAKEY\n".to_vec(),
                "line 1 is not a valid age X25519 identity",
            ),
            (
                b"AGE-SECRET-KEY-PQ-1NOTREALLYAKEY\n".to_vec(),
                "line 1 is not a valid age post-quantum identity",
            ),
            (
                b"AGE-SECRET-KEY-2NOTREALLYAKEY\n".to_vec(),
                "line 1 is not a valid age identity: neither post-quantum",
            ),
            (
                format!("# ok\nhello\n{}\n", a.secret_key).into_bytes(),
                "line 2 is neither a comment nor an age identity",
            ),
            (
                b"age-encryption.org/v1\n-> scrypt xyz 18\n".to_vec(),
                "age-encrypted file",
            ),
            (vec![0xff, 0xfe, 0x00, 0x41], "not a text file"),
        ];
        for (content, want) in cases {
            let msg = key_refusal(tmp.path(), &content);
            assert!(msg.contains("offered.key"), "names the file: {msg}");
            assert!(
                msg.contains("is not an age identity file (post-quantum or X25519)"),
                "{msg}"
            );
            assert!(msg.contains(want), "want {want:?} in: {msg}");
            assert!(!msg.contains(&a.secret_key), "never echoes a secret: {msg}");
        }
    }

    /// Item 336 (step 2a): a key file holding a post-quantum identity loads,
    /// alone or beside an X25519 one, through `--key` and through the home's
    /// `keys/`.
    #[test]
    fn a_post_quantum_key_file_loads_through_key_and_through_the_homes_keys() {
        let tmp = TempDir::new().unwrap();
        let (public, secret) = pq_keypair();
        assert!(secret.starts_with("AGE-SECRET-KEY-PQ-1"), "age's PQ form");
        let path = tmp.path().join("pq.key");
        fs::write(
            &path,
            format!("# created: 2026-12-07T00:00:00Z\n# public key: {public}\n{secret}\n"),
        )
        .unwrap();
        let file = KeyFile::read(&path).unwrap();
        assert_eq!(file.identities().len(), 1);
        assert_eq!(file.identities()[0].kind(), IdentityKind::MlKem768X25519);
        assert_eq!(file.identities()[0].to_public(), public);
        assert!(!format!("{file:?}").contains("AGE-SECRET-KEY"));

        let (_, x_secret) = x25519_keypair();
        let both = tmp.path().join("both.key");
        fs::write(&both, format!("{x_secret}\n{secret}\n")).unwrap();
        let kinds: Vec<IdentityKind> = KeyFile::read(&both)
            .unwrap()
            .identities()
            .iter()
            .map(|i| i.kind())
            .collect();
        assert_eq!(kinds, [IdentityKind::X25519, IdentityKind::MlKem768X25519]);

        let keys_dir = tmp.path().join("keys");
        let (pub_path, key_path) = key_paths(&keys_dir, "fam", "pq");
        save_public_key(&pub_path, &public).unwrap();
        save_secret_key(&key_path, &secret).unwrap();
        let minted = generate_and_save(&keys_dir, "fam", "primary").unwrap();
        // Step 2b: reading old secrets stays. An X25519 key a 2.0 or 2.1 home
        // holds in keys/ still loads, to read an old tape.
        let (x_public, x_secret) = x25519_keypair();
        let (x_pub_path, x_key_path) = key_paths(&keys_dir, "fam", "old");
        save_public_key(&x_pub_path, &x_public).unwrap();
        save_secret_key(&x_key_path, &x_secret).unwrap();
        let conn = catalog(&["fam"], &[]);
        let loaded = load_tenant_identities(&conn, &keys_dir, "fam")
            .unwrap()
            .identities;
        assert_eq!(
            publics(&loaded),
            sorted(vec![public, minted.public_key, x_public])
        );
    }

    #[test]
    fn a_missing_a_directory_and_an_oversized_key_file_are_refused_by_name() {
        let tmp = TempDir::new().unwrap();
        let ghost = KeyFile::read(&tmp.path().join("ghost.key"))
            .unwrap_err()
            .to_string();
        assert!(
            ghost.contains("ghost.key") && ghost.contains("cannot read"),
            "{ghost}"
        );
        let dir = KeyFile::read(tmp.path()).unwrap_err().to_string();
        assert!(dir.contains("cannot read"), "{dir}");
        let big = tmp.path().join("big.key");
        fs::write(&big, vec![b'#'; ADOPT_MAX_BYTES + 1]).unwrap();
        let msg = KeyFile::read(&big).unwrap_err().to_string();
        assert!(
            msg.contains("big.key") && msg.contains("far more than"),
            "{msg}"
        );
    }

    /// `read_all` stops at the first refusal and names that file, so a list
    /// with one bad entry never reaches the drive.
    #[test]
    fn read_all_refuses_the_list_at_its_first_bad_file() {
        let tmp = TempDir::new().unwrap();
        let (good, _) = keygen_file(tmp.path(), "good.key");
        let bad = tmp.path().join("bad.key");
        fs::write(&bad, "not a key\n").unwrap();
        assert_eq!(
            KeyFile::read_all(std::slice::from_ref(&good))
                .unwrap()
                .len(),
            1
        );
        let err = KeyFile::read_all(&[good, bad]).unwrap_err().to_string();
        assert!(err.contains("bad.key"), "{err}");
    }

    #[test]
    fn an_adopted_keypair_is_stored_as_a_minted_one_and_loads_back() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let (path, public) = keygen_file(tmp.path(), "in.key");
        let id = read_adoptable_identity(&path).unwrap();
        let keys_dir = tmp.path().join("keys");
        save_adopted_keypair(&keys_dir, "fam", "primary", &id).unwrap();

        let (pub_path, key_path) = key_paths(&keys_dir, "fam", "primary");
        assert_eq!(fs::read(&key_path).unwrap(), fs::read(&path).unwrap());
        let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(read_public_key(&pub_path).unwrap(), public);
        // Read back by the same rule every restore uses.
        let owners = KeyOwners {
            by_alias: HashMap::new(),
        };
        let loaded = load_identities_owned_by(&keys_dir, "fam", &owners)
            .unwrap()
            .identities;
        assert_eq!(publics(&loaded), vec![public]);

        let err = save_adopted_keypair(&keys_dir, "fam", "primary", &id).unwrap_err();
        assert!(matches!(err, TapectlError::KeyAlreadyExists(_)));
    }

    /// T3-6: a file another writer created between the `exists()` check and
    /// the open (a dangling symlink stands in: `exists()` is false, `O_EXCL`
    /// still says AlreadyExists) is left alone, as `generate_and_save` does.
    #[test]
    fn an_adopted_save_removes_only_what_this_call_wrote() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let (path, _) = keygen_file(tmp.path(), "in.key");
        let id = read_adoptable_identity(&path).unwrap();
        let keys_dir = tmp.path().join("keys");
        fs::create_dir_all(&keys_dir).unwrap();
        let (pub_path, key_path) = key_paths(&keys_dir, "fam", "primary");

        // The secret name is taken: it survives, and no .pub is written.
        symlink(tmp.path().join("nowhere-a"), &key_path).unwrap();
        assert!(save_adopted_keypair(&keys_dir, "fam", "primary", &id).is_err());
        assert!(
            key_path.symlink_metadata().is_ok(),
            "the other writer's file was removed"
        );
        assert!(!pub_path.exists());
        fs::remove_file(&key_path).unwrap();

        // The public name is taken: it survives (not written through), and
        // this call's own secret is removed.
        symlink(tmp.path().join("nowhere-b"), &pub_path).unwrap();
        assert!(save_adopted_keypair(&keys_dir, "fam", "primary", &id).is_err());
        assert!(
            pub_path.symlink_metadata().is_ok(),
            "the other writer's file was removed"
        );
        assert!(
            !tmp.path().join("nowhere-b").exists(),
            "written through the link"
        );
        assert!(!key_path.exists(), "this call's own secret stayed");
    }

    #[test]
    fn key_paths_derivation() {
        let dir = Path::new("/tmp/keys");
        let (pub_p, sec_p) = key_paths(dir, "alice", "primary");
        assert_eq!(pub_p, Path::new("/tmp/keys/alice-primary.age.pub"));
        assert_eq!(sec_p, Path::new("/tmp/keys/alice-primary.age.key"));
    }

    #[test]
    fn generate_and_save_refuses_overwrite() {
        let tmp = TempDir::new().unwrap();
        generate_and_save(tmp.path(), "alice", "primary").unwrap();
        let err = generate_and_save(tmp.path(), "alice", "primary")
            .err()
            .unwrap();
        assert!(matches!(err, TapectlError::KeyAlreadyExists(_)));
    }

    /// A-6 (#613): the mint returns only once the new secret key and its
    /// directory entry are synced, so `key rotate`, which deactivates the old
    /// keys after it, never commits a rotation to a key a power loss can take.
    #[test]
    fn a_minted_secret_key_is_synced_with_its_directory_before_the_mint_returns() {
        let tmp = TempDir::new().unwrap();
        crate::staging::durability::take();
        generate_and_save(tmp.path(), "alice", "rotated-primary-1").unwrap();
        let (_, key_path) = key_paths(tmp.path(), "alice", "rotated-primary-1");
        assert!(
            crate::staging::durability::take()
                .contains(&crate::staging::durability::Event::Synced(key_path.clone())),
            "{} was not synced with its directory",
            key_path.display()
        );
    }

    /// The catalog a restore sees, as far as key ownership goes: tenant rows,
    /// plus whichever key rows it has (`keys` = (alias, tenant, active)).
    fn catalog(tenants: &[&str], keys: &[(&str, &str, bool)]) -> Connection {
        let conn = crate::db::open_memory().unwrap();
        for (i, t) in tenants.iter().enumerate() {
            crate::db::queries::insert_tenant(&conn, t, None, i == 0).unwrap();
        }
        for (alias, tenant, active) in keys {
            let tid: i64 = conn
                .query_row("SELECT id FROM tenants WHERE name = ?1", [tenant], |r| {
                    r.get(0)
                })
                .unwrap();
            let pk = generate_keypair().public_key;
            conn.execute(
                "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, is_active)
                 VALUES (?1, ?2, ?3, ?3, ?4)",
                rusqlite::params![tid, alias, pk, active],
            )
            .unwrap();
        }
        conn
    }

    fn publics(ids: &[AnyIdentity]) -> Vec<String> {
        let mut v: Vec<String> = ids.iter().map(|i| i.to_public()).collect();
        v.sort();
        v
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    /// Issue #350(d): tenant names may contain `-`, so `family`'s prefix
    /// `family-` also matches every one of `family-old`'s key files. The
    /// same files with no key rows are the positive control: the file names
    /// alone still show the hazard, so it is the rows that settle it.
    #[test]
    fn tenant_family_does_not_load_tenant_family_old_keys() {
        let tmp = TempDir::new().unwrap();
        let family = generate_and_save(tmp.path(), "family", "primary").unwrap();
        let old = generate_and_save(tmp.path(), "family-old", "primary").unwrap();
        let conn = catalog(
            &["op", "family", "family-old"],
            &[
                ("family-primary", "family", true),
                ("family-old-primary", "family-old", true),
            ],
        );

        let rowless = catalog(&["op", "family", "family-old"], &[]);
        assert_eq!(
            load_tenant_identities(&rowless, tmp.path(), "family")
                .unwrap()
                .identities
                .len(),
            2,
            "control: without key rows the file names alone give family both"
        );
        assert_eq!(
            publics(
                &load_tenant_identities(&conn, tmp.path(), "family")
                    .unwrap()
                    .identities
            ),
            vec![family.public_key],
            "family loaded another tenant's key"
        );
        assert_eq!(
            publics(
                &load_tenant_identities(&conn, tmp.path(), "family-old")
                    .unwrap()
                    .identities
            ),
            vec![old.public_key],
        );
    }

    /// After `catalog rebuild` the catalog has tenant rows but NO key rows
    /// (no tape records a recipient list, #137), and restore must still find
    /// each tenant's files on disk. A file whose name only one tenant
    /// prefixes is that tenant's alone (`family-old` does not get `family`'s
    /// keys). `family-old-primary.age.key` is prefixed by BOTH names, and
    /// with no row nothing can say which it is, so `family` gets it too —
    /// the old prefix scan's answer, and the only one that cannot withhold a
    /// tenant's own key (see the rowless-ambiguous test below).
    #[test]
    fn a_rebuilt_catalog_with_no_key_rows_loads_every_file_a_tenant_might_own() {
        let tmp = TempDir::new().unwrap();
        let family = generate_and_save(tmp.path(), "family", "primary").unwrap();
        let family_b = generate_and_save(tmp.path(), "family", "backup").unwrap();
        let old = generate_and_save(tmp.path(), "family-old", "primary").unwrap();
        let conn = catalog(&["op", "family", "family-old"], &[]);

        assert_eq!(
            publics(
                &load_tenant_identities(&conn, tmp.path(), "family")
                    .unwrap()
                    .identities
            ),
            sorted(vec![
                family.public_key,
                family_b.public_key,
                old.public_key.clone()
            ]),
        );
        assert_eq!(
            publics(
                &load_tenant_identities(&conn, tmp.path(), "family-old")
                    .unwrap()
                    .identities
            ),
            vec![old.public_key],
        );
    }

    /// Where the file name is genuinely ambiguous — tenant `family`'s key
    /// `old-primary` is `family-old-primary.age.key`, the very name tenant
    /// `family-old`'s `primary` would have — the key's own row decides, not
    /// the longest prefix. Deactivated rows count: a key a rotation retired
    /// still opens what was written before it.
    #[test]
    fn a_key_row_settles_an_ambiguous_file_name_even_when_deactivated() {
        let tmp = TempDir::new().unwrap();
        let fam_old_primary = generate_and_save(tmp.path(), "family", "old-primary").unwrap();
        let old_backup = generate_and_save(tmp.path(), "family-old", "backup").unwrap();
        let conn = catalog(
            &["op", "family", "family-old"],
            &[
                ("family-old-primary", "family", false),
                ("family-old-backup", "family-old", true),
            ],
        );

        assert_eq!(
            publics(
                &load_tenant_identities(&conn, tmp.path(), "family")
                    .unwrap()
                    .identities
            ),
            vec![fam_old_primary.public_key],
        );
        assert_eq!(
            publics(
                &load_tenant_identities(&conn, tmp.path(), "family-old")
                    .unwrap()
                    .identities
            ),
            vec![old_backup.public_key],
        );
    }

    /// The DR case the reviewer of #350 found: tenant `family` has a key
    /// `old-laptop` (`key generate` accepts dashes), so its file is
    /// `family-old-laptop.age.key` — and tenant `family-old` also exists.
    /// After `catalog rebuild` there is no key row to say whose that file
    /// is, and nothing else can: a longest-prefix guess hands `family`'s own
    /// key to `family-old`, and a restore of `family` then cannot open what
    /// was written only to it. With no row, both tenants get the file — an
    /// extra identity costs a trial decryption; a missing one costs the data.
    #[test]
    fn a_rowless_ambiguous_file_is_not_taken_from_the_shorter_tenant_name() {
        let tmp = TempDir::new().unwrap();
        let laptop = generate_and_save(tmp.path(), "family", "old-laptop").unwrap();
        let family = generate_and_save(tmp.path(), "family", "primary").unwrap();
        let old = generate_and_save(tmp.path(), "family-old", "primary").unwrap();
        let conn = catalog(&["op", "family", "family-old"], &[]);

        let fam = publics(
            &load_tenant_identities(&conn, tmp.path(), "family")
                .unwrap()
                .identities,
        );
        assert!(
            fam.contains(&laptop.public_key),
            "family lost its own key family-old-laptop after a rebuild: {fam:?}"
        );
        assert!(fam.contains(&family.public_key), "{fam:?}");
        // Still no key of a tenant that does not prefix the file.
        let fam_old = publics(
            &load_tenant_identities(&conn, tmp.path(), "family-old")
                .unwrap()
                .identities,
        );
        assert!(fam_old.contains(&old.public_key), "{fam_old:?}");
        assert!(!fam_old.contains(&family.public_key), "{fam_old:?}");
    }

    /// T7 (review round 1, ADR-0012 item 347 Q14): a keys directory that
    /// cannot be read is that error, naming the directory, never "no
    /// secret keys" (a missing one still is none); and one key file that
    /// cannot be read or parsed is skipped with a warning when the tenant's
    /// other keys load, and handed back for the refusal (restore's) when
    /// none does.
    #[test]
    fn t7_an_unreadable_keys_dir_is_an_error_and_one_bad_file_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let conn = catalog(&["op", "fam"], &[]);
        let good = generate_and_save(tmp.path(), "fam", "primary").unwrap();
        let stray = tmp.path().join("fam-stray.age.key");
        fs::write(&stray, "not a key\n").unwrap();

        let loaded = load_tenant_identities(&conn, tmp.path(), "fam")
            .unwrap()
            .identities;
        assert_eq!(publics(&loaded), vec![good.public_key.clone()]);

        fs::remove_file(tmp.path().join("fam-primary.age.key")).unwrap();
        let none = load_tenant_identities(&conn, tmp.path(), "fam").unwrap();
        assert!(none.identities.is_empty());
        let skipped = none.skipped_list();
        assert!(skipped.contains("fam-stray.age.key"), "{skipped}");

        assert!(
            load_tenant_identities(&conn, &tmp.path().join("absent"), "fam")
                .unwrap()
                .identities
                .is_empty(),
            "a keys directory that does not exist holds no keys"
        );

        // Root reads a 0o000 directory anyway: nothing to refuse there.
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let locked = tmp.path().join("locked");
        fs::create_dir(&locked).unwrap();
        generate_and_save(&locked, "fam", "primary").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let got = load_tenant_identities(&conn, &locked, "fam");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        let err = got.map(|v| v.identities.len()).unwrap_err().to_string();
        assert!(err.contains(&*locked.to_string_lossy()), "{err}");
    }

    /// Positive control, ported from the old loader: every rotation's key
    /// files are the tenant's own, including aliases that contain `-`.
    #[test]
    fn load_tenant_identities_finds_every_rotated_key() {
        let tmp = TempDir::new().unwrap();
        generate_and_save(tmp.path(), "alice", "primary").unwrap();
        generate_and_save(tmp.path(), "alice", "backup").unwrap();
        generate_and_save(tmp.path(), "alice", "rotated-primary-2").unwrap();
        generate_and_save(tmp.path(), "bob", "primary").unwrap();
        let conn = catalog(&["op", "alice", "bob"], &[]);

        assert_eq!(
            load_tenant_identities(&conn, tmp.path(), "alice")
                .unwrap()
                .identities
                .len(),
            3
        );
        assert!(load_tenant_identities(&conn, tmp.path(), "nobody")
            .unwrap()
            .identities
            .is_empty());
    }

    // --- each key file against its row (C-1) --------------------------------

    /// The findings where every key has a tape sealed to it.
    fn findings(
        conn: &rusqlite::Connection,
        paths: &crate::config::TapectlPaths,
    ) -> Result<Vec<KeyFileFinding>> {
        key_file_findings(conn, &paths.keys_dir, &paths.keys_shown(), &|_| true)
    }

    /// A home with an operator, one public key imported for it, and the
    /// escrow recipient.
    fn home_with_keys(tmp: &TempDir) -> (rusqlite::Connection, crate::config::TapectlPaths, i64) {
        let paths = crate::config::TapectlPaths::new(tmp.path().join("home"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open(&paths.db_file).unwrap();
        let op = crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        for (alias, escrow) in [("op-friend", false), ("op-escrow", true)] {
            let kp = generate_keypair();
            let (print, key) = (&kp.fingerprint, &kp.public_key);
            if escrow {
                crate::db::queries::insert_escrow_key(&conn, op, alias, print, key, None).unwrap();
            } else {
                let file = tmp.path().join("friend.age.pub");
                save_public_key(&file, key).unwrap();
                crate::cli::key::run(
                    &conn,
                    &paths,
                    &crate::cli::key::KeyCommands::Import {
                        tenant: Some("op".into()),
                        alias: Some("friend".into()),
                        path: file.display().to_string(),
                        key_type: "primary".into(),
                        escrow: false,
                        reactivate: false,
                    },
                    crate::cli::Globals::default(),
                )
                .unwrap();
            }
        }
        assert!(
            findings(&conn, &paths).unwrap().is_empty(),
            "the keys as they were made"
        );
        (conn, paths, op)
    }

    /// The file of another key in the place of one the catalog records: the
    /// one finding graded wrong, active or not.
    #[test]
    fn a_key_file_that_is_another_key_is_named() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, _) = home_with_keys(&tmp);
        let (_, primary) = key_paths(&paths.keys_dir, "op", "primary");
        let (_, backup) = key_paths(&paths.keys_dir, "op", "backup");
        fs::copy(&backup, &primary).unwrap();
        let found = findings(&conn, &paths).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].wrong);
        assert_eq!(found[0].alias, "op-primary");
        assert!(
            found[0].message.contains(
                "keys/op-primary.age.key is not the key the catalog records as \"op-primary\""
            ),
            "{found:?}"
        );
        assert!(found[0].action.contains("runbook C"), "{found:?}");
        // Read as what it is, and no private half is told.
        assert!(!format!("{found:?}").contains("AGE-SECRET-KEY"));

        // One that cannot be read is a warning with its reason.
        fs::write(&primary, "not a key\n").unwrap();
        let found = findings(&conn, &paths).unwrap();
        assert_eq!((found.len(), found[0].wrong), (1, false), "{found:?}");
        assert!(
            found[0].message.contains("holds no secret key"),
            "{found:?}"
        );
    }

    /// The same finding in a split layout names the file by its whole path;
    /// a single folder keeps `keys/`.
    #[test]
    fn a_key_file_of_a_split_layout_is_named_by_its_path() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, _) = home_with_keys(&tmp);
        let (_, primary) = key_paths(&paths.keys_dir, "op", "primary");
        fs::write(&primary, "not a key\n").unwrap();
        let split = crate::config::TapectlPaths::with_layout(
            tmp.path().join("etc/config.toml"),
            &crate::config::PathsConfig {
                state: Some(paths.home.clone()),
                logs: None,
            },
        );
        assert_eq!(split.keys_dir, paths.keys_dir);
        for (at, named) in [
            (&paths, "keys/op-primary.age.key".to_string()),
            (&split, primary.display().to_string()),
        ] {
            let found = findings(&conn, at).unwrap();
            let begins = format!("the key file {named} cannot be read");
            assert!(found[0].message.starts_with(&begins), "{found:?}");
        }
    }

    /// A private half this host wrote and no longer has: a warning, in other
    /// words for a key no longer active. A row that does not say (from
    /// before 2.5.0) is no finding.
    #[test]
    fn a_missing_private_half_is_named() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, _) = home_with_keys(&tmp);
        for alias in ["primary", "backup"] {
            fs::remove_file(key_paths(&paths.keys_dir, "op", alias).1).unwrap();
        }
        conn.execute(
            "UPDATE encryption_keys SET is_active = 0 WHERE alias = 'op-backup'",
            [],
        )
        .unwrap();
        let found = findings(&conn, &paths).unwrap();
        let said: Vec<_> = found.iter().map(|f| (f.alias.as_str(), f.wrong)).collect();
        assert_eq!(said, [("op-backup", false), ("op-primary", false)]);
        assert!(
            found[0].message.contains("a key no longer active"),
            "{found:?}"
        );
        assert!(
            found[1]
                .message
                .contains("the private half of \"op-primary\" is not on this host"),
            "{found:?}"
        );
        // A key rotated out that no tape in service is sealed to opens
        // nothing: `key rotate` is the way out of a private half that is
        // gone (runbook C, step 9), whatever its file is now.
        let nothing = |_: &str| false;
        let said = key_file_findings(&conn, &paths.keys_dir, "keys", &nothing).unwrap();
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0].alias, "op-primary");
        assert!(said[0].action.contains("`tapectl key rotate --tenant op`"));
        conn.execute("UPDATE encryption_keys SET secret_on_host = NULL", [])
            .unwrap();
        assert!(findings(&conn, &paths).unwrap().is_empty());
    }

    /// `key import` is given a public key alone: its private half was never
    /// here. A file put there later is still compared.
    #[test]
    fn an_imported_public_key_is_not() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, _) = home_with_keys(&tmp);
        let on_host = |alias: &str| -> Option<bool> {
            conn.query_row(
                "SELECT secret_on_host FROM encryption_keys WHERE alias = ?1",
                [alias],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(on_host("op-friend"), Some(false));
        assert_eq!(on_host("op-primary"), Some(true));
        let (_, friend) = key_paths(&paths.keys_dir, "op", "friend");
        fs::copy(key_paths(&paths.keys_dir, "op", "primary").1, &friend).unwrap();
        let found = findings(&conn, &paths).unwrap();
        assert_eq!((found.len(), found[0].wrong), (1, true), "{found:?}");
    }

    /// The escrow secret is on paper: no file is looked for, even where the
    /// row did not say so.
    #[test]
    fn the_escrow_row_is_not() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, _) = home_with_keys(&tmp);
        conn.execute(
            "UPDATE encryption_keys SET secret_on_host = 1 WHERE is_escrow = 1",
            [],
        )
        .unwrap();
        assert!(findings(&conn, &paths).unwrap().is_empty());
    }

    /// A backup of schema 1 has no `secret_on_host`: its files are still
    /// compared, and a missing one is not judged.
    #[test]
    fn a_catalog_of_schema_1_is_read_too() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, _) = home_with_keys(&tmp);
        conn.execute_batch("ALTER TABLE encryption_keys DROP COLUMN secret_on_host")
            .unwrap();
        let (_, primary) = key_paths(&paths.keys_dir, "op", "primary");
        fs::remove_file(&primary).unwrap();
        assert!(findings(&conn, &paths).unwrap().is_empty());
        fs::copy(key_paths(&paths.keys_dir, "op", "backup").1, &primary).unwrap();
        assert_eq!(findings(&conn, &paths).unwrap().len(), 1);
    }
}
