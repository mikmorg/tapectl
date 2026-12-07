//! Key custody at the command line (issue #350): what `key list`, `key
//! import` and `db backup --include-keys` tell the operator, driven through
//! the real binary against a throwaway `HOME` — never the operator's real
//! `~/.tapectl`.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

/// The operator tenant every test here initialises.
const OP: &str = "op";

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("failed to spawn tapectl binary")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn ok(home: &Path, args: &[&str]) -> Output {
    let o = run(home, args);
    assert!(
        o.status.success(),
        "`tapectl {}` failed\nstdout: {}\nstderr: {}",
        args.join(" "),
        stdout(&o),
        stderr(&o)
    );
    o
}

/// `init` with the default escrow identity (ADR-0005), so the operator
/// tenant carries the escrow row.
fn init_home() -> TempDir {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init", "--operator", OP]);
    home
}

/// A borderless table row's cells: runs of two or more spaces divide them.
fn columns(line: &str) -> Vec<&str> {
    line.split("  ")
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect()
}

// ── #350(c): the escrow key is labelled escrow, not `primary` ──

/// The escrow row is stored with `key_type = 'primary'`: migration 001's
/// `CHECK(key_type IN ('primary','backup'))` has no room for `'escrow'` and
/// migration 003 added `is_escrow` without touching that CHECK. `key list`
/// printed the stored column verbatim, so the one key that is a recipient of
/// every tape showed up as an ordinary `primary`. The `KeyRow` JSON pin in
/// `src/cli/key.rs` that expects `"escrow"` is a synthetic row — it was never
/// fed a real escrow row, and `key list --json` does not use `KeyRow`.
#[test]
fn key_list_labels_the_escrow_key_as_escrow_in_the_table_and_in_json() {
    let home = init_home();

    let table = stdout(&ok(home.path(), &["key", "list", "--tenant", OP]));
    let escrow_line = table
        .lines()
        .find(|l| l.contains(&format!("{OP}-escrow")))
        .unwrap_or_else(|| panic!("no escrow row in the table:\n{table}"));
    // Alias  Type  Active  Escrow  Fingerprint  Created: a borderless table
    // (1.9.0), its columns two or more spaces apart.
    let cells = columns(escrow_line);
    assert_eq!(
        cells.get(1).copied(),
        Some("escrow"),
        "the Type column of the escrow row must say escrow: {escrow_line:?}"
    );
    // Positive control: the operator's own ordinary key keeps its type.
    let primary_line = table
        .lines()
        .find(|l| l.contains(&format!("{OP}-primary")))
        .unwrap_or_else(|| panic!("no primary row in the table:\n{table}"));
    let cells = columns(primary_line);
    assert_eq!(cells.get(1).copied(), Some("primary"), "{primary_line:?}");

    let json: serde_json::Value = serde_json::from_str(&stdout(&ok(
        home.path(),
        &["--json", "key", "list", "--tenant", OP],
    )))
    .expect("key list --json must print JSON");
    let rows = json.as_array().expect("an array of keys");
    let escrow = rows
        .iter()
        .find(|r| r["is_escrow"] == serde_json::json!(true))
        .unwrap_or_else(|| panic!("no is_escrow row in --json: {json}"));
    assert_eq!(escrow["key_type"], "escrow", "{escrow}");
    let ordinary = rows
        .iter()
        .find(|r| r["alias"] == format!("{OP}-primary"))
        .unwrap_or_else(|| panic!("no {OP}-primary row in --json: {json}"));
    assert_eq!(ordinary["key_type"], "primary", "{ordinary}");
}

// ── #350(b): `key import` of a key the catalog already has ──

/// `init` plus a tenant `family` with its two auto-generated keys.
fn init_home_with_family() -> TempDir {
    let home = init_home();
    ok(home.path(), &["tenant", "add", "family"]);
    home
}

fn pub_file(home: &Path, alias: &str) -> String {
    home.join(".tapectl")
        .join("keys")
        .join(format!("{alias}.age.pub"))
        .to_str()
        .unwrap()
        .to_string()
}

/// A public key the catalog has never seen, in a file of its own.
fn fresh_pub_file(dir: &Path, name: &str) -> String {
    let kp = tapectl::crypto::keys::generate_keypair();
    let path = dir.join(name);
    std::fs::write(&path, format!("{}\n", kp.public_key)).unwrap();
    path.to_str().unwrap().to_string()
}

fn refused(home: &Path, args: &[&str]) -> String {
    let o = run(home, args);
    assert!(
        !o.status.success(),
        "`tapectl {}` should have been refused\nstdout: {}",
        args.join(" "),
        stdout(&o)
    );
    let err = stderr(&o);
    assert!(
        !err.contains("UNIQUE constraint"),
        "`tapectl {}` leaked a raw SQLite error: {err}",
        args.join(" ")
    );
    err
}

fn key_row(home: &Path, tenant: &str, alias: &str) -> serde_json::Value {
    let json: serde_json::Value = serde_json::from_str(&stdout(&ok(
        home,
        &["--json", "key", "list", "--tenant", tenant],
    )))
    .unwrap();
    json.as_array()
        .unwrap()
        .iter()
        .find(|r| r["alias"] == alias)
        .unwrap_or_else(|| panic!("no key {alias} in {json}"))
        .clone()
}

/// S-4 (#613): a tenant key whose text starts `age1` but is not an age
/// recipient is refused at import, by name, dry run and `--reactivate`
/// included, and nothing is stored; tapectl's encrypt path could never have
/// used it. A real recipient still imports (the control).
#[test]
fn import_refuses_a_key_that_is_not_an_age_recipient_by_name() {
    let home = init_home_with_family();
    let h = home.path();
    let good = tapectl::crypto::keys::generate_keypair().public_key;
    let mut chars: Vec<char> = good.chars().collect();
    let last = chars.len() - 1;
    chars[last] = if chars[last] == 'q' { 'p' } else { 'q' };
    let one_changed: String = chars.into_iter().collect();
    for (what, bad) in [
        ("one character changed", one_changed.clone()),
        ("too long", format!("age1{}", "q".repeat(65))),
        ("only the prefix", "age1".to_string()),
    ] {
        let path = h.join("bad.pub");
        std::fs::write(&path, format!("{bad}\n")).unwrap();
        let path = path.to_str().unwrap();
        for prefix in [&[][..], &["--dry-run"][..]] {
            let mut args: Vec<&str> = prefix.to_vec();
            args.extend([
                "key", "import", "--tenant", "family", "--alias", "bad", path,
            ]);
            let err = refused(h, &args);
            assert!(err.contains("not an age recipient"), "{what}: {err}");
            // Item 336: a post-quantum key is 1959 characters, so the
            // refusal names it shortened, never whole.
            let shown = tapectl::crypto::recipient::shorten(&bad);
            assert!(
                err.contains(&shown),
                "{what}: the refusal names the key: {err}"
            );
            if bad.len() > tapectl::crypto::recipient::SHOWN_KEY_CHARS {
                assert!(!err.contains(&bad), "{what}: never whole: {err}");
            }
            assert!(err.contains(path), "{what}: and its file: {err}");
        }
        let err = refused(
            h,
            &["key", "import", "--tenant", "family", "--reactivate", path],
        );
        assert!(err.contains("not an age recipient"), "{what}: {err}");
    }
    let json: serde_json::Value = serde_json::from_str(&stdout(&ok(
        h,
        &["--json", "key", "list", "--tenant", "family"],
    )))
    .unwrap();
    assert!(
        json.as_array()
            .unwrap()
            .iter()
            .all(|r| r["alias"] != "family-bad"),
        "nothing was stored: {json}"
    );

    // Items 336 and 337: an X25519 public key is refused as one, by name,
    // with a post-quantum key as the remedy (not the fresh start: anyone can
    // make an X25519 key today), and nothing is stored.
    #[allow(deprecated)] // an X25519 key on purpose, to be refused
    let x25519 = age::x25519::Identity::generate().to_public().to_string();
    let path = h.join("x25519.pub");
    std::fs::write(&path, format!("{x25519}\n")).unwrap();
    let err = refused(
        h,
        &[
            "key",
            "import",
            "--tenant",
            "family",
            "--alias",
            "old",
            path.to_str().unwrap(),
        ],
    );
    assert!(
        err.contains("is an X25519 recipient")
            && err.contains("age-keygen -pq")
            && err.contains("ADR-0012 items 336 and 337")
            && !err.contains("made before 2.2.0"),
        "{err}"
    );
    let json: serde_json::Value = serde_json::from_str(&stdout(&ok(
        h,
        &["--json", "key", "list", "--tenant", "family"],
    )))
    .unwrap();
    assert!(
        json.as_array()
            .unwrap()
            .iter()
            .all(|r| r["alias"] != "family-old"),
        "nothing was stored: {json}"
    );

    // The control: a real recipient imports.
    let new_pub = fresh_pub_file(h, "new.pub");
    ok(
        h,
        &[
            "key", "import", "--tenant", "family", "--alias", "good", &new_pub,
        ],
    );
    assert_eq!(key_row(h, "family", "family-good")["is_active"], true);
}

/// Re-importing a key that is already registered and active used to fail
/// with `UNIQUE constraint failed: encryption_keys.fingerprint`. Now it says
/// which key it already is, dry run included; and an alias that is taken by
/// a DIFFERENT key says so too, instead of the other raw UNIQUE error.
#[test]
fn importing_an_already_registered_key_says_so_plainly() {
    let home = init_home_with_family();
    let h = home.path();
    let family_pub = pub_file(h, "family-primary");

    for dry in [false, true] {
        let mut args = vec![];
        if dry {
            args.push("--dry-run");
        }
        args.extend([
            "key",
            "import",
            "--tenant",
            "family",
            "--alias",
            "again",
            &family_pub,
        ]);
        let err = refused(h, &args);
        assert!(
            err.contains("already in the catalog as \"family-primary\"") && err.contains("active"),
            "dry_run={dry}: the refusal must name the key and its state: {err}"
        );
    }

    // Positive control: a key the catalog does not have imports fine.
    let new_pub = fresh_pub_file(h, "new.pub");
    ok(
        h,
        &[
            "key", "import", "--tenant", "family", "--alias", "laptop", &new_pub,
        ],
    );
    assert_eq!(key_row(h, "family", "family-laptop")["is_active"], true);

    // A different key under a taken alias.
    let other_pub = fresh_pub_file(h, "other.pub");
    let err = refused(
        h,
        &[
            "key", "import", "--tenant", "family", "--alias", "laptop", &other_pub,
        ],
    );
    assert!(err.contains("family-laptop"), "{err}");
}

/// `key rotate` deactivates every ordinary key of the tenant — including a
/// recipient someone else holds the secret for. Re-importing that recipient
/// used to be a raw UNIQUE error with no way back. Now the refusal says it
/// is deactivated and names `--reactivate`, which is the explicit way back.
#[test]
fn a_deactivated_key_is_named_and_reactivated_only_with_the_flag() {
    let home = init_home_with_family();
    let h = home.path();
    let family_pub = pub_file(h, "family-primary");
    ok(h, &["key", "rotate", "--tenant", "family"]);
    assert_eq!(key_row(h, "family", "family-primary")["is_active"], false);

    let err = refused(
        h,
        &[
            "key",
            "import",
            "--tenant",
            "family",
            "--alias",
            "readd",
            &family_pub,
        ],
    );
    assert!(
        err.contains("already in the catalog as \"family-primary\"")
            && err.contains("deactivated")
            && err.contains("--reactivate"),
        "the refusal must say the key is deactivated and how to bring it back: {err}"
    );

    // --alias naming a different key than the one this public key is.
    let err = refused(
        h,
        &[
            "key",
            "import",
            "--tenant",
            "family",
            "--alias",
            "readd",
            "--reactivate",
            &family_pub,
        ],
    );
    assert!(err.contains("family-primary"), "{err}");

    // Dry run previews and changes nothing.
    let out = stdout(&ok(
        h,
        &[
            "--dry-run",
            "key",
            "import",
            "--tenant",
            "family",
            "--reactivate",
            &family_pub,
        ],
    ));
    assert!(out.contains("would reactivate"), "{out}");
    assert_eq!(key_row(h, "family", "family-primary")["is_active"], false);

    let out = stdout(&ok(
        h,
        &[
            "key",
            "import",
            "--tenant",
            "family",
            "--reactivate",
            &family_pub,
        ],
    ));
    assert!(
        out.contains("family-primary") && out.contains("reactivated"),
        "{out}"
    );
    assert_eq!(key_row(h, "family", "family-primary")["is_active"], true);

    // Once active, there is nothing left to reactivate.
    let err = refused(
        h,
        &[
            "key",
            "import",
            "--tenant",
            "family",
            "--reactivate",
            &family_pub,
        ],
    );
    assert!(err.contains("active"), "{err}");
}

/// The keys `--reactivate` must never touch: the escrow identity (a
/// recipient of every write already, ADR-0005), another tenant's key (one key
/// belongs to one tenant), and a key the catalog has never seen.
#[test]
fn import_refuses_the_escrow_key_another_tenants_key_and_reactivating_an_unknown_key() {
    let home = init_home_with_family();
    let h = home.path();
    let escrow_pub = pub_file(h, &format!("{OP}-escrow"));
    let family_pub = pub_file(h, "family-primary");

    for extra in [None, Some("--reactivate")] {
        let mut args = vec!["key", "import", "--tenant", "family", "--alias", "esc"];
        args.extend(extra);
        args.push(&escrow_pub);
        let err = refused(h, &args);
        assert!(err.contains("escrow"), "{extra:?}: {err}");

        let mut args = vec!["key", "import", "--tenant", OP, "--alias", "fam"];
        args.extend(extra);
        args.push(&family_pub);
        let err = refused(h, &args);
        assert!(
            err.contains("tenant \"family\""),
            "{extra:?}: must name the tenant that owns the key: {err}"
        );
    }

    let new_pub = fresh_pub_file(h, "unknown.pub");
    let err = refused(
        h,
        &[
            "key",
            "import",
            "--tenant",
            "family",
            "--reactivate",
            &new_pub,
        ],
    );
    assert!(err.contains("not in the catalog"), "{err}");
}

/// `--reactivate` keeps the key exactly as it was registered, and `--escrow`
/// registers the escrow identity — neither has a key type to set, so both
/// used to accept `--key-type` and silently drop it. An input the command
/// would ignore is refused by name, and nothing changes.
#[test]
fn key_type_is_refused_where_the_command_would_ignore_it() {
    let home = init_home_with_family();
    let h = home.path();
    let family_pub = pub_file(h, "family-primary");
    ok(h, &["key", "rotate", "--tenant", "family"]);

    let err = refused(
        h,
        &[
            "key",
            "import",
            "--tenant",
            "family",
            "--reactivate",
            "--key-type",
            "backup",
            &family_pub,
        ],
    );
    assert!(
        err.contains("--key-type") && err.contains("--reactivate"),
        "the refusal must name the ignored flag: {err}"
    );
    assert_eq!(key_row(h, "family", "family-primary")["is_active"], false);

    let fresh = fresh_pub_file(h, "escrow-candidate.pub");
    let err = refused(
        h,
        &["key", "import", "--escrow", "--key-type", "backup", &fresh],
    );
    assert!(
        err.contains("--key-type") && err.contains("--escrow"),
        "the refusal must name the ignored flag: {err}"
    );
    // `key generate --escrow` has the same shape.
    let err = refused(h, &["key", "generate", "--escrow", "--key-type", "backup"]);
    assert!(
        err.contains("--key-type") && err.contains("--escrow"),
        "the refusal must name the ignored flag: {err}"
    );

    // Positive control: --key-type is still honoured by a plain import.
    let new_pub = fresh_pub_file(h, "laptop.pub");
    ok(
        h,
        &[
            "key",
            "import",
            "--tenant",
            "family",
            "--alias",
            "laptop",
            "--key-type",
            "backup",
            &new_pub,
        ],
    );
    assert_eq!(key_row(h, "family", "family-laptop")["key_type"], "backup");
}

// ── #350(a): `db backup … [--include-keys]` ──

/// A `--to` whose directory does not exist used to reach SQLite and come
/// back as a bare `unable to open database file`. It is refused by name —
/// dry run included — and nothing is created: a mistyped or unmounted
/// destination must not silently grow a directory tree.
#[test]
fn db_backup_refuses_a_missing_destination_directory_by_name() {
    let home = init_home();
    let h = home.path();
    let missing = h.join("not-mounted").join("usb");
    let dest = missing.join("tapectl.db");

    for dry in [false, true] {
        let mut args = vec![];
        if dry {
            args.push("--dry-run");
        }
        args.extend(["db", "backup", dest.to_str().unwrap(), "--include-keys"]);
        let err = refused(h, &args);
        assert!(
            err.contains(missing.to_str().unwrap()) && err.contains("does not exist"),
            "dry_run={dry}: the refusal must name the missing directory: {err}"
        );
        assert!(!err.contains("unable to open database file"), "{err}");
        assert!(
            !h.join("not-mounted").exists(),
            "the refusal created a directory"
        );
    }
}

/// With `--include-keys` the private keys land in `<dest minus extension>.keys/`
/// (`tapectl.db` → `tapectl.keys/`) — the layout every existing backup
/// already has. The command used to report only "database and keys backed
/// up to <dest>", leaving the operator to guess where the SECRET half went.
/// It now names that directory, in text and in `--json` (`keys_dir`).
#[test]
fn db_backup_names_the_directory_the_private_keys_were_copied_to() {
    let home = init_home();
    let h = home.path();
    let dest_dir = h.join("backups");
    std::fs::create_dir(&dest_dir).unwrap();

    let dest = dest_dir.join("tapectl.db");
    let keys_dir = dest_dir.join("tapectl.keys");
    let out = stdout(&ok(
        h,
        &["db", "backup", dest.to_str().unwrap(), "--include-keys"],
    ));
    assert!(
        keys_dir.join(format!("{OP}-primary.age.key")).is_file(),
        "the keys must be in {}",
        keys_dir.display()
    );
    assert!(
        out.contains(keys_dir.to_str().unwrap()),
        "the output must name the keys directory {}: {out}",
        keys_dir.display()
    );

    let dest2 = dest_dir.join("second.db");
    let json: serde_json::Value = serde_json::from_str(&stdout(&ok(
        h,
        &[
            "--json",
            "db",
            "backup",
            dest2.to_str().unwrap(),
            "--include-keys",
        ],
    )))
    .unwrap();
    assert_eq!(
        json["keys_dir"],
        dest_dir.join("second.keys").to_str().unwrap(),
        "{json}"
    );

    // Positive control: without the flag there is no keys directory to name.
    let dest3 = dest_dir.join("third.db");
    let json: serde_json::Value = serde_json::from_str(&stdout(&ok(
        h,
        &["--json", "db", "backup", dest3.to_str().unwrap()],
    )))
    .unwrap();
    assert_eq!(json["keys_dir"], serde_json::Value::Null, "{json}");
    assert!(!dest_dir.join("third.keys").exists());
}

/// `--to x.keys --include-keys` would put the database file and the key
/// directory at the same path. Refused up front, naming both.
#[test]
fn db_backup_refuses_a_destination_that_is_its_own_keys_directory() {
    let home = init_home();
    let h = home.path();
    let dest = h.join("backup.keys");
    let err = refused(
        h,
        &["db", "backup", dest.to_str().unwrap(), "--include-keys"],
    );
    assert!(err.contains(dest.to_str().unwrap()), "{err}");
    assert!(!dest.exists(), "the refusal must not have written anything");
}

/// `db backup /mnt/usb` — a directory, the natural thing to type — came back
/// as `unable to open database file` (#350), then as a refusal naming a file
/// to use. From 1.9.0 (ADR-0012 item 210, OQ20) a directory gets the
/// scheduled backup's dated name, `tapectl-YYYYmmddTHHMMSSZ.db`, which the
/// output names; and a file that exists is refused, never overwritten.
#[test]
fn db_backup_into_a_directory_writes_the_dated_file_and_never_overwrites() {
    let home = init_home();
    let h = home.path();
    let usb = h.join("usb");
    std::fs::create_dir(&usb).unwrap();
    let json: serde_json::Value = serde_json::from_str(&stdout(&ok(
        h,
        &["--json", "db", "backup", usb.to_str().unwrap()],
    )))
    .unwrap();
    let written: Vec<std::path::PathBuf> = std::fs::read_dir(&usb)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(written.len(), 1, "one file: {written:?}");
    let name = written[0].file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("tapectl-")
            && name.ends_with("Z.db")
            && name.len() == "tapectl-YYYYmmddTHHMMSSZ.db".len(),
        "{name}"
    );
    assert_eq!(json["backup"], written[0].to_str().unwrap(), "{json}");

    let before = std::fs::read(&written[0]).unwrap();
    let err = refused(h, &["db", "backup", written[0].to_str().unwrap()]);
    assert!(
        err.contains(&format!(
            "{} exists: name another file",
            written[0].display()
        )),
        "{err}"
    );
    assert_eq!(
        std::fs::read(&written[0]).unwrap(),
        before,
        "not overwritten"
    );
}
