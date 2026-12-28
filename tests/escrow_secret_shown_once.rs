//! The escrow secret goes to the terminal and to no file (2.6.0 T3.4): not to
//! a session log, not to the tracing tee, not to anything in the home. The
//! mark that waits for it on paper is held in `src/setup.rs` and
//! `src/setup/system/steps/keys.rs`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tapectl::crypto::escrow_kit::secret_rows;

/// Whether `text` holds the secret, whole or as any row of the box it is
/// printed in.
fn holds(text: &[u8], secret: &str) -> bool {
    let rows = secret_rows(secret);
    assert!(rows.len() > 1, "a post-quantum secret has several rows");
    std::iter::once(secret)
        .chain(rows.iter().map(|row| row.trim()))
        .any(|needle| text.windows(needle.len()).any(|at| at == needle.as_bytes()))
}

fn files_that_hold(dir: &Path, secret: &str) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| holds(&std::fs::read(path).unwrap(), secret))
        .collect()
}

/// The secret as the box on `stderr` spells it, its spaces taken out.
fn printed_secret(stderr: &str) -> String {
    let start = stderr.find("AGE-SECRET-KEY-PQ-1 ").expect("the box");
    let rows = stderr[start..].lines();
    rows.take_while(|line| !line.trim().is_empty())
        .flat_map(|line| line.split_whitespace())
        .collect()
}

#[test]
fn the_commands_that_mint_leave_the_secret_in_no_file() {
    for commands in [
        &[&["init", "--operator", "friend"][..]][..],
        &[
            &["init", "--operator", "friend", "--no-escrow"],
            &["key", "generate", "--escrow"],
        ],
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let mut stderr = String::new();
        for args in commands {
            let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
                .arg("--home")
                .arg(&home)
                .args(*args)
                .env("HOME", tmp.path())
                .env("RUST_LOG", "trace")
                .stdin(Stdio::null())
                .output()
                .unwrap();
            stderr = String::from_utf8(out.stderr).unwrap();
            assert!(out.status.success(), "{args:?}: {stderr}");
            assert!(!String::from_utf8_lossy(&out.stdout).contains("AGE-SECRET-KEY"));
        }
        let secret = printed_secret(&stderr);
        assert_eq!(files_that_hold(tmp.path(), &secret), [] as [PathBuf; 0]);

        // The control: the scan finds a row of it where there is one.
        let planted = home.join("logs/planted.log");
        std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
        std::fs::write(&planted, format!("x {}\n", secret_rows(&secret)[1])).unwrap();
        assert_eq!(files_that_hold(tmp.path(), &secret), [planted]);
    }
}

/// Were a session log open while the secret is printed, it would still hold
/// none of it: what is copied there is tracing, and the secret is not traced.
#[test]
fn an_open_session_log_does_not_copy_the_secret() {
    let logs = tempfile::tempdir().unwrap();
    let paths = tapectl::config::TapectlPaths::new(logs.path().join("home"));
    paths.ensure_dirs().unwrap();
    let conn = tapectl::db::open(&paths.db_file).unwrap();
    tapectl::tenant::add_tenant(&conn, &paths, "friend", None, true).unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(|| tapectl::progress::SessionLogWriter)
        .finish();
    let secret = tracing::subscriber::with_default(subscriber, || {
        let _session = tapectl::progress::start_session(
            Some(logs.path()),
            "a session",
            tapectl::progress::Display::Off,
            true, // the tee's target, as `main` opens it
        );
        tracing::info!("the control: this line is copied");
        let made = tapectl::cli::key::create_escrow_recipient(&conn, &paths, None).unwrap();
        tapectl::cli::key::print_escrow_secret_warning(
            &made.keypair.public_key,
            &made.keypair.secret_key,
        );
        made.keypair.secret_key.to_string()
    });
    let log = std::fs::read_dir(logs.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "log"))
        .expect("a session log");
    let text = std::fs::read_to_string(log).unwrap();
    assert!(text.contains("this line is copied"), "{text}");
    assert_eq!(files_that_hold(logs.path(), &secret), [] as [PathBuf; 0]);
}
