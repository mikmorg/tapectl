//! A tape harness never works in this host's own archive
//! (docs/design/v2.6-guarantees.md, X1 and G30).
//!
//! The four scripts that write a tape and a home of their own refuse a work
//! home that is production's. `scripts/lib/production-homes.sh` finds
//! production's from the system config, the old pointer and the known places;
//! it is run here for real over files of the test's own. The refusals on a
//! host with an archive and a drive are the coordinator's to prove (leg 5).

use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// The scripts that refuse production's home and then switch it off.
const HARNESSES: [&str; 4] = [
    "lbp-acceptance.sh",
    "shaping-drive-phase.sh",
    "short-seal-acceptance.sh",
    "span-acceptance.sh",
];

fn scripts() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts")
}

fn read(name: &str) -> String {
    std::fs::read_to_string(scripts().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// The scan: each harness sources the library, finds the homes before it
/// checks them, and makes them unreachable. The control: the scan finds the
/// four by what they do, so a fifth has to be added here.
#[test]
fn every_acceptance_script_refuses_production_and_switches_it_off() {
    let mut callers = Vec::new();
    for e in std::fs::read_dir(scripts()).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "sh") {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if read(&name).contains("\nprod_unreachable ") {
                callers.push(name);
            }
        }
    }
    callers.sort();
    assert_eq!(callers, HARNESSES);
    for name in HARNESSES {
        let s = read(name);
        let at = |what: &str| {
            s.find(what)
                .unwrap_or_else(|| panic!("{name} lacks {what:?}"))
        };
        let source = at(". \"$(dirname \"${BASH_SOURCE[0]}\")/lib/production-homes.sh\"\n");
        let find = at("\nprod_homes_find\n");
        let judge = at("\nfor p in \"${PROD_HOMES[@]}\"");
        let off = at("\nprod_unreachable \"$RUN\"\n");
        assert!(source < find && find < judge && judge < off, "{name}");
    }
    // The tape recorder names its home on every call, and refuses the same.
    let s = read("record-recorded-tape.sh");
    assert!(s.contains("\nprod_homes_find\n") && s.contains("\"${PROD_HOMES[@]}\" /etc/tapectl"));
    // Nothing switches one of the two off and leaves the other on.
    let lib = read("lib/production-homes.sh");
    for var in ["TAPECTL_SYSTEM_CONFIG", "TAPECTL_HOME_POINTER"] {
        assert_eq!(
            lib.matches(&format!("export {var}=\"$1/no-")).count(),
            1,
            "{var}"
        );
    }
}

/// What `prod_homes_find` found: its exit status, the homes, and stderr.
fn find(config: &Path, pointer: &Path) -> (Option<i32>, Vec<String>, String) {
    let out = Command::new("bash")
        .arg("-c")
        .arg(
            "set -euo pipefail\n\
             die() { echo \"$*\" >&2; exit 2; }\n\
             . \"$1\"\nPROD_SYSTEM_CONFIG=$2 PROD_POINTER=$3\n\
             prod_homes_find\nprintf '%s\\n' \"${PROD_HOMES[@]}\"",
        )
        .arg("find")
        .arg(scripts().join("lib/production-homes.sh"))
        .args([config, pointer])
        .env("HOME", "/home/tester")
        .output()
        .expect("bash");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The state folder of the system config is production's, in each spelling a
/// file may have; without one it is the config's own folder.
#[test]
fn the_system_configs_state_folder_is_production() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let none = tmp.path().join("no-pointer");
    let own = tmp.path().display().to_string();
    for (text, want) in [
        ("[paths]\nstate = \"/srv/a b/state\"\n", "/srv/a b/state"),
        (
            "x = 1\n\n [paths] # places\n# state = \"/old\"\nlogs = \"/l\"\n state='/srv/s' # here\n[ops]\nstate = \"/no\"\n",
            "/srv/s",
        ),
        ("[staging]\nstate = \"/not/this\"\n", own.as_str()),
        ("[paths]\nlogs = \"/var/log/x\"\n", own.as_str()),
    ] {
        std::fs::write(&config, text).unwrap();
        let (code, homes, err) = find(&config, &none);
        assert_eq!(code, Some(0), "{text}: {err}");
        assert!(homes.iter().any(|h| h == want), "{text}: {homes:?}");
        assert!(!homes.iter().any(|h| h == "/old" || h == "/no"), "{homes:?}");
    }
    // With neither file: the places that are known without one.
    let (code, homes, _) = find(&none, &none);
    assert_eq!(code, Some(0));
    for known in [
        "/srv/archive_meta/tapectl",
        "/home/tester/.tapectl",
        "/var/lib/tapectl",
    ] {
        assert!(homes.iter().any(|h| h == known), "{known}: {homes:?}");
    }
    assert!(!homes.contains(&own), "{homes:?}");
}

/// It fails closed: a config that cannot be read or is not understood, and a
/// pointer that is empty, are each a refusal.
#[test]
fn a_config_that_does_not_say_is_a_refusal() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let none = tmp.path().join("no-pointer");
    for text in [
        "paths = { state = \"/srv/s\" }\n",
        "paths.state = \"/srv/s\"\n",
        "[ paths ]\nstate = \"/srv/s\"\n",
        "[\"paths\"]\nstate = \"/srv/s\"\n",
        "[paths]\nstate = \"relative\"\n",
        "[paths]\nstate = \"/srv/\\u0073\"\n",
        "[paths]\nstate = \"\"\"\n/srv/s\"\"\"\n",
        "[paths]\nstate = 7\n",
        "[paths]\nstate = \"/a\"\nstate = \"/b\"\n",
    ] {
        std::fs::write(&config, text).unwrap();
        let (code, _, err) = find(&config, &none);
        assert_eq!(code, Some(2), "{text}");
        assert!(err.contains("without knowing production's home"), "{err}");
    }
    // A folder in the file's place, and a link to nothing.
    let (code, _, err) = find(tmp.path(), &none);
    assert_eq!(code, Some(2));
    assert!(err.contains("cannot be read"), "{err}");
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(tmp.path().join("gone"), &link).unwrap();
    assert_eq!(find(&link, &none).0, Some(2));

    let pointer = tmp.path().join("home");
    std::fs::write(&pointer, "").unwrap();
    let (code, _, err) = find(&none, &pointer);
    assert_eq!(code, Some(2));
    assert!(err.contains("empty or cannot be read"), "{err}");
    std::fs::write(&pointer, "/srv/pointed\n").unwrap();
    let (code, homes, _) = find(&none, &pointer);
    assert_eq!(code, Some(0));
    assert!(homes.iter().any(|h| h == "/srv/pointed"), "{homes:?}");
}
