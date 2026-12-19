//! A destination that fills during a restore (review 14 C1 and C2, ADR-0012
//! Q113): tapectl's reader brought to RESTORE.sh's HEIR-3 (`dest_full_check`,
//! `say_dest_full`), as item 347 R1 brought item 301's tar-failure verdict.
//!
//! GNU tar that cannot write says so, keeps reading its input and exits 2, so
//! every member was fed and the check on disk finds the files short or
//! absent. Without this, those were judged damage: another copy's cartridge
//! was asked for to fill them (on the same full disk), and the verdict said
//! nothing of the room. tar runs under `LC_ALL=C` ([`crate::tar::command`]),
//! so its words are as stable here as they are to RESTORE.sh.

use std::path::Path;

/// The first of tar's lines that says the destination had no room: RESTORE.sh's
/// pattern, case-insensitively, `no space left|disk quota|read-only file
/// system|wrote only N of M bytes`. tar's "Cannot change mode" or "Cannot
/// create symlink" ("Operation not permitted") is no full disk.
pub(super) fn dest_full_line(tar_said: &[String]) -> Option<&str> {
    tar_said.iter().find(|l| says_full(l)).map(String::as_str)
}

fn says_full(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.contains("no space left")
        || l.contains("disk quota")
        || l.contains("read-only file system")
        || wrote_only(&l)
}

/// `wrote only [0-9]+ of [0-9]+ bytes`, anywhere in `l` (lower-cased).
fn wrote_only(l: &str) -> bool {
    fn digits(s: &str) -> Option<&str> {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        (n > 0).then(|| &s[n..])
    }
    l.match_indices("wrote only ").any(|(i, m)| {
        digits(&l[i + m.len()..])
            .and_then(|r| r.strip_prefix(" of "))
            .and_then(digits)
            .is_some_and(|r| r.starts_with(" bytes"))
    })
}

/// What a restore whose destination filled knows, kept so that a set can say
/// it with its own way on ([`DestFull::text`]).
#[derive(Debug, Clone)]
pub(super) struct DestFull {
    /// What filled: the destination, or for `restore file` the disk of the
    /// scratch directory the file is extracted in.
    pub at: String,
    /// tar's line that said so.
    pub line: String,
    /// The files not restored, and why, as the check on disk found them
    /// (empty under `--no-file-check`).
    pub lost: Vec<(String, String)>,
    /// `--no-file-check`: no check ran to say which files are short.
    pub unchecked: bool,
    /// A slice of the unit was not read (its cartridge was not given, or no
    /// live volume holds it): some files are short for that, not for room.
    pub left_out: bool,
    /// The tape damage this unit's restore met, one line each: when there is
    /// any, the verdict names both, and never says nothing on the tape is
    /// wrong.
    pub damage: Vec<String>,
}

impl DestFull {
    /// The verdict: the unit's restore is INCOMPLETE, the destination is full,
    /// and `then` is the way on once space is freed.
    pub fn text(&self, unit: &str, version: i64, destination: &str, then: &str) -> String {
        const SHOWN: usize = 40;
        let mut lines = Vec::new();
        let head = format!(
            "restore of unit \"{unit}\" v{version} into {destination} is INCOMPLETE: {} is full: \
             {}.",
            self.at, self.line
        );
        if !self.damage.is_empty() {
            lines.push(format!("{head} This unit met damage on the tape as well:"));
            for d in &self.damage {
                lines.push(format!("  {d}"));
            }
        } else if self.left_out {
            lines.push(format!(
                "{head} Some of the files not restored are short for another reason as well: a \
                 slice of the unit was not read (its cartridge was not given, or no live volume \
                 holds it)."
            ));
        } else {
            lines.push(format!(
                "{head} Nothing on the tape is wrong: the files not restored are not damaged on \
                 the tape, they found no room."
            ));
        }
        if self.unchecked {
            lines.push(
                "  --no-file-check ran no check, so which files are short is not known."
                    .to_string(),
            );
        } else if !self.lost.is_empty() {
            lines.push(format!("  {} file(s) not restored:", self.lost.len()));
            for (path, why) in self.lost.iter().take(SHOWN) {
                lines.push(format!("    {path} ({why})"));
            }
            if self.lost.len() > SHOWN {
                lines.push(format!(
                    "    ... and {} more (all are in the session log)",
                    self.lost.len() - SHOWN
                ));
            }
        }
        let damaged = if self.damage.is_empty() {
            ""
        } else {
            " That restore reads the damaged slice(s) again, and fills what they lose from \
             another copy of this version."
        };
        lines.push(format!(
            "  Free space there: a unit of many small files takes more room than its bytes \
             (allow at least 4 KiB more for each file). Then {then}.{damaged} No other copy's \
             cartridge was asked for: it would find no more room."
        ));
        lines.join("\n")
    }
}

/// The directory a `restore volume` set was restored under (`--to`): each
/// unit's destination is `<root>/<unit name>`, and a unit name may hold `/`.
pub(crate) fn set_root(destination: &str, unit: &str) -> String {
    let depth = Path::new(unit).components().count();
    Path::new(destination)
        .ancestors()
        .nth(depth)
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| destination.to_string())
}

/// The `restore volume` command that restores only `units` of `label` under
/// `root` again, over what is there (C2): never the whole set's command,
/// which would read and extract every unit again.
pub(crate) fn units_command(label: &str, units: &[&str], root: &str) -> String {
    use crate::unit::shell_word;
    let mut cmd = format!("tapectl restore volume {}", shell_word(label));
    for u in units {
        cmd.push_str(&format!(" --unit {}", shell_word(u)));
    }
    cmd.push_str(&format!(" --to {} --overwrite", shell_word(root)));
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RESTORE.sh's words and only those; a permission tar cannot set is no
    /// full disk.
    #[test]
    fn tars_words_for_a_full_destination_and_only_those() {
        for full in [
            "tar: a.bin: Cannot write: No space left on device",
            "tar: a.bin: Cannot open: Disk quota exceeded",
            "tar: a.bin: Cannot open: Read-only file system",
            "tar: a.bin: Wrote only 4096 of 10240 bytes",
            "TAR: WROTE ONLY 0 OF 512 BYTES",
        ] {
            assert!(says_full(full), "{full}");
        }
        for not in [
            "tar: a.bin: Cannot change mode to rwxr-xr-x: Operation not permitted",
            "tar: l: Cannot create symlink to 't': Operation not permitted",
            "tar: Exiting with failure status due to previous errors",
            "tar: a.bin: Wrote only of 10240 bytes",
            "tar: a.bin: wrote only 12 of bytes",
            "tar exited 2",
        ] {
            assert!(!says_full(not), "{not}");
        }
        let said = vec![
            "tar: x: Cannot change mode to rw-r--r--: Operation not permitted".to_string(),
            "tar: y: Cannot write: No space left on device".to_string(),
            "tar: z: Cannot write: No space left on device".to_string(),
        ];
        assert_eq!(
            dest_full_line(&said),
            Some("tar: y: Cannot write: No space left on device")
        );
        assert_eq!(dest_full_line(&said[..1]), None);
    }

    /// The verdict says nothing on the tape is wrong only when nothing else
    /// left a file out: not with tape damage, not with a slice that was not
    /// read. tar's line is given as tar said it, once.
    #[test]
    fn nothing_on_the_tape_is_wrong_only_when_nothing_else_left_a_file_out() {
        let full = DestFull {
            at: "the destination /d".into(),
            line: "tar: a.bin: Cannot write: No space left on device".into(),
            lost: vec![("a.bin".into(), "not restored".into())],
            unchecked: false,
            left_out: false,
            damage: Vec::new(),
        };
        let text = full.text("u", 1, "/d", "run it again");
        assert!(
            text.starts_with(
                "restore of unit \"u\" v1 into /d is INCOMPLETE: the destination /d is full: \
                 tar: a.bin: Cannot write: No space left on device. Nothing on the tape is wrong"
            ),
            "{text}"
        );
        assert!(text.contains("    a.bin (not restored)"), "{text}");
        assert!(text.contains("Then run it again."), "{text}");
        for other in [
            DestFull {
                left_out: true,
                ..full.clone()
            },
            DestFull {
                damage: vec!["slice 3 on A: 1 hole(s)".into()],
                ..full.clone()
            },
        ] {
            let text = other.text("u", 1, "/d", "run it again");
            assert!(text.contains("is full: tar: a.bin"), "{text}");
            assert!(!text.contains("Nothing on the tape is wrong"), "{text}");
        }
    }

    /// A set's root from a unit's destination, a unit name with `/` included.
    #[test]
    fn the_set_root_is_the_destination_less_the_unit_name() {
        assert_eq!(set_root("/srv/r/photos", "photos"), "/srv/r");
        assert_eq!(set_root("/srv/r/family/photos", "family/photos"), "/srv/r");
        assert_eq!(set_root("/photos", "photos"), "/");
        assert_eq!(
            units_command("L6-0003", &["family/photos", "b"], "/srv/my r"),
            "tapectl restore volume L6-0003 --unit family/photos --unit b --to '/srv/my r' \
             --overwrite"
        );
    }
}
