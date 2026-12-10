//! HEIR-9 on a real file system (ADR-0012 item 341, RX-3): the tree's RESTORE.sh restores the
//! recorded 2.2.0 tape's biggest unit into a small real file system that fills, with the work
//! directory inside `--to` (the default), and the heir is told the destination is full, never
//! that the tape is damaged.
//!
//! GATED. It runs only when `TAPECTL_HEIR_SMALL_FS=<dir>` names a directory on a small file
//! system of its own (a `--tmpfs` of a few MiB in the Ubuntu 26.04 container); without the
//! variable it says SKIPPED and passes, `TAPECTL_REQUIRE_HEIR_TOOLS=1` or not. With the
//! variable set, a directory that is not there fails it.
//!
//! THE SWEEP. The file system's free space is cut, by a filler file beside the destination, to
//! each of a run of sizes from 64 KiB up, 16 KiB apart, until the unit restores whole twice; a
//! run that fills, wherever it fills (an envelope, a slice, tar's write, the per-file check's
//! lists, the damaged-file list), must name the destination and say nothing on the tape is
//! wrong, and must not call anything damaged or send the heir to another copy. At least one
//! run must have filled. The script runs with `--no-space-check`, or the space check would
//! refuse it before any write.

#[path = "common/heir/mod.rs"]
mod heir;
#[path = "common/recorded/mod.rs"]
mod recorded;

use std::fs;
use std::path::Path;
use std::process::Command;

use heir::Heir;
use recorded::V2_2_0 as TAPE;

/// df's free KiB of the file system holding `dir`.
fn free_kib(dir: &Path) -> u64 {
    let out = Command::new("df").arg("-Pk").arg(dir).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1).unwrap_or_else(|| panic!("df: {text}"));
    line.split_whitespace().nth(3).unwrap().parse().unwrap()
}

#[test]
fn a_small_real_file_system_that_fills_is_named_as_the_full_destination() {
    let Some(small) = std::env::var_os("TAPECTL_HEIR_SMALL_FS") else {
        eprintln!(
            "SKIPPED: TAPECTL_HEIR_SMALL_FS is not set (a directory on a small file system of its \
             own, a tmpfs of a few MiB, runs this test)"
        );
        return;
    };
    let small = Path::new(&small);
    assert!(
        small.is_dir(),
        "TAPECTL_HEIR_SMALL_FS={} is not a directory",
        small.display()
    );
    let files = recorded::tape_files(&TAPE);
    let script = tapectl::volume::heir::RESTORE_SH.as_bytes();
    let want = recorded::expected(&TAPE);
    let keys = recorded::recorded_keys(&TAPE);
    let key_refs: Vec<(&'static str, &Path)> =
        keys.iter().map(|(n, p)| (*n, p.as_path())).collect();
    let u = want
        .unit
        .iter()
        .max_by_key(|u| u.path.iter().map(|p| p.size).sum::<u64>())
        .unwrap();
    let h = Heir::recorded(&files, script, &want.tape.label, &key_refs);
    let key = h.keys[recorded::key_name_of(&TAPE, &u.tenant)]
        .to_string_lossy()
        .into_owned();
    let base = small.join(format!("heir-small-fs-{}", std::process::id()));
    fs::create_dir_all(&base).unwrap();
    // The small file system is left as it was found, a failed run included.
    struct Gone(std::path::PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _gone = Gone(base.clone());
    let filler = base.join("filler");
    let mut filled = Vec::new();
    let mut whole = 0;
    let mut target = 64u64;
    while whole < 2 {
        let _ = fs::remove_file(&filler);
        let free = free_kib(&base);
        assert!(
            free > target,
            "{}: {free} KiB free, too small to leave {target} KiB for the run (the unit did not \
             restore whole yet: give a larger file system)",
            small.display()
        );
        fs::write(&filler, vec![0x5a_u8; ((free - target) * 1024) as usize]).unwrap();
        let dest = base.join("to");
        let out = h.run(&[
            "--restore",
            "--key",
            &key,
            "--unit",
            &u.name,
            "--to",
            dest.to_str().unwrap(),
            "--no-space-check",
        ]);
        let all = out.all();
        let what = format!("{target} KiB left free");
        if out.code == 0 {
            assert!(all.contains("RESTORE COMPLETE"), "{what}: {all}");
            recorded::assert_unit_restored(&TAPE, u, &dest, &what);
            whole += 1;
        } else {
            let lower = all.to_lowercase();
            let named = format!("the destination {}", dest.display()).to_lowercase();
            assert!(
                lower.contains(&named),
                "{what}: the destination is not named full: {all}"
            );
            assert!(
                all.contains("Nothing on the tape is wrong"),
                "{what}: {all}"
            );
            for never in ["another copy", "DAMAGED:", "DAMAGED "] {
                assert!(!all.contains(never), "{what}: {never:?}: {all}");
            }
            let first = all
                .lines()
                .find(|l| l.starts_with("FATAL:") || l.starts_with("RESTORE INCOMPLETE"))
                .unwrap_or("")
                .to_string();
            filled.push(format!("{target} KiB: {first}"));
        }
        let _ = fs::remove_dir_all(&dest);
        target += 16;
    }
    eprintln!("the runs that filled:\n{}", filled.join("\n"));
    assert!(
        !filled.is_empty(),
        "no run filled the file system: the sweep started too high"
    );
}
