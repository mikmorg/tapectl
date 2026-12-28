//! KEY-1 (ADR-0012 item 341): the escrow box tells the operator to check the
//! paper copy of the secret with `age-keygen -y | sha256sum`, the secret typed
//! on stdin, never written to a file (`rm` does not scrub it, and a backup may
//! take it first). `init`'s summary line said `age-keygen -y escrow.key |
//! sha256sum` after it, which puts the secret back in a file. It gives the
//! box's stdin form now. (`setup`'s line is held in `tests/setup.rs`.)

use std::process::Command;

use tempfile::TempDir;

#[test]
fn init_names_the_stdin_check_of_the_escrow_secret() {
    let home = TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("init")
        .env("HOME", home.path())
        .env("USER", "friend")
        .env_remove("TAPECTL_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("spawn tapectl");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains(&format!(
            "check it with `{}`, typing the secret without the spaces, then Enter and Ctrl-D",
            tapectl::crypto::heir_age::paper_check_command()
        )),
        "{stdout}"
    );
    assert!(
        !stdout.contains("escrow.key") && !stderr.contains("escrow.key"),
        "no line puts the secret in a file:\n{stdout}\n{stderr}"
    );
}
