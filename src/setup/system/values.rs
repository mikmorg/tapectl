//! The checks on every value that reaches a unit file, a drop-in,
//! `/etc/default/tapectl` or a sudo command line
//! (`docs/design/v2.6-install-plan.md` 5.1; ADR-0012 items 360 to 364).
//!
//! **Side: the operator's process.** Every function here is pure: no file is
//! read, nothing is run. [`super::answers::Resolved`] passes each answer
//! through its type here before the first step makes anything, so a value a
//! later step would refuse is refused while the host is still untouched.
//!
//! These are the refusals of `scripts/lib/install-values.sh`, which the
//! shell installer sourced, moved into one place in the program, with the
//! residuals item 364 recorded closed: a path that reaches a unit is always
//! absolute (the script let a relative binary path through), a value read
//! back from a host file goes through the same types as one typed on the
//! command line, and a refusal is a variant of [`ValueError`], never a
//! sentence to grep.
//!
//! One type per kind of value:
//!
//! | Kind | Type | Rule |
//! |---|---|---|
//! | a folder or file named in a unit, a drop-in or the defaults file | [`CheckedPath`] | absolute; no whitespace, quote, `%`, `\|`, `&`, backslash, control character, shell syntax, `.` or `..` component |
//! | a path that is only ever one argument of a command | [`ArgumentPath`] | absolute; no control character |
//! | the backup folder against the state folder | [`backup_outside_state`] | not the state folder nor inside it |
//! | `--tape-nice`, `--tape-ionice` | [`TapePriority`] | an integer -20 to 19 or empty; only `-c N` and `-n N` in ionice's ranges |
//! | a login | [`Login`] | the installer's rule for an account name |
//! | a tenant, a collection, a location | [`TenantName`], [`CollectionName`], [`LocationName`] | the rule the program has for each |
//! | a ping URL | [`PingUrl`] | `http://` or `https://`, no whitespace, quote or control character |
//! | a drive generation, a size, a count | [`Generation`], [`Size`], [`StagingJobs`], [`VerifyIntervalDays`] | the rule the program has for each |
//! | how many daily catalog copies are kept | [`BackupKeep`] | an integer of 1 or more, the scheduled backup's own rule |
//! | a tenant's or a location's description | [`Description`] | one line, not blank, no leading dash |
//! | an escrow public key or its file | [`EscrowKey`] | a public key or a path, never a secret |
//! | any other single word of a command line | [`Word`] | not empty, no whitespace or control character, no leading dash |

use std::fmt;
use std::path::Path;

/// Why a value was refused. Every variant carries the flag (or the answers
/// file's key) the value came from, and the value itself, but for
/// [`ValueError::SecretKey`], which never repeats what it was given.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValueError {
    /// The value is the empty string.
    #[error("{flag} is empty: give it a value, or leave it out")]
    Empty { flag: String },

    /// A path that does not start with `/`.
    #[error(
        "{flag} '{value}' must be an absolute path, starting with /: the units run from / and \
         systemd ignores a relative path in ReadWritePaths=, so it would never be the folder \
         meant"
    )]
    NotAbsolute { flag: String, value: String },

    /// A space, a tab, a newline or any other whitespace.
    #[error(
        "{flag} {value:?} contains whitespace, which systemd's Environment= and ReadWritePaths= \
         would split. Use one without it; a folder that already exists under this name has to \
         be moved to one first"
    )]
    Whitespace { flag: String, value: String },

    /// A control character other than whitespace (NUL, escape, ...).
    #[error("{flag} {value:?} contains a control character, which no unit, file or command line can carry")]
    ControlCharacter { flag: String, value: String },

    /// `'`, `"` or `%` in a path or an account name.
    #[error(
        "{flag} '{value}' contains a quote or %, which systemd reads in Environment= and \
         ReadWritePaths= (quotes are stripped or drop the line, % expands as a specifier). Use \
         one without it"
    )]
    QuoteOrPercent { flag: String, value: String },

    /// `|`, `&` or a backslash in a path.
    #[error(
        "{flag} '{value}' contains | & or a backslash, which a unit and the defaults file \
         cannot carry. Use a path without it"
    )]
    PipeAmpersandOrBackslash { flag: String, value: String },

    /// One of `$`, a backtick, `;`, `#`, `(`, `)`, `<`, `>`, `*`, `?` or `~`
    /// in a path: `tapectl-op` is a shell script that reads the defaults file
    /// on every run (the guarantees ledger's G6), and no value there may mean
    /// anything to a shell.
    #[error(
        "{flag} '{value}' contains {character}, which means something to a shell; the defaults \
         file is read by one. Use a path without it"
    )]
    ShellSyntax {
        flag: String,
        value: String,
        /// The first such character.
        character: char,
    },

    /// A `.` or `..` component in a path.
    #[error(
        "{flag} '{value}' has a . or .. component: name the folder itself, so that \"inside \
         the state folder\" can be read from the path"
    )]
    DotComponent { flag: String, value: String },

    /// The backup folder is the state folder, or inside it.
    #[error(
        "{flag} '{value}' is inside the state folder {state}: a backup on the disk that holds \
         the original is not a backup. Put it outside, on a second disk"
    )]
    BackupInsideState {
        flag: String,
        value: String,
        /// The state folder it is inside.
        state: String,
    },

    /// A nice value that is not an integer from -20 to 19.
    #[error(
        "{flag} must be an integer from -20 to 19, or empty to turn the raise off; got '{value}'"
    )]
    Nice { flag: String, value: String },

    /// `-c` or `-n` at the end of the ionice arguments, with nothing after it.
    #[error("{flag}: {option} needs a value, in '{value}'")]
    IoniceNeedsValue {
        flag: String,
        value: String,
        /// `-c` or `-n`.
        option: String,
    },

    /// An ionice argument that is neither `-c CLASS` nor `-n LEVEL`.
    #[error(
        "{flag} takes only -c CLASS and -n LEVEL (e.g. '-c2 -n0'), got '{argument}' in '{value}'"
    )]
    IoniceArgument {
        flag: String,
        value: String,
        /// The argument that is not one of the two.
        argument: String,
    },

    /// No class, or a class that is not 1, 2 or 3.
    #[error(
        "{flag} needs -c 1 (realtime), 2 (best-effort) or 3 (idle), got '{}' in '{value}'",
        .class.as_deref().unwrap_or("none")
    )]
    IoniceClass {
        flag: String,
        value: String,
        /// The class given; `None` when there was no `-c`.
        class: Option<String>,
    },

    /// Class 1 or 2 without a level.
    #[error("{flag} class {class} needs -n LEVEL (0-7), in '{value}'")]
    IoniceNeedsLevel {
        flag: String,
        value: String,
        /// The class that needs one.
        class: u8,
    },

    /// Class 3 (idle) with a level.
    #[error("{flag}: class 3 (idle) takes no -n level, in '{value}'")]
    IoniceLevelOnIdle { flag: String, value: String },

    /// A level that is not 0 to 7.
    #[error("{flag} -n must be 0-7, got '{level}' in '{value}'")]
    IoniceLevel {
        flag: String,
        value: String,
        /// The level given.
        level: String,
    },

    /// `\`, `$`, a backtick, `|` or `&` in an account name.
    #[error(
        "{flag} '{value}' may not contain a backslash, $, a backtick, | or &: it is an account \
         name on a command line. Use one without them"
    )]
    ShellCharacter { flag: String, value: String },

    /// A value that begins with `-` where a command would read it as one of
    /// its own options.
    #[error("{flag} '{value}' begins with a dash, which the command it is handed to would read as an option")]
    LeadingDash { flag: String, value: String },

    /// A tenant name the program's rule refuses
    /// ([`crate::naming::validate_tenant_name`]).
    #[error("{flag}: {why}")]
    TenantName {
        flag: String,
        value: String,
        /// The rule's own words.
        why: String,
    },

    /// A collection name the program's rule refuses
    /// ([`crate::collection::validate_collection_name`]).
    #[error("{flag}: {why}")]
    CollectionName {
        flag: String,
        value: String,
        /// The rule's own words.
        why: String,
    },

    /// A location name `location add` would refuse.
    #[error("{flag}: location name \"{value}\" {why}")]
    LocationName {
        flag: String,
        value: String,
        /// What is wrong with it.
        why: String,
    },

    /// A URL that does not begin `http://` or `https://`, or has nothing
    /// after it.
    #[error("{flag} '{value}' is not an http:// or https:// URL")]
    UrlScheme { flag: String, value: String },

    /// `'` or `"` in a URL.
    #[error("{flag} '{value}' contains a quote, which a unit's Environment= line strips or drops")]
    Quote { flag: String, value: String },

    /// A generation the program does not know
    /// ([`crate::media::parse_generation_or_error`]).
    #[error("{flag}: {why}")]
    Generation {
        flag: String,
        value: String,
        /// The rule's own words.
        why: String,
    },

    /// A size the program cannot read, or one that is not above zero
    /// ([`crate::media::parse_capacity_to_bytes`]).
    #[error("{flag}: {why}")]
    Size {
        flag: String,
        value: String,
        /// The rule's own words.
        why: String,
    },

    /// A count of daily catalog copies below 1.
    #[error(
        "{flag} = {value} must be an integer of 1 or more (how many daily catalog copies the \
         backup keeps)"
    )]
    BackupKeep { flag: String, value: String },

    /// A `staging.jobs` outside the program's range.
    #[error(
        "{flag} = {value} must be between 1 and {} (how many units are staged at once)",
        crate::staging::jobs::MAX_JOBS
    )]
    StagingJobs { flag: String, value: String },

    /// A `verify_interval_days` the program refuses
    /// ([`crate::config::validate_verify_interval_days`]).
    #[error("{flag} = {value} {why}")]
    VerifyIntervalDays {
        flag: String,
        value: String,
        /// The rule's own words.
        why: String,
    },

    /// A secret key, given for any value at all. The value
    /// is never repeated: it is a secret.
    #[error(
        "{flag} was given a secret key, which belongs in no flag and in no answers file; it is \
         not shown. A public key starts age1pq1 (`age-keygen -y` writes it from the secret). \
         Treat that key as seen: typed as a flag, it is in this shell's history and it was in \
         the process list"
    )]
    SecretKey { flag: String },

    /// Text that starts as a public key does and is not one.
    #[error("{flag} '{value}' starts as a public key does and is not one: a key is age1 and then lower-case letters and digits alone")]
    NotAPublicKey { flag: String, value: String },
}

impl ValueError {
    /// The flag, or the answers file's key, whose value was refused.
    pub fn flag(&self) -> &str {
        match self {
            ValueError::Empty { flag }
            | ValueError::NotAbsolute { flag, .. }
            | ValueError::Whitespace { flag, .. }
            | ValueError::ControlCharacter { flag, .. }
            | ValueError::QuoteOrPercent { flag, .. }
            | ValueError::PipeAmpersandOrBackslash { flag, .. }
            | ValueError::ShellSyntax { flag, .. }
            | ValueError::DotComponent { flag, .. }
            | ValueError::BackupInsideState { flag, .. }
            | ValueError::Nice { flag, .. }
            | ValueError::IoniceNeedsValue { flag, .. }
            | ValueError::IoniceArgument { flag, .. }
            | ValueError::IoniceClass { flag, .. }
            | ValueError::IoniceNeedsLevel { flag, .. }
            | ValueError::IoniceLevelOnIdle { flag, .. }
            | ValueError::IoniceLevel { flag, .. }
            | ValueError::ShellCharacter { flag, .. }
            | ValueError::LeadingDash { flag, .. }
            | ValueError::TenantName { flag, .. }
            | ValueError::CollectionName { flag, .. }
            | ValueError::LocationName { flag, .. }
            | ValueError::UrlScheme { flag, .. }
            | ValueError::Quote { flag, .. }
            | ValueError::Generation { flag, .. }
            | ValueError::Size { flag, .. }
            | ValueError::StagingJobs { flag, .. }
            | ValueError::BackupKeep { flag, .. }
            | ValueError::VerifyIntervalDays { flag, .. }
            | ValueError::SecretKey { flag }
            | ValueError::NotAPublicKey { flag, .. } => flag,
        }
    }
}

/// The parts of an error every check fills the same way.
fn named(flag: &str, value: &str) -> (String, String) {
    (flag.to_string(), value.to_string())
}

/// What a shell would read in a path, beside the characters systemd or the
/// installer's rule refuses already.
const SHELL_SYNTAX: [char; 11] = ['$', '`', ';', '#', '(', ')', '<', '>', '*', '?', '~'];

/// Refuse a value that is, or holds, an age secret key
/// ([`ValueError::SecretKey`], which never repeats it). Every type here asks
/// this first, so a secret typed where a path or a name belongs is refused
/// before anything prints it or logs it (the guarantees ledger's G5).
pub fn refuse_secret(flag: &str, value: &str) -> Result<(), ValueError> {
    let begins = value
        .trim_start()
        .get(..SECRET_KEY_PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(SECRET_KEY_PREFIX));
    if begins || crate::crypto::keys::without_secret_keys(value) != value {
        return Err(ValueError::SecretKey {
            flag: flag.to_string(),
        });
    }
    Ok(())
}

/// Refuse whitespace, then any other control character.
fn refuse_whitespace_and_control(flag: &str, value: &str) -> Result<(), ValueError> {
    let (flag, value) = named(flag, value);
    if value.chars().any(char::is_whitespace) {
        return Err(ValueError::Whitespace { flag, value });
    }
    if value.chars().any(char::is_control) {
        return Err(ValueError::ControlCharacter { flag, value });
    }
    Ok(())
}

// ── Paths ────────────────────────────────────────────────────────────────

/// A path that may be written into a unit, a drop-in or
/// `/etc/default/tapectl`, and onto a sudo command line.
///
/// It promises: absolute; no whitespace, no control character, no `'`, `"`
/// or `%`, no `|`, `&` or backslash, nothing a shell reads (`$`, a backtick,
/// `;`, `#`, `(`, `)`, `<`, `>`, `*`, `?`, `~`), no `.` or `..` component;
/// valid UTF-8;
/// and no trailing slash (one given is dropped, so two spellings of one
/// folder compare equal).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CheckedPath(String);

impl CheckedPath {
    /// Check `value`, which `flag` gave. The refusals, in this order:
    /// [`ValueError::Empty`], [`ValueError::NotAbsolute`],
    /// [`ValueError::Whitespace`], [`ValueError::ControlCharacter`],
    /// [`ValueError::QuoteOrPercent`],
    /// [`ValueError::PipeAmpersandOrBackslash`], [`ValueError::ShellSyntax`],
    /// [`ValueError::DotComponent`]; a secret key before any of them
    /// ([`refuse_secret`]).
    pub fn new(flag: &str, value: &str) -> Result<CheckedPath, ValueError> {
        refuse_secret(flag, value)?;
        let err = || named(flag, value);
        if value.is_empty() {
            return Err(ValueError::Empty {
                flag: flag.to_string(),
            });
        }
        if !value.starts_with('/') {
            let (flag, value) = err();
            return Err(ValueError::NotAbsolute { flag, value });
        }
        refuse_whitespace_and_control(flag, value)?;
        if value.contains(['\'', '"', '%']) {
            let (flag, value) = err();
            return Err(ValueError::QuoteOrPercent { flag, value });
        }
        if value.contains(['|', '&', '\\']) {
            let (flag, value) = err();
            return Err(ValueError::PipeAmpersandOrBackslash { flag, value });
        }
        if let Some(character) = value.chars().find(|c| SHELL_SYNTAX.contains(c)) {
            let (flag, value) = err();
            return Err(ValueError::ShellSyntax {
                flag,
                value,
                character,
            });
        }
        if value.split('/').any(|part| part == "." || part == "..") {
            let (flag, value) = err();
            return Err(ValueError::DotComponent { flag, value });
        }
        let trimmed = value.trim_end_matches('/');
        Ok(CheckedPath(if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        }))
    }

    /// The path as text, for a unit's line or a command's argument.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path.
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }

    /// `name` inside this folder, checked as a path of its own (`flag` is
    /// named when `name` breaks the rule).
    pub fn child(&self, flag: &str, name: &str) -> Result<CheckedPath, ValueError> {
        CheckedPath::new(flag, &format!("{}/{name}", self.0.trim_end_matches('/')))
    }

    /// Whether this path is `other` or lies inside it, read from the two
    /// texts alone (no link is followed: whether two folders share a
    /// filesystem is [`super::host::Host::same_filesystem`]'s to say).
    pub fn is_inside(&self, other: &CheckedPath) -> bool {
        self.as_path().starts_with(other.as_path())
    }
}

impl fmt::Display for CheckedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<Path> for CheckedPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

/// A path that is only ever one argument of a command run without a shell
/// (a collection's root, the folder of keys to adopt): it may hold a space,
/// which a path in a unit may not.
///
/// It promises: absolute, not empty, no control character (so no newline).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ArgumentPath(String);

impl ArgumentPath {
    /// Check `value`, which `flag` gave. The refusals: [`ValueError::Empty`],
    /// [`ValueError::NotAbsolute`], [`ValueError::ControlCharacter`].
    pub fn new(flag: &str, value: &str) -> Result<ArgumentPath, ValueError> {
        refuse_secret(flag, value)?;
        if value.is_empty() {
            return Err(ValueError::Empty {
                flag: flag.to_string(),
            });
        }
        let (flag, value) = named(flag, value);
        if !value.starts_with('/') {
            return Err(ValueError::NotAbsolute { flag, value });
        }
        if value.chars().any(char::is_control) {
            return Err(ValueError::ControlCharacter { flag, value });
        }
        Ok(ArgumentPath(value))
    }

    /// The path as text, for a command's argument.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path.
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl fmt::Display for ArgumentPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Refuse a backup folder that is the state folder or lies inside it
/// ([`ValueError::BackupInsideState`]): a backup on the disk that holds the
/// original is not a backup. `flag` is what named the backup folder.
///
/// This reads the two paths' texts. A backup folder elsewhere in the tree
/// but on the state folder's filesystem is not refused: the step that makes
/// it asks the host, and warns (plan section 14).
pub fn backup_outside_state(
    flag: &str,
    backup: &CheckedPath,
    state: &CheckedPath,
) -> Result<(), ValueError> {
    if backup.is_inside(state) {
        return Err(ValueError::BackupInsideState {
            flag: flag.to_string(),
            value: backup.to_string(),
            state: state.to_string(),
        });
    }
    Ok(())
}

// ── The tape priority ────────────────────────────────────────────────────

/// ionice's class and level, as `--tape-ionice` gave them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ionice {
    class: u8,
    level: Option<u8>,
}

impl Ionice {
    /// The class: 1 (realtime), 2 (best-effort) or 3 (idle).
    pub fn class(&self) -> u8 {
        self.class
    }

    /// The level, 0 to 7; `None` for class 3, which takes none.
    pub fn level(&self) -> Option<u8> {
        self.level
    }

    /// systemd's name for the class (`IOSchedulingClass=`).
    pub fn class_name(&self) -> &'static str {
        match self.class {
            1 => "realtime",
            2 => "best-effort",
            _ => "idle",
        }
    }

    /// The arguments in their one spelling, each a word of a command line:
    /// `["-c2", "-n0"]`.
    pub fn argv(&self) -> Vec<String> {
        let mut argv = vec![format!("-c{}", self.class)];
        if let Some(level) = self.level {
            argv.push(format!("-n{level}"));
        }
        argv
    }
}

impl fmt::Display for Ionice {
    /// `-c2 -n0`: the text `/etc/default/tapectl` carries.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.argv().join(" "))
    }
}

/// The priority tape commands are raised to (`--tape-nice`,
/// `--tape-ionice`; ADR-0012 item 58).
///
/// It promises what nice(1), ionice(1) and systemd all accept: a nice value
/// from -20 to 19, and ionice arguments that are a class 1 to 3 with a level
/// 0 to 7 (none for class 3). An empty nice value turns the raise off, and
/// then the ionice arguments are not read at all, as the installer never
/// read them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapePriority {
    nice: Option<i8>,
    ionice: Option<Ionice>,
}

impl TapePriority {
    /// Never raise: an empty `--tape-nice`.
    pub const OFF: TapePriority = TapePriority {
        nice: None,
        ionice: None,
    };

    /// Check the two values. The refusals: [`ValueError::Nice`], then, only
    /// when the nice value raises and the ionice text is not empty,
    /// [`ValueError::IoniceNeedsValue`], [`ValueError::IoniceArgument`],
    /// [`ValueError::IoniceClass`], [`ValueError::IoniceNeedsLevel`],
    /// [`ValueError::IoniceLevelOnIdle`] and [`ValueError::IoniceLevel`].
    pub fn new(
        nice_flag: &str,
        nice: &str,
        ionice_flag: &str,
        ionice: &str,
    ) -> Result<TapePriority, ValueError> {
        refuse_secret(nice_flag, nice)?;
        refuse_secret(ionice_flag, ionice)?;
        let Some(nice) = parse_nice(nice_flag, nice)? else {
            return Ok(TapePriority::OFF);
        };
        let ionice = if ionice.is_empty() {
            None
        } else {
            Some(parse_ionice(ionice_flag, ionice)?)
        };
        Ok(TapePriority {
            nice: Some(nice),
            ionice,
        })
    }

    /// The nice value; `None` when the raise is off.
    pub fn nice(&self) -> Option<i8> {
        self.nice
    }

    /// The ionice class and level; `None` when the raise is off or no
    /// ionice arguments were given.
    pub fn ionice(&self) -> Option<Ionice> {
        self.ionice
    }

    /// `TAPECTL_TAPE_NICE`'s value in `/etc/default/tapectl`: the number, or
    /// nothing when the raise is off.
    pub fn nice_text(&self) -> String {
        self.nice.map(|n| n.to_string()).unwrap_or_default()
    }

    /// `TAPECTL_TAPE_IONICE`'s value in `/etc/default/tapectl`: `-c2 -n0`,
    /// or nothing.
    pub fn ionice_text(&self) -> String {
        self.ionice.map(|i| i.to_string()).unwrap_or_default()
    }
}

/// `None` for the empty text; else an integer written as nice(1) takes it:
/// an optional `-`, then one digit, or two that do not begin with 0.
fn parse_nice(flag: &str, value: &str) -> Result<Option<i8>, ValueError> {
    if value.is_empty() {
        return Ok(None);
    }
    let refuse = || {
        let (flag, value) = named(flag, value);
        ValueError::Nice { flag, value }
    };
    let digits = value.strip_prefix('-').unwrap_or(value);
    let shaped = match digits.as_bytes() {
        [a] => a.is_ascii_digit(),
        [a, b] => a.is_ascii_digit() && *a != b'0' && b.is_ascii_digit(),
        _ => false,
    };
    if !shaped {
        return Err(refuse());
    }
    let n: i8 = value.parse().map_err(|_| refuse())?;
    if !(-20..=19).contains(&n) {
        return Err(refuse());
    }
    Ok(Some(n))
}

/// Only `-c CLASS` and `-n LEVEL`, each with its value joined (`-c2`) or as
/// the next word (`-c 2`); a repeated one, the last wins, as ionice reads it.
fn parse_ionice(flag: &str, value: &str) -> Result<Ionice, ValueError> {
    let words: Vec<&str> = value.split_whitespace().collect();
    let (mut class, mut level): (Option<&str>, Option<&str>) = (None, None);
    let joined = |word: &'_ str, option: &str| -> bool {
        word.len() == 3 && word.starts_with(option) && word.as_bytes()[2].is_ascii_digit()
    };
    let mut at = 0;
    while at < words.len() {
        let word = words[at];
        let slot = match word {
            "-c" | "-n" => {
                let Some(next) = words.get(at + 1) else {
                    let (flag, value) = named(flag, value);
                    return Err(ValueError::IoniceNeedsValue {
                        flag,
                        value,
                        option: word.to_string(),
                    });
                };
                at += 2;
                (word, *next)
            }
            _ if joined(word, "-c") || joined(word, "-n") => {
                at += 1;
                word.split_at(2)
            }
            _ => {
                let (flag, value) = named(flag, value);
                return Err(ValueError::IoniceArgument {
                    flag,
                    value,
                    argument: word.to_string(),
                });
            }
        };
        match slot {
            ("-c", v) => class = Some(v),
            (_, v) => level = Some(v),
        }
    }
    let class_number: u8 = match class {
        Some("1") => 1,
        Some("2") => 2,
        Some("3") => 3,
        other => {
            let (flag, value) = named(flag, value);
            return Err(ValueError::IoniceClass {
                flag,
                value,
                class: other.map(str::to_string),
            });
        }
    };
    let level_number = match level {
        None if class_number == 3 => None,
        None => {
            let (flag, value) = named(flag, value);
            return Err(ValueError::IoniceNeedsLevel {
                flag,
                value,
                class: class_number,
            });
        }
        Some(l) if l.len() == 1 && (b'0'..=b'7').contains(&l.as_bytes()[0]) => {
            if class_number == 3 {
                let (flag, value) = named(flag, value);
                return Err(ValueError::IoniceLevelOnIdle { flag, value });
            }
            Some(l.as_bytes()[0] - b'0')
        }
        Some(l) => {
            let (flag, value) = named(flag, value);
            return Err(ValueError::IoniceLevel {
                flag,
                value,
                level: l.to_string(),
            });
        }
    };
    Ok(Ionice {
        class: class_number,
        level: level_number,
    })
}

// ── Names ────────────────────────────────────────────────────────────────

/// A login name that goes onto a sudo command line (`usermod -aG tapectl-ops
/// LOGIN`).
///
/// The rule is the installer's for an account name
/// (`scripts/lib/install-values.sh`, `iv_name`): no whitespace, no `'`, `"`
/// or `%`, no backslash, `$`, backtick, `|` or `&`; and, since the name is a
/// word of a command line here, not empty, no control character and no
/// leading dash. Whether the account exists is the host's to say
/// ([`super::host::Host::user`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Login(String);

impl Login {
    /// Check `value`, which `flag` gave. The refusals: [`ValueError::Empty`],
    /// [`ValueError::Whitespace`], [`ValueError::ControlCharacter`],
    /// [`ValueError::QuoteOrPercent`], [`ValueError::ShellCharacter`],
    /// [`ValueError::LeadingDash`].
    pub fn new(flag: &str, value: &str) -> Result<Login, ValueError> {
        refuse_secret(flag, value)?;
        if value.is_empty() {
            return Err(ValueError::Empty {
                flag: flag.to_string(),
            });
        }
        refuse_whitespace_and_control(flag, value)?;
        let (flag, value) = named(flag, value);
        if value.contains(['\'', '"', '%']) {
            return Err(ValueError::QuoteOrPercent { flag, value });
        }
        if value.contains(['\\', '$', '`', '|', '&']) {
            return Err(ValueError::ShellCharacter { flag, value });
        }
        if value.starts_with('-') {
            return Err(ValueError::LeadingDash { flag, value });
        }
        Ok(Login(value))
    }

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A tenant's name (the operator's too), by the program's own rule,
/// [`crate::naming::validate_tenant_name`]: what `tenant add` and `init`
/// accept.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TenantName(String);

impl TenantName {
    /// Check `value`, which `flag` gave; a refusal is
    /// [`ValueError::TenantName`] with the rule's words.
    pub fn new(flag: &str, value: &str) -> Result<TenantName, ValueError> {
        refuse_secret(flag, value)?;
        crate::naming::validate_tenant_name(value).map_err(|e| ValueError::TenantName {
            flag: flag.to_string(),
            value: value.to_string(),
            why: e.to_string(),
        })?;
        Ok(TenantName(value.to_string()))
    }

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TenantName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A collection's name, by the program's own rule,
/// [`crate::collection::validate_collection_name`]: what `collection add`
/// accepts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CollectionName(String);

impl CollectionName {
    /// Check `value`, which `flag` gave; a refusal is
    /// [`ValueError::CollectionName`] with the rule's words.
    pub fn new(flag: &str, value: &str) -> Result<CollectionName, ValueError> {
        refuse_secret(flag, value)?;
        crate::collection::validate_collection_name(value).map_err(|e| {
            ValueError::CollectionName {
                flag: flag.to_string(),
                value: value.to_string(),
                why: e.to_string(),
            }
        })?;
        Ok(CollectionName(value.to_string()))
    }

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CollectionName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A location's name, as `location add` would store it: trimmed, not blank,
/// with no `,` and no `=` (they separate locations in `required_locations`
/// and `copies_at`; ADR-0012 item 357).
///
/// `location add`'s rule is private to `src/cli/location.rs`, so its three
/// lines are restated here, and the test
/// `a_location_name_is_judged_as_location_add_judges_it` holds the two to
/// the same verdict on every name it tries. When the rule is made callable,
/// this calls it.
///
/// Two refusals are this type's own, since the name is a word of a sudo line
/// here: a control character (a newline would forge a line of `setup.log`)
/// and a leading dash (clap would read `--help` before `location add` judged
/// it, and exit 0 with nothing added).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LocationName(String);

impl LocationName {
    /// Check `value`, which `flag` gave. The refusals:
    /// [`ValueError::LocationName`], and [`ValueError::ControlCharacter`] and
    /// [`ValueError::LeadingDash`].
    pub fn new(flag: &str, value: &str) -> Result<LocationName, ValueError> {
        refuse_secret(flag, value)?;
        let name = value.trim();
        let refuse = |why: &str| ValueError::LocationName {
            flag: flag.to_string(),
            value: value.to_string(),
            why: why.to_string(),
        };
        if name.is_empty() {
            return Err(refuse("must not be blank"));
        }
        if name.contains([',', '=']) {
            return Err(refuse(
                "must not contain ',' or '=' (they separate locations in required_locations \
                 and copies_at)",
            ));
        }
        let (flag, value) = named(flag, value);
        if name.chars().any(char::is_control) {
            return Err(ValueError::ControlCharacter { flag, value });
        }
        if name.starts_with('-') {
            return Err(ValueError::LeadingDash { flag, value });
        }
        Ok(LocationName(name.to_string()))
    }

    /// The name, trimmed.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LocationName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Any other single word of a command line (a cartridge's serial, a
/// process's name): not empty, no whitespace, no control character, no
/// leading dash.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Word(String);

impl Word {
    /// Check `value`, which `flag` gave. The refusals: [`ValueError::Empty`],
    /// [`ValueError::Whitespace`], [`ValueError::ControlCharacter`],
    /// [`ValueError::LeadingDash`].
    pub fn new(flag: &str, value: &str) -> Result<Word, ValueError> {
        refuse_secret(flag, value)?;
        if value.is_empty() {
            return Err(ValueError::Empty {
                flag: flag.to_string(),
            });
        }
        refuse_whitespace_and_control(flag, value)?;
        if value.starts_with('-') {
            let (flag, value) = named(flag, value);
            return Err(ValueError::LeadingDash { flag, value });
        }
        Ok(Word(value.to_string()))
    }

    /// The word.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Word {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// ── A description ────────────────────────────────────────────────────────

/// The text `tenant add --description` or `location add --description`
/// records: one argument of a command line, shown whole on the `+ sudo`
/// line and in `setup.log`.
///
/// It promises: not blank, one line (no control character, so no newline
/// and no tab), and no leading dash. It may hold spaces and any other
/// character: it is an argument, never a line of a unit or of
/// `/etc/default/tapectl`. Whitespace around it is dropped.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Description(String);

impl Description {
    /// Check `value`, which `flag` gave. The refusals: [`ValueError::Empty`],
    /// [`ValueError::ControlCharacter`], [`ValueError::LeadingDash`].
    pub fn new(flag: &str, value: &str) -> Result<Description, ValueError> {
        refuse_secret(flag, value)?;
        let trimmed = value.trim_matches(' ');
        if trimmed.is_empty() {
            return Err(ValueError::Empty {
                flag: flag.to_string(),
            });
        }
        let (flag, value) = named(flag, value);
        if trimmed.chars().any(char::is_control) {
            return Err(ValueError::ControlCharacter { flag, value });
        }
        if trimmed.starts_with('-') {
            return Err(ValueError::LeadingDash { flag, value });
        }
        Ok(Description(trimmed.to_string()))
    }

    /// The description.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Description {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// ── A ping URL ───────────────────────────────────────────────────────────

/// A healthcheck URL a scheduled job pings (ADR-0012 item 250).
///
/// It promises: it begins `http://` or `https://` with something after, and
/// holds no whitespace, no control character and no quote. It may hold a
/// `%` (a URL escapes with it): whoever writes it into a unit's
/// `Environment=` line writes `%%` there.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PingUrl(String);

impl PingUrl {
    /// Check `value`, which `flag` gave. The refusals: [`ValueError::Empty`],
    /// [`ValueError::Whitespace`], [`ValueError::ControlCharacter`],
    /// [`ValueError::Quote`], [`ValueError::UrlScheme`].
    pub fn new(flag: &str, value: &str) -> Result<PingUrl, ValueError> {
        refuse_secret(flag, value)?;
        if value.is_empty() {
            return Err(ValueError::Empty {
                flag: flag.to_string(),
            });
        }
        refuse_whitespace_and_control(flag, value)?;
        let (flag, value) = named(flag, value);
        if value.contains(['\'', '"']) {
            return Err(ValueError::Quote { flag, value });
        }
        let rest = value
            .strip_prefix("https://")
            .or_else(|| value.strip_prefix("http://"));
        if rest.is_none_or(str::is_empty) {
            return Err(ValueError::UrlScheme { flag, value });
        }
        Ok(PingUrl(value))
    }

    /// The URL.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PingUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// ── The drive's and the config's values ──────────────────────────────────

/// A drive generation (`--generation LTO-6`), by the program's own rule,
/// [`crate::media::parse_generation_or_error`]: what `drive add` accepts.
/// The text is kept as it was given.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Generation(String);

impl Generation {
    /// Check `value`, which `flag` gave; a refusal is
    /// [`ValueError::Generation`] with the rule's words.
    pub fn new(flag: &str, value: &str) -> Result<Generation, ValueError> {
        refuse_secret(flag, value)?;
        crate::media::parse_generation_or_error(value).map_err(|e| ValueError::Generation {
            flag: flag.to_string(),
            value: value.to_string(),
            why: e.to_string(),
        })?;
        Ok(Generation(value.to_string()))
    }

    /// The generation as it was given.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A size above zero (`--post-warning-bytes 99008M`), by the program's own
/// rule for a drive's `post_warning_bytes`,
/// [`crate::media::parse_capacity_to_bytes`]. The text is kept as it was
/// given (trimmed), since config.toml keeps the operator's spelling.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Size {
    text: String,
    bytes: u64,
}

impl Size {
    /// Check `value`, which `flag` gave; a refusal is [`ValueError::Size`].
    pub fn new(flag: &str, value: &str) -> Result<Size, ValueError> {
        refuse_secret(flag, value)?;
        let refuse = |why: String| ValueError::Size {
            flag: flag.to_string(),
            value: value.to_string(),
            why,
        };
        let bytes =
            crate::media::parse_capacity_to_bytes(value).map_err(|e| refuse(e.to_string()))?;
        if bytes <= 0 {
            return Err(refuse(format!("{value:?} is not above zero")));
        }
        Ok(Size {
            text: value.trim().to_string(),
            bytes: bytes as u64,
        })
    }

    /// The size as it was given.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The size in bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// `[staging] jobs`: from 1 to [`crate::staging::jobs::MAX_JOBS`], the
/// range `Config::load` holds it to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StagingJobs(usize);

impl StagingJobs {
    /// Check `value`, which `flag` gave; a refusal is
    /// [`ValueError::StagingJobs`].
    pub fn new(flag: &str, value: i64) -> Result<StagingJobs, ValueError> {
        match usize::try_from(value) {
            Ok(n) if (1..=crate::staging::jobs::MAX_JOBS).contains(&n) => Ok(StagingJobs(n)),
            _ => Err(ValueError::StagingJobs {
                flag: flag.to_string(),
                value: value.to_string(),
            }),
        }
    }

    /// The number of jobs.
    pub fn get(&self) -> usize {
        self.0
    }
}

/// How many daily catalog copies the scheduled backup keeps
/// (`TAPECTL_BACKUP_KEEP` in `/etc/default/tapectl`): 1 or more, the rule
/// the backup's own wrapper holds it to
/// (`contrib/systemd/tapectl-scheduled-backup.sh`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BackupKeep(u32);

impl BackupKeep {
    /// Check `value`, which `flag` gave; a refusal is
    /// [`ValueError::BackupKeep`].
    pub fn new(flag: &str, value: i64) -> Result<BackupKeep, ValueError> {
        match u32::try_from(value) {
            Ok(n) if n >= 1 => Ok(BackupKeep(n)),
            _ => Err(ValueError::BackupKeep {
                flag: flag.to_string(),
                value: value.to_string(),
            }),
        }
    }

    /// The number of copies.
    pub fn get(&self) -> u32 {
        self.0
    }
}

/// `[defaults] verify_interval_days`, by the program's own rule,
/// [`crate::config::validate_verify_interval_days`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VerifyIntervalDays(i64);

impl VerifyIntervalDays {
    /// Check `value`, which `flag` gave; a refusal is
    /// [`ValueError::VerifyIntervalDays`] with the rule's words.
    pub fn new(flag: &str, value: i64) -> Result<VerifyIntervalDays, ValueError> {
        crate::config::validate_verify_interval_days(value).map_err(|why| {
            ValueError::VerifyIntervalDays {
                flag: flag.to_string(),
                value: value.to_string(),
                why,
            }
        })?;
        Ok(VerifyIntervalDays(value))
    }

    /// The number of days.
    pub fn get(&self) -> i64 {
        self.0
    }
}

// ── The escrow public key ────────────────────────────────────────────────

/// How an age secret key begins, in either case.
const SECRET_KEY_PREFIX: &str = "AGE-SECRET-KEY-";

/// What `--escrow-public-key` was given: the key itself, or the file that
/// holds it.
///
/// This checks only that the value can be handed on (`init
/// --escrow-public-key VALUE`, as the service user) and that it is not a
/// secret. Whether it is a post-quantum recipient is
/// [`super::answers::Resolved::check_escrow_key`]'s to say, before the first
/// step, and `init`'s again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EscrowKey {
    /// A public key, typed out (`age1pq1…`).
    Literal(String),
    /// The file that holds one.
    File(ArgumentPath),
}

impl EscrowKey {
    /// Check `value`, which `flag` gave. A secret key is
    /// [`ValueError::SecretKey`], which never repeats it; text that begins
    /// `age1` and holds anything but lower-case letters and digits is
    /// [`ValueError::NotAPublicKey`]; anything else is a path, with
    /// [`ArgumentPath`]'s refusals.
    pub fn new(flag: &str, value: &str) -> Result<EscrowKey, ValueError> {
        refuse_secret(flag, value)?;
        let trimmed = value.trim();
        if trimmed.starts_with("age1") {
            if !trimmed
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            {
                let (flag, value) = named(flag, value);
                return Err(ValueError::NotAPublicKey { flag, value });
            }
            return Ok(EscrowKey::Literal(trimmed.to_string()));
        }
        Ok(EscrowKey::File(ArgumentPath::new(flag, value)?))
    }

    /// The value as `init --escrow-public-key` takes it.
    pub fn as_str(&self) -> &str {
        match self {
            EscrowKey::Literal(key) => key,
            EscrowKey::File(path) => path.as_str(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: &str = "--state";

    fn path(value: &str) -> Result<CheckedPath, ValueError> {
        CheckedPath::new(F, value)
    }

    #[test]
    fn a_path_for_a_unit_passes_when_it_is_plain_and_absolute() {
        for ok in [
            "/var/lib/tapectl",
            "/srv/archive_meta/tapectl-logs",
            "/srv/a_b/c.d/e-f/g+h/i:j/k@l",
            "/",
            "/dev/tape/by-id/scsi-HUJ808A5L4-nst",
        ] {
            assert_eq!(path(ok).unwrap().as_str(), ok, "{ok}");
        }
        // A trailing slash is dropped: one folder, one spelling.
        assert_eq!(path("/srv/x/").unwrap(), path("/srv/x").unwrap());
        assert_eq!(path("/srv/x/").unwrap().to_string(), "/srv/x");
        assert_eq!(
            path("/srv/x").unwrap().as_path(),
            std::path::Path::new("/srv/x")
        );
    }

    #[test]
    fn an_empty_path_is_refused() {
        assert_eq!(path(""), Err(ValueError::Empty { flag: F.into() }));
    }

    #[test]
    fn a_relative_path_is_refused() {
        for bad in ["var/lib/tapectl", "./x", "~/x", "x"] {
            assert_eq!(
                path(bad),
                Err(ValueError::NotAbsolute {
                    flag: F.into(),
                    value: bad.into()
                }),
                "{bad}"
            );
        }
    }

    #[test]
    fn whitespace_in_a_path_is_refused_a_newline_too() {
        for bad in [
            "/srv/my tapes",
            "/srv/x\ty",
            "/srv/x\ny",
            "/srv/x\n",
            "/srv/x ",
        ] {
            assert_eq!(
                path(bad),
                Err(ValueError::Whitespace {
                    flag: F.into(),
                    value: bad.into()
                }),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_control_character_in_a_path_is_refused() {
        for bad in ["/srv/x\u{1b}[0m", "/srv/x\0y", "/srv/\u{7f}"] {
            assert_eq!(
                path(bad),
                Err(ValueError::ControlCharacter {
                    flag: F.into(),
                    value: bad.into()
                }),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_quote_or_a_percent_in_a_path_is_refused() {
        for bad in ["/srv/it's", "/srv/\"x\"", "/srv/100%", "/srv/%h/x"] {
            assert_eq!(
                path(bad),
                Err(ValueError::QuoteOrPercent {
                    flag: F.into(),
                    value: bad.into()
                }),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_pipe_an_ampersand_or_a_backslash_in_a_path_is_refused() {
        for bad in ["/srv/a|b", "/srv/a&b", "/srv/a\\b"] {
            assert_eq!(
                path(bad),
                Err(ValueError::PipeAmpersandOrBackslash {
                    flag: F.into(),
                    value: bad.into()
                }),
                "{bad}"
            );
        }
    }

    /// The guarantees ledger's G6: a shell script reads the defaults file on
    /// every run.
    #[test]
    fn what_a_shell_would_read_in_a_path_is_refused() {
        for (bad, character) in [
            ("/srv/$(id)", '$'),
            ("/srv/`id`", '`'),
            ("/srv/a;b", ';'),
            ("/srv/a#b", '#'),
            ("/srv/a(b", '('),
            ("/srv/a)b", ')'),
            ("/srv/a<b", '<'),
            ("/srv/a>b", '>'),
            ("/srv/a*", '*'),
            ("/srv/a?", '?'),
            ("/srv/~a", '~'),
        ] {
            assert_eq!(
                path(bad),
                Err(ValueError::ShellSyntax {
                    flag: F.into(),
                    value: bad.into(),
                    character,
                }),
                "{bad}"
            );
        }
        // Their neighbours pass.
        for ok in [
            "/srv/a_b",
            "/srv/a!b",
            "/srv/a=b",
            "/srv/a,b",
            "/srv/{a}[b]",
        ] {
            assert_eq!(path(ok).unwrap().as_str(), ok);
        }
    }

    /// The guarantees ledger's G5: whatever the flag, a secret key is
    /// refused as one, before any other rule could repeat it.
    #[test]
    fn a_secret_key_is_refused_by_every_type_and_never_repeated() {
        const SECRET: &str =
            "AGE-SECRET-KEY-PQ-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ";
        let lower = SECRET.to_ascii_lowercase();
        let in_a_path = format!("/home/op/{SECRET}");
        let after_a_comment = format!("# created: 2026-12-27\n{SECRET}");
        for value in [SECRET, &lower, &in_a_path, &after_a_comment] {
            let refusals = [
                CheckedPath::new(F, value).unwrap_err(),
                ArgumentPath::new(F, value).unwrap_err(),
                Login::new(F, value).unwrap_err(),
                TenantName::new(F, value).unwrap_err(),
                CollectionName::new(F, value).unwrap_err(),
                LocationName::new(F, value).unwrap_err(),
                Word::new(F, value).unwrap_err(),
                Description::new(F, value).unwrap_err(),
                PingUrl::new(F, value).unwrap_err(),
                Generation::new(F, value).unwrap_err(),
                Size::new(F, value).unwrap_err(),
                EscrowKey::new(F, value).unwrap_err(),
                TapePriority::new(F, value, "--tape-ionice", "").unwrap_err(),
                TapePriority::new("--tape-nice", "", F, value).unwrap_err(),
            ];
            for e in refusals {
                assert_eq!(e, ValueError::SecretKey { flag: F.into() });
                assert!(!format!("{e} {e:?}")
                    .to_ascii_uppercase()
                    .contains("KEY-PQ-1Q"));
            }
        }
        // A name that only mentions the words is no key.
        assert!(Description::new(F, "where AGE-SECRET-KEY- files are kept").is_ok());
    }

    #[test]
    fn a_dot_component_in_a_path_is_refused_and_a_dot_in_a_name_is_not() {
        for bad in ["/var/lib/tapectl/../x", "/var/./lib", "/..", "/srv/x/."] {
            assert_eq!(
                path(bad),
                Err(ValueError::DotComponent {
                    flag: F.into(),
                    value: bad.into()
                }),
                "{bad}"
            );
        }
        for ok in ["/srv/.hidden", "/srv/a..b", "/srv/x.../y"] {
            assert!(path(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn a_child_is_checked_as_a_path_of_its_own() {
        let state = path("/var/lib/tapectl").unwrap();
        assert_eq!(
            state.child("--staging", "staging").unwrap().as_str(),
            "/var/lib/tapectl/staging"
        );
        assert_eq!(
            path("/").unwrap().child("--staging", "x").unwrap().as_str(),
            "/x"
        );
        assert!(matches!(
            state.child("--staging", "my staging"),
            Err(ValueError::Whitespace { flag, .. }) if flag == "--staging"
        ));
    }

    #[test]
    fn a_path_that_is_only_an_argument_may_hold_a_space_and_no_newline() {
        let flag = "--collection-root";
        assert_eq!(
            ArgumentPath::new(flag, "/media/My Photos (2019) 100%")
                .unwrap()
                .as_str(),
            "/media/My Photos (2019) 100%"
        );
        assert_eq!(
            ArgumentPath::new(flag, ""),
            Err(ValueError::Empty { flag: flag.into() })
        );
        assert_eq!(
            ArgumentPath::new(flag, "media/photos"),
            Err(ValueError::NotAbsolute {
                flag: flag.into(),
                value: "media/photos".into()
            })
        );
        assert_eq!(
            ArgumentPath::new(flag, "/media/a\nb"),
            Err(ValueError::ControlCharacter {
                flag: flag.into(),
                value: "/media/a\nb".into()
            })
        );
    }

    #[test]
    fn a_backup_folder_in_the_state_folder_is_refused_and_one_beside_it_is_not() {
        let state = path("/var/lib/tapectl").unwrap();
        let flag = "--backup-dir";
        for inside in [
            "/var/lib/tapectl",
            "/var/lib/tapectl/backups",
            "/var/lib/tapectl/a/b",
        ] {
            assert_eq!(
                backup_outside_state(flag, &path(inside).unwrap(), &state),
                Err(ValueError::BackupInsideState {
                    flag: flag.into(),
                    value: inside.into(),
                    state: "/var/lib/tapectl".into()
                }),
                "{inside}"
            );
        }
        // The neighbours: a name that only begins the same, the parent, and
        // another tree.
        for outside in [
            "/var/lib/tapectl-backups",
            "/var/lib",
            "/var/backups/tapectl",
            "/",
        ] {
            assert_eq!(
                backup_outside_state(flag, &path(outside).unwrap(), &state),
                Ok(()),
                "{outside}"
            );
        }
        // The state folder with a trailing slash is the same folder.
        assert!(backup_outside_state(
            flag,
            &path("/var/lib/tapectl/b").unwrap(),
            &path("/var/lib/tapectl/").unwrap()
        )
        .is_err());
    }

    fn priority(nice: &str, ionice: &str) -> Result<TapePriority, ValueError> {
        TapePriority::new("--tape-nice", nice, "--tape-ionice", ionice)
    }

    #[test]
    fn a_nice_value_is_an_integer_from_minus_20_to_19_or_empty() {
        for (text, want) in [
            ("-20", -20),
            ("-19", -19),
            ("-10", -10),
            ("-1", -1),
            ("-0", 0),
            ("0", 0),
            ("9", 9),
            ("10", 10),
            ("19", 19),
        ] {
            assert_eq!(priority(text, "").unwrap().nice(), Some(want), "{text}");
        }
        assert_eq!(priority("", "").unwrap(), TapePriority::OFF);
        for bad in [
            "20", "-21", "100", "-100", "+5", "05", "00", "-05", " 5", "5 ", "5.0", "ten", "-",
            "--5", "0x5", " ",
        ] {
            assert_eq!(
                priority(bad, ""),
                Err(ValueError::Nice {
                    flag: "--tape-nice".into(),
                    value: bad.into()
                }),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_priority_texts_are_what_the_defaults_file_carries() {
        let p = priority("-10", "-c2 -n0").unwrap();
        assert_eq!(p.nice_text(), "-10");
        assert_eq!(p.ionice_text(), "-c2 -n0");
        assert_eq!(p.ionice().unwrap().argv(), ["-c2", "-n0"]);
        assert_eq!(p.ionice().unwrap().class_name(), "best-effort");
        // Each spelling ionice takes becomes the one spelling.
        for spelled in [
            "-c 2 -n 0",
            "-n0 -c2",
            "  -c2   -n0 ",
            "-c 2 -n0",
            "-c1 -c2 -n7 -n0",
        ] {
            assert_eq!(priority("-10", spelled).unwrap().ionice_text(), "-c2 -n0");
        }
        let idle = priority("5", "-c3").unwrap().ionice().unwrap();
        assert_eq!((idle.class(), idle.level()), (3, None));
        assert_eq!(idle.to_string(), "-c3");
        assert_eq!(idle.class_name(), "idle");
        let realtime = priority("5", "-c1 -n7").unwrap().ionice().unwrap();
        assert_eq!((realtime.class(), realtime.level()), (1, Some(7)));
        assert_eq!(realtime.class_name(), "realtime");
        // No ionice arguments: the nice value alone.
        let nice_only = priority("-10", "").unwrap();
        assert_eq!(nice_only.ionice(), None);
        assert_eq!(nice_only.ionice_text(), "");
        assert_eq!(TapePriority::OFF.nice_text(), "");
    }

    #[test]
    fn with_the_raise_off_the_ionice_arguments_are_not_read() {
        assert_eq!(priority("", "rm -rf /").unwrap(), TapePriority::OFF);
        // Positive control: the same text is refused once the raise is on.
        assert!(priority("-10", "rm -rf /").is_err());
    }

    fn ionice_error(ionice: &str) -> ValueError {
        priority("-10", ionice).unwrap_err()
    }

    fn named_ionice(ionice: &str) -> (String, String) {
        ("--tape-ionice".to_string(), ionice.to_string())
    }

    #[test]
    fn an_ionice_option_with_nothing_after_it_is_refused() {
        for (text, option) in [("-c", "-c"), ("-c2 -n", "-n"), ("-n0 -c", "-c")] {
            let (flag, value) = named_ionice(text);
            assert_eq!(
                ionice_error(text),
                ValueError::IoniceNeedsValue {
                    flag,
                    value,
                    option: option.into()
                }
            );
        }
    }

    #[test]
    fn an_ionice_argument_that_is_not_a_class_or_a_level_is_refused() {
        for (text, argument) in [
            ("-c2 -n0 -p 1", "-p"),
            ("-c2 -n0 ; reboot", ";"),
            ("-c22", "-c22"),
            ("-n10 -c2", "-n10"),
            ("-cx", "-cx"),
            ("--class 2", "--class"),
            ("2", "2"),
            ("-t -c2 -n0", "-t"),
        ] {
            let (flag, value) = named_ionice(text);
            assert_eq!(
                ionice_error(text),
                ValueError::IoniceArgument {
                    flag,
                    value,
                    argument: argument.into()
                },
                "{text}"
            );
        }
    }

    #[test]
    fn an_ionice_class_is_1_2_or_3() {
        for (text, class) in [
            ("-n0", None),
            (" ", None),
            ("-c0 -n0", Some("0")),
            ("-c4 -n0", Some("4")),
            ("-c best-effort -n0", Some("best-effort")),
        ] {
            let (flag, value) = named_ionice(text);
            assert_eq!(
                ionice_error(text),
                ValueError::IoniceClass {
                    flag,
                    value,
                    class: class.map(str::to_string)
                },
                "{text}"
            );
        }
    }

    #[test]
    fn an_ionice_class_1_or_2_needs_a_level() {
        for (text, class) in [("-c1", 1), ("-c 2", 2)] {
            let (flag, value) = named_ionice(text);
            assert_eq!(
                ionice_error(text),
                ValueError::IoniceNeedsLevel { flag, value, class }
            );
        }
    }

    #[test]
    fn the_idle_ionice_class_takes_no_level() {
        let (flag, value) = named_ionice("-c3 -n0");
        assert_eq!(
            ionice_error("-c3 -n0"),
            ValueError::IoniceLevelOnIdle { flag, value }
        );
        assert!(priority("-10", "-c3").is_ok(), "the passing neighbour");
    }

    #[test]
    fn an_ionice_level_is_0_to_7() {
        for (text, level) in [
            ("-c2 -n8", "8"),
            ("-c2 -n 9", "9"),
            ("-c2 -n 10", "10"),
            ("-c2 -n high", "high"),
            ("-c3 -n 8", "8"),
        ] {
            let (flag, value) = named_ionice(text);
            assert_eq!(
                ionice_error(text),
                ValueError::IoniceLevel {
                    flag,
                    value,
                    level: level.into()
                },
                "{text}"
            );
        }
        for ok in ["-c2 -n0", "-c2 -n7", "-c1 -n 4"] {
            assert!(priority("-10", ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn a_login_follows_the_installers_rule_for_an_account_name() {
        let flag = "--operator-login";
        for ok in ["mikmorg", "m.morgan", "svc_tape-1", "a"] {
            assert_eq!(Login::new(flag, ok).unwrap().as_str(), ok);
        }
        let named = |value: &str| (flag.to_string(), value.to_string());
        assert_eq!(
            Login::new(flag, ""),
            Err(ValueError::Empty { flag: flag.into() })
        );
        for bad in ["mik morg", "mik\tmorg", "mikmorg\n"] {
            let (flag, value) = named(bad);
            assert_eq!(
                Login::new(&flag, bad),
                Err(ValueError::Whitespace { flag, value })
            );
        }
        let (f, v) = named("mik\u{7}");
        assert_eq!(
            Login::new(flag, "mik\u{7}"),
            Err(ValueError::ControlCharacter { flag: f, value: v })
        );
        for bad in ["mik'morg", "mik\"morg", "mik%morg"] {
            let (flag, value) = named(bad);
            assert_eq!(
                Login::new(&flag, bad),
                Err(ValueError::QuoteOrPercent { flag, value })
            );
        }
        for bad in ["mik\\morg", "$USER", "`id`", "a|b", "a&b"] {
            let (flag, value) = named(bad);
            assert_eq!(
                Login::new(&flag, bad),
                Err(ValueError::ShellCharacter { flag, value })
            );
        }
        let (f, v) = named("-G");
        assert_eq!(
            Login::new(flag, "-G"),
            Err(ValueError::LeadingDash { flag: f, value: v })
        );
    }

    #[test]
    fn a_tenant_name_is_judged_by_the_programs_rule() {
        let flag = "tenant.name";
        for ok in ["parents", "family", "mikmorg", "ring_2"] {
            assert_eq!(TenantName::new(flag, ok).unwrap().as_str(), ok);
            assert!(crate::naming::validate_tenant_name(ok).is_ok());
        }
        for bad in ["", "a/b", "..", "-x", ".hidden", "two words", "naïve"] {
            let rule = crate::naming::validate_tenant_name(bad)
                .expect_err("positive control: the program's rule refuses it");
            assert_eq!(
                TenantName::new(flag, bad),
                Err(ValueError::TenantName {
                    flag: flag.into(),
                    value: bad.into(),
                    why: rule.to_string()
                }),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_collection_name_is_judged_by_the_programs_rule() {
        let flag = "collection.name";
        for ok in ["keepsake", "photos-2019", "tv"] {
            assert_eq!(CollectionName::new(flag, ok).unwrap().as_str(), ok);
        }
        for bad in ["", "a/b", "2019", "..", "two words"] {
            let rule = crate::collection::validate_collection_name(bad)
                .expect_err("positive control: the program's rule refuses it");
            assert_eq!(
                CollectionName::new(flag, bad),
                Err(ValueError::CollectionName {
                    flag: flag.into(),
                    value: bad.into(),
                    why: rule.to_string()
                }),
                "{bad}"
            );
        }
    }

    /// `location add`'s verdict on `name`, asked of the command itself in a
    /// dry run on an empty catalog.
    fn location_add_accepts(name: &str) -> bool {
        let conn = crate::db::open_memory().unwrap();
        crate::cli::location::run(
            &conn,
            &crate::cli::location::LocationCommands::Add {
                name: name.to_string(),
                description: None,
                kind: "shelf".to_string(),
            },
            crate::cli::Globals {
                json: false,
                dry_run: true,
                yes: false,
            },
        )
        .is_ok()
    }

    #[test]
    fn a_location_name_is_judged_as_location_add_judges_it() {
        let flag = "--location";
        let names = [
            "home",
            "offsite",
            "home2-rack",
            "parents house",
            "  padded  ",
            "mid-dash",
            "a/b",
            "",
            "   ",
            "a,b",
            "a=b",
            ",",
            "=",
            "shelf=1,2",
        ];
        let (mut accepted, mut refused) = (0, 0);
        for name in names {
            let ours = LocationName::new(flag, name);
            assert_eq!(
                ours.is_ok(),
                location_add_accepts(name),
                "{name:?}: values.rs and `location add` disagree"
            );
            match ours {
                Ok(checked) => {
                    accepted += 1;
                    assert_eq!(checked.as_str(), name.trim());
                }
                Err(e) => {
                    refused += 1;
                    assert!(
                        matches!(&e, ValueError::LocationName { flag: f, value, .. }
                            if f == flag && value == name),
                        "{e:?}"
                    );
                }
            }
        }
        assert!(accepted >= 6 && refused >= 6, "both verdicts were tried");
    }

    /// Stricter than `location add` by these alone: they never get as far as
    /// its rule, or forge a line of the record.
    #[test]
    fn a_location_name_is_no_option_and_one_line() {
        let flag = "location.name";
        for dash in ["--help", "-dash", " -x"] {
            assert_eq!(
                LocationName::new(flag, dash),
                Err(ValueError::LeadingDash {
                    flag: flag.into(),
                    value: dash.into()
                })
            );
        }
        for control in ["rack\n+ sudo rm", "a\tb", "a\u{1b}[2J", "a\u{0}b"] {
            assert_eq!(
                LocationName::new(flag, control),
                Err(ValueError::ControlCharacter {
                    flag: flag.into(),
                    value: control.into()
                })
            );
        }
        assert_eq!(
            LocationName::new(flag, "rack-2\n").unwrap().as_str(),
            "rack-2"
        );
    }

    #[test]
    fn a_word_is_one_argument_that_is_not_an_option() {
        let flag = "--rehearse-serial";
        for ok in ["EW7VWMVKF6", "Runner.Worker", "java", "a_b-c"] {
            assert_eq!(Word::new(flag, ok).unwrap().as_str(), ok);
        }
        assert_eq!(
            Word::new(flag, ""),
            Err(ValueError::Empty { flag: flag.into() })
        );
        assert_eq!(
            Word::new(flag, "EW7 VWM"),
            Err(ValueError::Whitespace {
                flag: flag.into(),
                value: "EW7 VWM".into()
            })
        );
        assert_eq!(
            Word::new(flag, "EW7\u{0}"),
            Err(ValueError::ControlCharacter {
                flag: flag.into(),
                value: "EW7\u{0}".into()
            })
        );
        assert_eq!(
            Word::new(flag, "--force"),
            Err(ValueError::LeadingDash {
                flag: flag.into(),
                value: "--force".into()
            })
        );
    }

    #[test]
    fn a_description_is_one_line_and_not_an_option() {
        let flag = "tenant.description";
        for (given, kept) in [
            ("family keepsakes", "family keepsakes"),
            (
                "parents \u{2014} the second ring",
                "parents \u{2014} the second ring",
            ),
            ("  copy 2, away from home2 ", "copy 2, away from home2"),
            (
                "it's 100% \"ours\" & theirs | $HOME",
                "it's 100% \"ours\" & theirs | $HOME",
            ),
            ("a - b", "a - b"),
        ] {
            assert_eq!(Description::new(flag, given).unwrap().as_str(), kept);
        }
        for blank in ["", "   "] {
            assert_eq!(
                Description::new(flag, blank),
                Err(ValueError::Empty { flag: flag.into() })
            );
        }
        for control in ["two\nlines", "a\tb", "bell\u{7}", "nul\u{0}"] {
            assert_eq!(
                Description::new(flag, control),
                Err(ValueError::ControlCharacter {
                    flag: flag.into(),
                    value: control.into()
                }),
                "{control:?}"
            );
        }
        for dash in ["-x", "--description", " -x"] {
            assert_eq!(
                Description::new(flag, dash),
                Err(ValueError::LeadingDash {
                    flag: flag.into(),
                    value: dash.into()
                })
            );
        }
    }

    #[test]
    fn a_ping_url_is_http_or_https_with_no_whitespace_or_quote() {
        let flag = "ping-url";
        for ok in [
            "https://hc-ping.com/1b2c3d4e-0000-4000-8000-123456789abc",
            "http://10.0.0.5:8000/ping/tapectl?job=backup&x=%20y",
            "https://h",
        ] {
            assert_eq!(PingUrl::new(flag, ok).unwrap().as_str(), ok);
        }
        let named = |value: &str| (flag.to_string(), value.to_string());
        assert_eq!(
            PingUrl::new(flag, ""),
            Err(ValueError::Empty { flag: flag.into() })
        );
        for bad in [
            "ftp://hc-ping.com/x",
            "hc-ping.com/x",
            "https:/hc-ping.com",
            "https://",
            "http://",
            "HTTPS://hc-ping.com/x",
            "file:///etc/passwd",
        ] {
            let (flag, value) = named(bad);
            assert_eq!(
                PingUrl::new(&flag, bad),
                Err(ValueError::UrlScheme { flag, value }),
                "{bad}"
            );
        }
        for bad in [
            "https://hc-ping.com/a b",
            "https://hc-ping.com/a\n",
            "https://x\ty",
        ] {
            let (flag, value) = named(bad);
            assert_eq!(
                PingUrl::new(&flag, bad),
                Err(ValueError::Whitespace { flag, value }),
                "{bad:?}"
            );
        }
        for bad in ["https://hc-ping.com/'x'", "https://hc-ping.com/\"x\""] {
            let (flag, value) = named(bad);
            assert_eq!(
                PingUrl::new(&flag, bad),
                Err(ValueError::Quote { flag, value }),
                "{bad}"
            );
        }
        let (f, v) = named("https://x/\u{1b}");
        assert_eq!(
            PingUrl::new(flag, "https://x/\u{1b}"),
            Err(ValueError::ControlCharacter { flag: f, value: v })
        );
    }

    #[test]
    fn a_generation_is_one_the_program_knows() {
        let flag = "--generation";
        for ok in ["LTO-6", "LTO-8"] {
            assert_eq!(Generation::new(flag, ok).unwrap().as_str(), ok);
        }
        for bad in ["", "DLT", "LTO-99", "--force"] {
            assert!(
                matches!(
                    Generation::new(flag, bad),
                    Err(ValueError::Generation { flag: f, value, .. }) if f == flag && value == bad
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_size_is_one_the_program_reads_and_above_zero() {
        let flag = "--post-warning-bytes";
        let size = Size::new(flag, "99008M").unwrap();
        assert_eq!(size.as_str(), "99008M");
        assert_eq!(size.bytes(), 99_008_000_000);
        assert_eq!(Size::new(flag, "1").unwrap().bytes(), 1);
        for bad in ["", "0", "lots", "-5M", "5 potatoes"] {
            assert!(
                matches!(
                    Size::new(flag, bad),
                    Err(ValueError::Size { flag: f, value, .. }) if f == flag && value == bad
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn staging_jobs_are_from_1_to_the_programs_ceiling() {
        let flag = "--staging-jobs";
        let max = crate::staging::jobs::MAX_JOBS as i64;
        assert_eq!(StagingJobs::new(flag, 1).unwrap().get(), 1);
        assert_eq!(StagingJobs::new(flag, 2).unwrap().get(), 2);
        assert_eq!(StagingJobs::new(flag, max).unwrap().get(), max as usize);
        for bad in [0, -1, max + 1, i64::MAX] {
            assert_eq!(
                StagingJobs::new(flag, bad),
                Err(ValueError::StagingJobs {
                    flag: flag.into(),
                    value: bad.to_string()
                })
            );
        }
    }

    #[test]
    fn a_backup_keep_count_is_1_or_more() {
        let flag = "--backup-keep";
        assert_eq!(BackupKeep::new(flag, 1).unwrap().get(), 1);
        assert_eq!(BackupKeep::new(flag, 14).unwrap().get(), 14);
        assert_eq!(BackupKeep::new(flag, 3650).unwrap().get(), 3650);
        for bad in [0, -1, i64::from(u32::MAX) + 1, i64::MIN] {
            assert_eq!(
                BackupKeep::new(flag, bad),
                Err(ValueError::BackupKeep {
                    flag: flag.into(),
                    value: bad.to_string()
                })
            );
        }
    }

    #[test]
    fn a_verify_interval_is_judged_by_the_programs_rule() {
        let flag = "--verify-interval-days";
        assert_eq!(VerifyIntervalDays::new(flag, 365).unwrap().get(), 365);
        assert_eq!(VerifyIntervalDays::new(flag, 1).unwrap().get(), 1);
        for bad in [0, -1] {
            let rule = crate::config::validate_verify_interval_days(bad)
                .expect_err("positive control: the program's rule refuses it");
            assert_eq!(
                VerifyIntervalDays::new(flag, bad),
                Err(ValueError::VerifyIntervalDays {
                    flag: flag.into(),
                    value: bad.to_string(),
                    why: rule
                })
            );
        }
    }

    #[test]
    fn an_escrow_key_is_a_public_key_or_a_file_and_a_secret_is_never_repeated() {
        let flag = "--escrow-public-key";
        assert_eq!(
            EscrowKey::new(flag, "age1pq1qqqsz3xk0").unwrap(),
            EscrowKey::Literal("age1pq1qqqsz3xk0".into())
        );
        assert_eq!(
            EscrowKey::new(flag, " age1pq1qqqsz3xk0\n")
                .unwrap()
                .as_str(),
            "age1pq1qqqsz3xk0"
        );
        let file = EscrowKey::new(flag, "/etc/tapectl/escrow.pub").unwrap();
        assert_eq!(file.as_str(), "/etc/tapectl/escrow.pub");
        assert!(matches!(file, EscrowKey::File(_)));
        for secret in [
            "AGE-SECRET-KEY-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ",
            "age-secret-key-pq-1abcdef",
            "  AGE-SECRET-KEY-1XYZ",
        ] {
            let err = EscrowKey::new(flag, secret).unwrap_err();
            assert_eq!(err, ValueError::SecretKey { flag: flag.into() });
            let said = format!("{err} {err:?}");
            assert!(
                !said.to_ascii_uppercase().contains("AGE-SECRET-KEY-"),
                "the secret is never repeated: {said}"
            );
        }
        assert_eq!(
            EscrowKey::new(flag, "age1pq1 qqq"),
            Err(ValueError::NotAPublicKey {
                flag: flag.into(),
                value: "age1pq1 qqq".into()
            })
        );
        assert_eq!(
            EscrowKey::new(flag, "age1PQ1QQQ"),
            Err(ValueError::NotAPublicKey {
                flag: flag.into(),
                value: "age1PQ1QQQ".into()
            })
        );
        assert_eq!(
            EscrowKey::new(flag, "escrow.pub"),
            Err(ValueError::NotAbsolute {
                flag: flag.into(),
                value: "escrow.pub".into()
            })
        );
    }

    #[test]
    fn every_refusal_names_its_flag() {
        let errors = [
            path("").unwrap_err(),
            path("x").unwrap_err(),
            path("/a b").unwrap_err(),
            path("/a\0").unwrap_err(),
            path("/a%").unwrap_err(),
            path("/a|").unwrap_err(),
            path("/a$").unwrap_err(),
            path("/a/..").unwrap_err(),
        ];
        for e in errors {
            assert_eq!(e.flag(), F, "{e:?}");
            assert!(e.to_string().contains(F), "{e}");
        }
        assert_eq!(ionice_error("-c9 -n0").flag(), "--tape-ionice");
        assert_eq!(priority("99", "").unwrap_err().flag(), "--tape-nice");
        assert_eq!(
            EscrowKey::new("--escrow-public-key", "AGE-SECRET-KEY-1X")
                .unwrap_err()
                .flag(),
            "--escrow-public-key"
        );
    }
}
