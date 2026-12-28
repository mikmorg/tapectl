//! The text of the two host files `setup --system` generates (plan 3.5):
//! `/etc/default/tapectl`, and each service's `10-paths.conf` drop-in.
//!
//! **Side: the operator's process.** Pure functions: what they are given was
//! read through [`super::host::Host::read`], and what they return is written
//! with [`super::host::Host::root_install`] (root, 0644). Steps 1, 3 and 6
//! and an upgrade's finish all write these files, so the text is made here
//! and nowhere else. Every value was checked by [`super::values`] before.

/// The keys of `/etc/default/tapectl` that setup writes, in the order a new
/// file has them.
pub const DEFAULTS_KEYS: [&str; 7] = [
    "TAPECTL_BACKUP_DIR",
    "TAPECTL_BACKUP_KEEP",
    "TAPECTL_TAPE_NICE",
    "TAPECTL_TAPE_IONICE",
    "TAPECTL_OPERATOR_SUDO",
    "TAPECTL_REHEARSE_WORK",
    "TAPECTL_SETUP_ANSWERS",
];

const DEFAULTS_HEADER: &str = "\
# /etc/default/tapectl: this host's values for tapectl's scheduled jobs and for
# tapectl-op. Written by `tapectl setup --system`: change a value by running it
# again, not here. A line it does not know is kept.
";

/// One value of the defaults file that is not what it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The key.
    pub key: String,
    /// What the file had; `None` when it had no line for the key.
    pub old: Option<String>,
    /// What it has now.
    pub new: String,
}

impl Change {
    /// Whether a value that was there is replaced: what a step names, and
    /// asks about, before it writes (#502).
    pub fn replaces(&self) -> bool {
        self.old.is_some()
    }
}

/// The key and the value of an assignment line; `None` for a comment, a
/// blank line, or anything else.
fn assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with(';') {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    Some((key.trim_end(), value.trim()))
}

/// The defaults file `current` (`None`: there is none) with each of `set`
/// given its value, and what changed. Comments, unknown lines and the order
/// stay; a key with more than one line keeps one, where its first was. A key
/// not in `set` is left as it is. With nothing to change the text comes back
/// as it was, and the list is empty: there is nothing to write.
pub fn defaults_with(current: Option<&str>, set: &[(&str, &str)]) -> (String, Vec<Change>) {
    let mut lines: Vec<String> = current
        .unwrap_or(DEFAULTS_HEADER)
        .lines()
        .map(str::to_string)
        .collect();
    let mut changes = Vec::new();
    for (key, value) in set {
        let at: Vec<usize> = (0..lines.len())
            .filter(|i| assignment(&lines[*i]).is_some_and(|(k, _)| k == *key))
            .collect();
        // systemd takes the last of several, so that is the value it had.
        let old = at
            .last()
            .and_then(|i| assignment(&lines[*i]))
            .map(|(_, v)| v.to_string());
        if old.as_deref() == Some(*value) {
            continue;
        }
        let line = format!("{key}={value}");
        match at.split_first() {
            Some((first, rest)) => {
                lines[*first] = line;
                for i in rest.iter().rev() {
                    lines.remove(*i);
                }
            }
            None => lines.push(line),
        }
        changes.push(Change {
            key: key.to_string(),
            old,
            new: value.to_string(),
        });
    }
    if changes.is_empty() {
        return (current.unwrap_or(DEFAULTS_HEADER).to_string(), changes);
    }
    (lines.join("\n") + "\n", changes)
}

/// The drive poll's priority, which systemd cannot read from the defaults
/// file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollPriority {
    /// The nice value; `None` when the host never raises.
    pub nice: Option<i8>,
    /// The I/O class (1 to 3) and level; `None` when it is left alone.
    pub ionice: Option<(u8, Option<u8>)>,
}

/// A service's generated drop-in: its folders (the state, the logs, the
/// staging and the backup folder, in the order given, one twice only once),
/// and for the drive poll its priority. `RequiresMountsFor=` keeps a timer
/// from working on an unmounted volume's empty folder; the `-` of
/// `ReadWritePaths=` lets the unit start and say so itself when one is gone.
pub fn unit_dropin(folders: &[&str], priority: Option<PollPriority>) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for folder in folders {
        if !seen.contains(folder) {
            seen.push(folder);
        }
    }
    let writable: Vec<String> = seen.iter().map(|f| format!("-{f}")).collect();
    let mut text = format!(
        "# Written by `tapectl setup --system`: change it by running that again. Your own\n\
         # settings go in another file beside this one.\n\
         [Unit]\n\
         RequiresMountsFor={}\n\
         \n\
         [Service]\n\
         ReadWritePaths={}\n",
        seen.join(" "),
        writable.join(" "),
    );
    if let Some(priority) = priority {
        text.push_str(&format!("Nice={}\n", priority.nice.unwrap_or(0)));
        // Not raised is systemd's own default: best-effort, level 4.
        let (class, level) = match (priority.nice, priority.ionice) {
            (Some(_), Some((class, level))) => (class, level),
            _ => (2, None),
        };
        let name = match class {
            1 => "realtime",
            3 => "idle",
            _ => "best-effort",
        };
        text.push_str(&format!("IOSchedulingClass={name}\n"));
        if class != 3 {
            text.push_str(&format!("IOSchedulingPriority={}\n", level.unwrap_or(4)));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_defaults_file_has_the_header_and_the_values_in_order() {
        let (text, changes) = defaults_with(
            None,
            &[
                ("TAPECTL_BACKUP_DIR", "/b"),
                ("TAPECTL_TAPE_IONICE", "-c2 -n0"),
            ],
        );
        assert_eq!(
            text,
            format!("{DEFAULTS_HEADER}TAPECTL_BACKUP_DIR=/b\nTAPECTL_TAPE_IONICE=-c2 -n0\n")
        );
        assert_eq!(changes.len(), 2);
        assert!(changes.iter().all(|c| !c.replaces()));
    }

    #[test]
    fn a_change_keeps_every_other_line_and_names_the_old_value() {
        let had = "# mine\nTAPECTL_BACKUP_DIR=/old\nHTTP_PROXY=x=y\nTAPECTL_TAPE_NICE=\n";
        let (text, changes) = defaults_with(
            Some(had),
            &[("TAPECTL_BACKUP_DIR", "/new"), ("TAPECTL_TAPE_NICE", "")],
        );
        assert_eq!(
            text,
            "# mine\nTAPECTL_BACKUP_DIR=/new\nHTTP_PROXY=x=y\nTAPECTL_TAPE_NICE=\n"
        );
        assert_eq!(
            changes,
            [Change {
                key: "TAPECTL_BACKUP_DIR".into(),
                old: Some("/old".into()),
                new: "/new".into()
            }]
        );
        assert!(changes[0].replaces());
    }

    #[test]
    fn nothing_to_change_gives_the_text_back_untouched() {
        let had = "TAPECTL_BACKUP_DIR=/b"; // no newline at the end
        assert_eq!(
            defaults_with(Some(had), &[("TAPECTL_BACKUP_DIR", "/b")]),
            (had.to_string(), vec![])
        );
    }

    #[test]
    fn a_doubled_key_is_judged_by_its_last_line_and_keeps_one() {
        let had = "K=1\n#K=9\nK=2\nA=3\n";
        let (text, changes) = defaults_with(Some(had), &[("K", "1")]);
        assert_eq!(text, "K=1\n#K=9\nA=3\n");
        assert_eq!(changes[0].old.as_deref(), Some("2"));
    }

    #[test]
    fn the_dropin_names_each_folder_once_in_both_places() {
        let text = unit_dropin(&["/s", "/l", "/s/staging", "/s"], None);
        assert!(text.contains("\n[Unit]\nRequiresMountsFor=/s /l /s/staging\n"));
        assert!(text.contains("\n[Service]\nReadWritePaths=-/s -/l -/s/staging\n"));
        assert!(!text.contains("Nice="));
    }

    #[test]
    fn the_polls_priority_is_the_hosts() {
        let p = |nice, ionice| unit_dropin(&["/s"], Some(PollPriority { nice, ionice }));
        assert!(p(Some(-5), Some((2, Some(0))))
            .ends_with("Nice=-5\nIOSchedulingClass=best-effort\nIOSchedulingPriority=0\n"));
        assert!(p(Some(-5), Some((3, None))).ends_with("Nice=-5\nIOSchedulingClass=idle\n"));
        // Never raised: the unit's own Nice=-10 is undone.
        assert!(p(None, None)
            .ends_with("Nice=0\nIOSchedulingClass=best-effort\nIOSchedulingPriority=4\n"));
    }
}
