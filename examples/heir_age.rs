//! A stand-in for the `age` command line, for the heir's script's tests
//! (`tests/heir_restore.rs`; the plan's T4.10).
//!
//! RESTORE.sh runs `age -d -i KEYFILE [-i KEYFILE ...] < FILE > OUT`. CI has
//! no `age` program, and the tape under test must hold what staging wrote, so
//! this is built from the `age` crate the library itself encrypts with, and
//! takes the arguments the script gives the real one. It says what the real
//! `age` says where the script reads it: `no identity matched any of the
//! file's recipients` when no key opens the file, and any other complaint,
//! after the plaintext so far has been written, when a chunk of the payload
//! does not authenticate. A test fixture: no production command carries it.
//!
//! It reads both kinds of native identity, as Go `age` 1.3 and later does:
//! post-quantum (`AGE-SECRET-KEY-PQ-1…`, mlkem768x25519) and X25519
//! (`AGE-SECRET-KEY-1…`), each line by its prefix (ADR-0012 item 336).
//!
//! A key file it cannot read is refused as Go `age` 1.3.2 refuses one, in the
//! same frame, before any input is read: `reading "F": failed to read "F":
//! error at line N: unknown identity type` for a line that is neither prefix
//! (in capitals), `apparent recipient found in identities file` for a public
//! key (`age1…`), `no identities found` for a file with no key line, and
//! `malformed secret key: …` (the crate's own words after it, where Go says
//! `invalid checksum` or `mixed case`) for a key line whose data does not
//! parse. Like Go `age`, it skips empty lines and `#` comments, takes a line
//! ending in CR as the line before it, and trims nothing else.
//!
//! `heir_age --version` prints `v1.3.2`, as Go `age` 1.3.2 does: RESTORE.sh
//! asks it before it reads a tape that requires `mlkem768x25519`, and refuses
//! an age older than 1.3. A test that wants another answer puts a wrapper in
//! front of this one that answers `--version` itself.

use std::io::{self, Read, Write};
use std::process::ExitCode;

use tapectl::crypto::identity::{AnyIdentity, PQ_IDENTITY_PREFIX, X25519_IDENTITY_PREFIX};

fn main() -> ExitCode {
    let mut identity_files: Vec<String> = Vec::new();
    let mut input: Option<String> = None;
    let mut decrypt = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" => {
                println!("v1.3.2");
                return ExitCode::SUCCESS;
            }
            "-d" | "--decrypt" => decrypt = true,
            "-i" | "--identity" => match args.next() {
                Some(file) => identity_files.push(file),
                None => return fail("-i needs a file"),
            },
            other if other.starts_with('-') && other != "-" => {
                return fail(&format!("unknown flag {other}"));
            }
            other => input = Some(other.to_string()),
        }
    }
    if !decrypt {
        return fail("only -d is built");
    }
    let mut identities: Vec<AnyIdentity> = Vec::new();
    for file in &identity_files {
        // Go age's own frame for a key file it cannot read (%q of the name).
        let frame = format!("reading {file:?}: failed to read {file:?}");
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) => return fail(&format!("{frame}: {e}")),
        };
        let before = identities.len();
        for (n, line) in text.lines().enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let at = format!("{frame}: error at line {}", n + 1);
            // Each line by its prefix, as Go age 1.3 reads it.
            let parsed: Result<AnyIdentity, String> = if line.starts_with(PQ_IDENTITY_PREFIX) {
                line.parse::<age::pq::Identity>()
                    .map(Into::into)
                    .map_err(|e| format!("malformed secret key: {e}"))
            } else if line.starts_with(X25519_IDENTITY_PREFIX) {
                line.parse::<age::x25519::Identity>()
                    .map(Into::into)
                    .map_err(|e| format!("malformed secret key: {e}"))
            } else if line.starts_with("age1") {
                Err("apparent recipient found in identities file".to_string())
            } else {
                Err("unknown identity type".to_string())
            };
            match parsed {
                Ok(i) => identities.push(i),
                Err(e) => return fail(&format!("{at}: {e}")),
            }
        }
        if identities.len() == before {
            return fail(&format!("{frame}: no identities found"));
        }
    }
    let reader: Box<dyn Read> = match input.as_deref() {
        None | Some("-") => Box::new(io::stdin().lock()),
        Some(path) => match std::fs::File::open(path) {
            Ok(f) => Box::new(f),
            Err(e) => return fail(&format!("failed to open {path}: {e}")),
        },
    };
    let decryptor = match age::Decryptor::new(reader) {
        Ok(d) => d,
        Err(e) => return fail(&format!("failed to read header: {e}")),
    };
    let mut payload = match decryptor.decrypt(identities.iter().map(|i| i as &dyn age::Identity)) {
        Ok(p) => p,
        Err(age::DecryptError::NoMatchingKeys) => {
            return fail("no identity matched any of the file's recipients");
        }
        Err(e) => return fail(&format!("failed to decrypt: {e}")),
    };
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match payload.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.write_all(&buf[..n]).is_err() {
                    return fail("failed to write output");
                }
            }
            Err(e) => {
                let _ = out.flush();
                return fail(&format!(
                    "failed to decrypt and authenticate payload chunk: {e}"
                ));
            }
        }
    }
    if out.flush().is_err() {
        return fail("failed to write output");
    }
    ExitCode::SUCCESS
}

fn fail(message: &str) -> ExitCode {
    eprintln!("age: error: {message}");
    ExitCode::FAILURE
}
