//! ADR-0012 item 357 (Q82): four small CLI fixes, through the real binary.

use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
use cli::{ok, run, shown, stderr, stdout};

fn home() -> TempDir {
    let h = TempDir::new().unwrap();
    ok(h.path(), &["init"]);
    h
}

/// U1: `config set --json` is pretty-printed (item 212), one document.
#[test]
fn config_set_json_is_pretty_printed() {
    let h = home();
    let out = ok(h.path(), &["config", "set", "staging.jobs", "3", "--json"]);
    let text = stdout(&out);
    assert!(text.trim().lines().count() > 1, "compact JSON: {text}");
    let v: serde_json::Value = serde_json::from_str(&text).expect("one JSON document");
    assert!(v.get("changed").is_some(), "{text}");
}

/// U3: an unknown `--location` is an error, not "none found" with exit 0;
/// a known one with nothing at it still lists nothing (positive control).
#[test]
fn cartridge_list_refuses_an_unknown_location() {
    let h = home();
    ok(h.path(), &["location", "add", "shed"]);
    let known = ok(h.path(), &["cartridge", "list", "--location", "shed"]);
    assert!(known.status.success());
    let out = run(h.path(), &["cartridge", "list", "--location", "nowhere"]);
    assert!(!out.status.success(), "{}", shown(&out));
    assert!(stderr(&out).contains("nowhere"), "{}", shown(&out));
}

/// Round 8 U1/A2: a padded `--location` is trimmed for the check AND the
/// filter, as `report needs` does; the cartridge at "shed" is listed.
#[test]
fn cartridge_list_trims_a_padded_location() {
    let h = home();
    ok(h.path(), &["location", "add", "shed"]);
    ok(
        h.path(),
        &[
            "cartridge",
            "register",
            "--barcode",
            "A100L6",
            "--generation",
            "LTO-6",
        ],
    );
    ok(h.path(), &["cartridge", "move", "A100L6", "--to", "shed"]);
    for loc in ["shed", " shed "] {
        let out = ok(
            h.path(),
            &["cartridge", "list", "--location", loc, "--json"],
        );
        assert!(stdout(&out).contains("A100L6"), "{loc:?}: {}", shown(&out));
    }
}

/// U3: an unknown `--volume` is an error; with no filter it still lists.
#[test]
fn deposit_list_refuses_an_unknown_volume() {
    let h = home();
    let all = ok(h.path(), &["volume", "deposit", "list"]);
    assert!(all.status.success());
    let out = run(
        h.path(),
        &["volume", "deposit", "list", "--volume", "L6-9999"],
    );
    assert!(!out.status.success(), "{}", shown(&out));
    assert!(
        stderr(&out).contains("L6-9999") || stdout(&out).contains("L6-9999"),
        "{}",
        shown(&out)
    );
}

/// U4: a name with ',' or '=' cannot be registered or renamed to; a plain
/// one can (positive control).
#[test]
fn location_names_refuse_comma_and_equals() {
    let h = home();
    ok(h.path(), &["location", "add", "shed"]);
    for bad in ["a,b", "a=b"] {
        let add = run(h.path(), &["location", "add", bad]);
        assert!(!add.status.success(), "add {bad}: {}", shown(&add));
        let ren = run(h.path(), &["location", "rename", "shed", bad]);
        assert!(!ren.status.success(), "rename {bad}: {}", shown(&ren));
    }
    ok(h.path(), &["location", "rename", "shed", "barn"]);
}

/// U6: the human rename path ends with the `[defaults] copies_at`
/// reminder; `--json` and `--dry-run` do not carry it.
#[test]
fn location_rename_reminds_about_defaults_copies_at() {
    let h = home();
    ok(h.path(), &["location", "add", "shed"]);
    let dry = ok(
        h.path(),
        &["location", "rename", "shed", "barn", "--dry-run"],
    );
    assert!(
        !stdout(&dry).contains("[defaults] copies_at"),
        "{}",
        shown(&dry)
    );
    let out = ok(h.path(), &["location", "rename", "shed", "barn"]);
    assert!(
        stdout(&out).contains("[defaults] copies_at"),
        "{}",
        shown(&out)
    );
    let js = ok(h.path(), &["location", "rename", "barn", "yard", "--json"]);
    assert!(!stdout(&js).contains("copies_at\"") || !stdout(&js).contains("[defaults]"));
    assert!(!stdout(&js).contains("[defaults]"), "{}", shown(&js));
}
