//! A secret key given where the path of a key file belongs (review 18 K3):
//! refused by every command that takes one, and in no output, no `--json`, no
//! session log and no `status`; and `status` does not read one aloud out of a
//! log that an older tapectl let it into.

#[path = "common/cli.rs"]
mod cli;
use cli::{init_home, ok, run, shown};

/// What is unmistakably the secret: its body, in either case.
fn holds(text: &str, secret: &str) -> bool {
    let body = secret.rsplit("PQ-1").next().unwrap();
    text.to_ascii_uppercase().contains(body)
}

#[test]
fn no_command_repeats_a_secret_given_as_a_path() {
    let temp = init_home(&["--operator", "op"]);
    let home = temp.path();
    let secret = tapectl::crypto::keys::generate_keypair().secret_key.clone();
    let secret = secret.as_str();
    let to = home.join("out");
    let to = to.to_str().unwrap();
    let dev = "/dev/null";
    let anew = home.join("anew");
    let anew = anew.to_str().unwrap();
    for args in [
        &[
            "restore", "unit", "u", "--from", "L", "--device", dev, "--to", to, "--key", secret,
        ][..],
        &[
            "restore", "volume", "L", "--device", dev, "--to", to, "--key", secret,
        ],
        &[
            "restore", "file", "u", "f", "--from", "L", "--device", dev, "--to", to, "--key",
            secret,
        ],
        &[
            "catalog",
            "rebuild",
            "--from-volume",
            "--device",
            dev,
            "--key",
            secret,
        ],
        &["tenant", "add", "kin", "--adopt-key", secret],
        &["key", "import", "--tenant", "op", "--alias", "a", secret],
        &["key", "import", "--escrow", secret],
        &["--home", anew, "init", "--operator-key", secret],
        &["--home", anew, "init", "--escrow-public-key", secret],
    ] {
        for json in [false, true] {
            let args = [if json { &["--json"][..] } else { &[] }, args].concat();
            let out = run(home, &args);
            let said = shown(&out);
            assert_eq!(out.status.code(), Some(2), "{:?}", &args[..3]);
            assert!(!holds(&said, secret), "{:?} repeats it", &args[..3]);
            // This home has its escrow, which refuses another before any key
            // is looked at.
            if args.contains(&"--escrow") {
                assert!(said.contains("exactly one permanent escrow"), "{said}");
                continue;
            }
            assert!(said.contains("that is a secret key"), "{said}");
            assert!(said.contains("Treat that key as seen"), "{said}");
        }
    }
    let logs = home.join(".tapectl/logs");
    let mut read = 0;
    for log in std::fs::read_dir(&logs).unwrap() {
        let text = std::fs::read_to_string(log.unwrap().path()).unwrap();
        assert!(!holds(&text, secret), "a session log holds it");
        read += usize::from(text.contains("that is a secret key"));
    }
    assert!(read > 0, "control: a refused restore has its log");

    // A log of a tapectl that did repeat it.
    let old = "20990101T000000Z-restore-unit-u-1.log";
    let some = std::fs::read_dir(&logs)
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .find(|t| t.contains("that is a secret key"))
        .unwrap();
    std::fs::write(
        logs.join(old),
        some.replace(
            "that is a secret key",
            &format!("cannot read {secret}: that is a secret key"),
        ),
    )
    .unwrap();
    for args in [&["status"][..], &["--json", "status"]] {
        let said = shown(&ok(home, args));
        assert!(
            said.contains("AGE-SECRET-KEY-(not shown)"),
            "control: {said}"
        );
        assert!(!holds(&said, secret), "{args:?} reads it aloud");
    }
}
