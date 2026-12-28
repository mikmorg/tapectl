//! `tapectl status`: the home screen (ADR-0012 item 213). The home and why
//! it was chosen; what is running and how the last sessions ended, from the
//! session logs (issue #393); the units by state, the volumes due a verify
//! and at most three next commands, from the catalog.
//!
//! On a production host the catalog, the keys and the session logs live
//! under the service user's home, and live progress prints only on the
//! terminal that started the command. The operator's own account — or an
//! agent helping them — could not tell a running write's phase or a
//! finished one's outcome without sudo; on 2026-10-01 L6-0001's sealed and
//! confirmed write was invisible until the CTO ran a sudo script, and an
//! agent misread it as having ended early.
//!
//! The sessions come from the logs folder alone, which `[ops] group` makes
//! readable to one group (`config::OpsConfig`), so a member of that group
//! sees a live session's phase and progress and the last sessions'
//! outcomes. The catalog stays closed to that group: for an account that
//! may not open it, `status` shows the home and the sessions and says the
//! overview needs the service user, and exits 0, because that is all such
//! an account is meant to see (the 1.9.0 coordinator's OQ9). It exits 2 only
//! when the catalog cannot be read for a reason nobody designed: missing
//! (not initialized) or corrupt (OQ6); a busy one is 75, "run it again", as
//! for every command that opens the catalog (finding U6). Every session writes its
//! progress line to its log once per interval (`progress::DEFAULT_INTERVAL`),
//! whatever its display, so the newest `progress:` line is never more than
//! that old.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Serialize;

use crate::config::Config;
use crate::error::{Result, TapectlError, EXIT_CATALOG_BUSY, EXIT_ERROR, EXIT_SUCCESS};
use crate::setup::system::places::SystemPlaces;
use crate::setup::system::service::surroundings;
use crate::setup::system::state::{escrow_mark_file, read_rehearsal, Surroundings, REHEARSALS_DIR};
use crate::startup::Startup;

/// One session, as its log tells it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionStatus {
    /// The log's name without `.log` — also the `phase_timings.session`.
    pub session: String,
    pub log: String,
    /// The command line's name for the session, e.g. `volume write L6-0001`.
    pub command: Option<String>,
    pub tapectl_version: Option<String>,
    pub pid: Option<u32>,
    /// UTC, as the log stamps it.
    pub started_at: Option<String>,
    /// UTC timestamp of the last line.
    pub last_line_at: Option<String>,
    /// `state` (and `outcome`, when it ended with one) at the top level.
    #[serde(flatten)]
    pub state: State,
    /// The phase running now (live) or when the log stopped.
    pub phase: Option<String>,
    /// The newest `progress:` line, without the prefix, and when.
    pub progress: Option<String>,
    pub progress_at: Option<String>,
    /// Every finished phase's one-line summary, in order.
    pub phases: Vec<String>,
}

/// How a session stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    /// No end line and its process is alive.
    Running,
    /// It finished and recorded how: `ok`, or the error it failed with.
    Ended { outcome: String },
    /// It ended (an end line) before tapectl recorded outcomes (< this
    /// version), so the log does not say whether it succeeded.
    EndedUnrecorded,
    /// No end line and no such process: killed (`kill -9`, the OOM killer),
    /// crashed or lost power. The catalog's startup sweep recovers whatever
    /// it was doing on the next command.
    Vanished,
    /// No end line, `/proc` shows no such process, and the log was written
    /// within [`STALE_AFTER`]: the writer is most likely running where this
    /// account cannot see it — `/proc` mounted `hidepid`, or another PID
    /// namespace. A session that is really gone is told apart only by time,
    /// so it reads this way until its log goes quiet past that.
    ProcessNotVisible,
}

/// How long a log with no end line may be quiet before a writer this
/// account cannot see in `/proc` is taken for gone: a few progress
/// intervals, since every session writes its progress line once per
/// [`crate::progress::DEFAULT_INTERVAL`] whatever its display.
pub const STALE_AFTER: std::time::Duration =
    std::time::Duration::from_secs(4 * crate::progress::DEFAULT_INTERVAL.as_secs());

/// Read one log's text into a [`SessionStatus`]. `alive` says whether a
/// pid is a running tapectl as `/proc` shows it, and `now` is the time the
/// log's last line is aged against (both injected so the parse is
/// testable).
pub fn parse_log(
    session: &str,
    log: &Path,
    text: &str,
    alive: impl Fn(u32) -> bool,
    now: chrono::DateTime<chrono::Utc>,
) -> SessionStatus {
    let mut s = SessionStatus {
        session: session.to_string(),
        log: log.display().to_string(),
        command: None,
        tapectl_version: None,
        pid: None,
        started_at: None,
        last_line_at: None,
        state: State::Vanished,
        phase: None,
        progress: None,
        progress_at: None,
        phases: Vec::new(),
    };
    let mut open: Vec<String> = Vec::new();
    let mut ended = false;
    let mut result: Option<String> = None;
    let mut exit_code: Option<i32> = None;
    for line in text.lines() {
        let Some((ts, msg)) = split_line(line) else {
            continue;
        };
        s.last_line_at = Some(ts.to_string());
        if let Some(rest) = msg.strip_prefix("session start: ") {
            s.started_at = Some(ts.to_string());
            // `<command> (tapectl <ver>, pid <pid>, display <d>)`
            if let Some((cmd, meta)) = rest.rsplit_once(" (tapectl ") {
                s.command = Some(cmd.to_string());
                // The version itself holds ", " in a stamped build
                // (`1.1.0 (v1.1.0, 2026-10-13)`), so split at ", pid ",
                // never at the first comma: that read `2026-10-13)` as the
                // pid and called every running session killed (home2,
                // 2026-10-14, a live `volume write`).
                let meta = meta.strip_suffix(')').unwrap_or(meta);
                match meta.rsplit_once(", pid ") {
                    Some((version, rest)) => {
                        s.tapectl_version = Some(version.to_string());
                        s.pid = rest.split(", ").next().and_then(|p| p.parse().ok());
                    }
                    None => s.tapectl_version = Some(meta.to_string()),
                }
            } else {
                s.command = Some(rest.to_string());
            }
        } else if let Some(rest) = msg.strip_prefix("phase start: ") {
            let name = rest.split(" (").next().unwrap_or(rest).to_string();
            open.push(name);
        } else if let Some(rest) = msg.strip_prefix("phase end: ") {
            let name = rest.split_whitespace().next().unwrap_or("").to_string();
            if let Some(i) = open.iter().rposition(|p| *p == name) {
                open.remove(i);
            }
            s.phases.push(rest.trim().to_string());
        } else if let Some(rest) = msg.strip_prefix("progress: ") {
            // `progress: done: …` lines are a display summary, not a state.
            if !rest.starts_with("done:") && !rest.starts_with("FAILED:") {
                s.progress = Some(rest.to_string());
                s.progress_at = Some(ts.to_string());
            }
        } else if let Some(rest) = msg.strip_prefix("session result: ") {
            result = Some(rest.to_string());
        } else if let Some(rest) = msg.strip_prefix("session exit with code ") {
            exit_code = rest.split_whitespace().next().and_then(|c| c.parse().ok());
            ended = true;
        } else if is_end_line(msg) {
            ended = true;
        }
    }
    s.phase = open.last().cloned();
    s.state = if ended {
        match (result, exit_code) {
            (Some(r), None | Some(0)) => State::Ended { outcome: r },
            (Some(r), Some(code)) if r == "ok" => State::Ended {
                outcome: format!("exit {code}"),
            },
            (Some(r), Some(_)) => State::Ended { outcome: r },
            (None, Some(code)) => State::Ended {
                outcome: if code == 0 {
                    "ok".to_string()
                } else {
                    format!("exit {code}")
                },
            },
            (None, None) => State::EndedUnrecorded,
        }
    } else if s.pid.is_some_and(&alive) {
        State::Running
    } else if s.pid.is_some() && written_within(s.last_line_at.as_deref(), now, STALE_AFTER) {
        // Issue #393: `/proc` cannot tell a process hidden from this account
        // (hidepid, another PID namespace) from one that is gone; a log
        // still being written can.
        State::ProcessNotVisible
    } else {
        State::Vanished
    };
    s
}

/// One of ours: `<RFC 3339 UTC> <message>`, split into its stamp and
/// message. Anything else (a tracing line wrapped across lines) is not.
fn split_line(line: &str) -> Option<(&str, &str)> {
    let (ts, msg) = line.split_once(' ')?;
    (ts.len() >= 20 && ts.ends_with('Z') && ts.as_bytes()[4] == b'-').then_some((ts, msg))
}

/// Whether `msg` is a session's end line: the session's own, or the one
/// written before a `process::exit`.
fn is_end_line(msg: &str) -> bool {
    msg.starts_with("session end after ") || msg.starts_with("session exit with code ")
}

/// Whether any line of `text` is an end line. `text` may be a log's tail
/// with a partial first line, which matches only if it is a whole line of
/// ours anyway.
fn has_end_line(text: &str) -> bool {
    text.lines()
        .filter_map(split_line)
        .any(|(_, msg)| is_end_line(msg))
}

/// Whether the RFC 3339 stamp `at` is no older than `within` at `now`. An
/// unreadable stamp, or none, is not recent.
fn written_within(
    at: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
    within: std::time::Duration,
) -> bool {
    let Some(at) = at.and_then(|a| chrono::DateTime::parse_from_rfc3339(a).ok()) else {
        return false;
    };
    let age = now.signed_duration_since(at.with_timezone(&chrono::Utc));
    chrono::Duration::from_std(within).is_ok_and(|w| age <= w)
}

/// Whether `pid` is a running tapectl: `/proc/<pid>` exists and, where its
/// `comm` is readable, names tapectl (a recycled pid running something else
/// is not this session).
pub fn tapectl_is_running(pid: u32) -> bool {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    if !proc_dir.exists() {
        return false;
    }
    match std::fs::read_to_string(proc_dir.join("comm")) {
        Ok(comm) => comm.trim().starts_with("tapectl"),
        Err(_) => true,
    }
}

/// How much of a log's end [`read_sessions`] reads to tell a finished
/// session from one that may be running. The end line is written last, or
/// nearly (a tracing line can land after it); a log with more than this
/// past its end line is read in full, never misjudged.
const TAIL_BYTES: u64 = 16 * 1024;

/// The sessions to show: every running one, whatever its age, and the
/// `last` newest that are not running, newest first.
///
/// Every log is looked at, not only the newest few: a running command can
/// have any number of newer logs after it (its own child sessions, one per
/// unit of a `--jobs` stage; timers; other commands), and the logs are
/// never pruned (ADR-0012 2026-10-07 item 13). So once the finished list is
/// full, a log is read in full only when its tail has no end line.
pub fn read_sessions(logs_dir: &Path, last: usize) -> Result<Vec<SessionStatus>> {
    read_sessions_of(logs_dir, last, None)
}

/// [`read_sessions`]; `config_file` is a split layout's config, for the
/// message of logs this account cannot read.
fn read_sessions_of(
    logs_dir: &Path,
    last: usize,
    config_file: Option<&Path>,
) -> Result<Vec<SessionStatus>> {
    let unreadable = |e: &std::io::Error| unreadable(logs_dir, e, config_file);
    let entries = std::fs::read_dir(logs_dir).map_err(|e| unreadable(&e))?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| unreadable(&e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // `setup --system` keeps its own record there, `setup.log`: no session.
        if name.ends_with(".log") && name.starts_with(|c: char| c.is_ascii_digit()) {
            names.push(name);
        }
    }
    // Names begin with the UTC start (`20260930T120000Z-…`): name order is
    // start order.
    names.sort();
    names.reverse();
    let mut out = Vec::new();
    let mut finished = 0;
    for name in names {
        let path = logs_dir.join(&name);
        // Once the finished list is full, only a log that may be running
        // is worth reading: one whose tail has no end line. A log that
        // cannot be read is not one (it is named, below, only while the
        // finished list has room).
        if finished >= last && !matches!(read_tail(&path), Ok(tail) if !has_end_line(&tail)) {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            // A log the reader may not open (created before `[ops] group`
            // was set, so mode 0600) is named, not skipped silently.
            Err(e) => {
                let mut s = parse_log(
                    name.trim_end_matches(".log"),
                    &path,
                    "",
                    |_| false,
                    chrono::Utc::now(),
                );
                s.state = State::Ended {
                    outcome: format!("unreadable: {e}"),
                };
                if finished < last {
                    out.push(s);
                    finished += 1;
                }
                continue;
            }
        };
        // A log an older tapectl wrote may hold a secret typed where a key
        // file's path belonged.
        let s = parse_log(
            name.trim_end_matches(".log"),
            &path,
            &crate::crypto::keys::without_secret_keys(&text),
            tapectl_is_running,
            chrono::Utc::now(),
        );
        if s.is_probably_running() {
            out.push(s);
        } else if finished < last {
            out.push(s);
            finished += 1;
        }
    }
    Ok(out)
}

/// The last [`TAIL_BYTES`] of `path`, lossily decoded: the cut can fall
/// inside a character or a line, and [`has_end_line`] allows for both.
fn read_tail(path: &Path) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
    let mut buf = Vec::new();
    f.take(TAIL_BYTES).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

impl SessionStatus {
    /// Running, or a writer this account cannot see whose log is still
    /// being written: listed under `running:` either way.
    fn is_probably_running(&self) -> bool {
        matches!(self.state, State::Running | State::ProcessNotVisible)
    }
}

fn unreadable(dir: &Path, e: &std::io::Error, config_file: Option<&Path>) -> TapectlError {
    if let Some(config_file) = config_file {
        return TapectlError::Other(format!(
            "cannot read the session logs in {}: {e}. They belong to the user tapectl runs \
             as; another account reads them as a member of the group named by `[ops] group` \
             in {} (docs/operator-guide.md, \"Watching from another account\").",
            dir.display(),
            config_file.display()
        ));
    }
    TapectlError::Other(format!(
        "cannot read the session logs in {}: {e}. They belong to the user tapectl runs \
         as; another account reads them as a member of the group named by `[ops] group` \
         in that home's config.toml (docs/operator-guide.md, \"Watching from another \
         account\"). Point at the home with --home or TAPECTL_HOME.",
        dir.display()
    ))
}

/// A session's time as the human screen shows times (item 212: one format,
/// labelled UTC), `?` when the log did not say.
fn shown_time(at: Option<&str>) -> String {
    at.map_or_else(|| "?".to_string(), crate::render::table_time)
}

/// The human rendering.
pub fn render(logs_dir: &Path, sessions: &[SessionStatus]) -> String {
    let mut out = format!("session logs: {}\n", logs_dir.display());
    let running: Vec<&SessionStatus> = sessions
        .iter()
        .filter(|s| s.is_probably_running())
        .collect();
    if running.is_empty() {
        out.push_str("running: nothing\n");
    }
    for s in &running {
        out.push_str(&format!(
            "running: {} (pid {}), started {}\n",
            s.command.as_deref().unwrap_or("?"),
            s.pid.map_or("?".to_string(), |p| p.to_string()),
            shown_time(s.started_at.as_deref()),
        ));
        if s.state == State::ProcessNotVisible {
            out.push_str(
                "  process not visible from this account (/proc hides it: hidepid, or \
                 another PID namespace); its log is still being written\n",
            );
        }
        if let Some(p) = &s.phase {
            out.push_str(&format!("  phase:    {p}\n"));
        }
        if let Some(p) = &s.progress {
            out.push_str(&format!(
                "  progress: {p} (at {})\n",
                shown_time(s.progress_at.as_deref())
            ));
        }
        out.push_str(&format!(
            "  last log line at {}\n  log:      {}\n",
            shown_time(s.last_line_at.as_deref()),
            s.log
        ));
    }
    let done: Vec<&SessionStatus> = sessions
        .iter()
        .filter(|s| !s.is_probably_running())
        .collect();
    if !done.is_empty() {
        out.push_str("recent:\n");
    }
    for s in done {
        let outcome = match &s.state {
            State::Ended { outcome } => outcome.clone(),
            State::EndedUnrecorded => "ended (outcome not recorded)".to_string(),
            State::Vanished => "ended with no end line: killed, crashed or power lost".to_string(),
            State::Running | State::ProcessNotVisible => unreachable!(),
        };
        out.push_str(&format!(
            "  {}  {}  — {}\n",
            s.started_at
                .as_deref()
                .map_or_else(|| s.session.clone(), crate::render::table_time),
            s.command.as_deref().unwrap_or("?"),
            outcome
        ));
        if let Some(p) = &s.phase {
            out.push_str(&format!("      stopped in phase {p}\n"));
        }
        for p in &s.phases {
            out.push_str(&format!("      {p}\n"));
        }
    }
    out
}

/// The line an account that may not open the catalog is shown in place of
/// the overview (OQ9).
pub const NEEDS_SERVICE_USER: &str = "the overview needs the service user: tapectl-op status";

/// What `status` could make of the catalog.
#[derive(Debug)]
pub enum Overview {
    /// It read the catalog: the overview.
    Read(Box<HomeScreen>),
    /// This account may not open the catalog (an `[ops] group` member): the
    /// designed view, exit 0.
    NeedsServiceUser,
    /// The catalog could not be read (missing, corrupt, a config that does
    /// not load): why, exit 2.
    Unreadable(String),
    /// Another tapectl process held the catalog too long: why, exit 75, the
    /// exit table's "run it again" (finding U6).
    Busy(String),
}

impl Overview {
    /// The overview when opening or reading the catalog failed with `e`,
    /// said after `what`.
    fn catalog_error(what: &str, e: &TapectlError) -> Overview {
        let why = format!("{what}: {e}");
        if crate::db::busy::is_busy_error(e) {
            Overview::Busy(why)
        } else {
            Overview::Unreadable(why)
        }
    }

    /// Why the catalog was not read, when it was not: said on stderr as an
    /// error, and as the JSON's `error`.
    fn error(&self) -> Option<&str> {
        match self {
            Overview::Unreadable(why) | Overview::Busy(why) => Some(why),
            Overview::Read(_) | Overview::NeedsServiceUser => None,
        }
    }

    /// OQ6: 0 when `status` read the catalog, or showed the view an account
    /// without it is meant to have; 75 when it was busy (the exit table's
    /// row, U6); 2 when it could not read it otherwise.
    pub fn exit_code(&self) -> i32 {
        match self {
            Overview::Read(_) | Overview::NeedsServiceUser => EXIT_SUCCESS,
            Overview::Busy(_) => EXIT_CATALOG_BUSY,
            Overview::Unreadable(_) => EXIT_ERROR,
        }
    }
}

/// A volume due a verify (`report verify-status`'s and `audit`'s rules): one
/// that counts as a copy with no passed full readback, or whose newest one
/// is older than the shortest `verify_interval_days` of the units on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueVerify {
    pub label: String,
    /// The newest passed full readback, dated by its start; `None` when
    /// there is none.
    pub last_full: Option<String>,
    /// The interval it is past; `None` when it was never read back in full.
    pub interval_days: Option<i64>,
}

/// The catalog's half of the home screen: the units by state, the volumes
/// due a verify and the interrupted write sessions, with what the next
/// commands are built from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomeScreen {
    /// Active units.
    pub active: usize,
    /// Pending, Never Archived: no snapshot at all.
    pub never_archived: Vec<String>,
    /// Pending, Dirty: the source no longer matches the snapshot.
    pub dirty: Vec<String>,
    /// Pending, Unstaged: the source matches the newest snapshot, which was
    /// never staged, so the newest content is on no tape (#529).
    pub unstaged: Vec<String>,
    /// Units whose source the dirty scan could not read.
    pub not_scanned: Vec<String>,
    /// Folders under a collection root that are not units, by collection
    /// (name, count): what `audit`'s `collection_unsynced` names (#534).
    pub unsynced: Vec<(String, usize)>,
    /// Units with a stage set held in staging that still owes a copy.
    pub staged: Vec<String>,
    /// Units below their copy floor (Never Archived ones are pending, not
    /// counted here).
    pub under_copied: Vec<String>,
    /// The under-copied units the pending units' collection run does not
    /// already remedy. A unit no tape holds, changed since its snapshot, is
    /// both pending and under-copied, and one run is the whole fix.
    pub short_beyond_run: Vec<String>,
    /// The command `audit` gives for the state of the first of
    /// `short_beyond_run` (`audit::under_copied_remedy`), so `status` suggests
    /// only a command that runs (#539): a bare `stage create` refuses a unit
    /// whose current version is unchanged.
    pub under_copied_remedy: Option<String>,
    /// Units whose policy does not resolve, so their copies cannot be judged.
    pub policy_unresolvable: Vec<String>,
    pub due_verify: Vec<DueVerify>,
    /// Write targets with an interrupted write session.
    pub interrupted: Vec<String>,
    /// The collection each pending unit belongs to, in pending order (name,
    /// collection); a unit in none is absent.
    pub pending_collections: Vec<(String, String)>,
    /// The newest `db backup` the catalog recorded: (UTC time, file, check
    /// `ok`/`failed`, whole days old). ADR-0012 item 250.
    pub last_backup: Option<(String, String, String, i64)>,
    /// The first thing `setup` makes that this home lacks, when it lacks
    /// one (UX-5, ADR-0012 item 339): its command comes before the ladder.
    pub setup_gap: Option<SetupGap>,
    /// The import not settled (`db::marks`): its date, how many volumes it
    /// is known to have brought back into service, and whether those are all
    /// of them. Text only: `--json` has no key for it, `audit --json` names
    /// it.
    pub import: Option<(String, usize, bool)>,
}

/// What a home lacks before the write ladder can mean anything (UX-5): the
/// rungs in `setup`'s order, the first one missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupGap {
    /// No operator tenant: nothing of `setup` has run.
    NoOperator,
    /// An operator, but no escrow identity: setup stopped at its keys.
    NoEscrow,
    /// No `[[backends.lto]]` drive in the config.
    NoDrive,
    /// No location for a copy to be moved to.
    NoLocation,
    /// No unit of any status, and no collection with a folder to register.
    NoUnit,
}

impl SetupGap {
    /// The key `status --json` names it by (`setup_gap`).
    pub fn key(self) -> &'static str {
        match self {
            SetupGap::NoOperator => "no_operator",
            SetupGap::NoEscrow => "no_escrow",
            SetupGap::NoDrive => "no_drive",
            SetupGap::NoLocation => "no_location",
            SetupGap::NoUnit => "no_unit",
        }
    }

    /// The command that fills it.
    pub fn command(self) -> &'static str {
        match self {
            SetupGap::NoOperator => "tapectl setup",
            SetupGap::NoEscrow => {
                "tapectl key generate --escrow  (or adopt one you hold: tapectl key import \
                 --escrow FILE.pub; `tapectl setup` asks which)"
            }
            SetupGap::NoDrive => {
                "tapectl drive add --name <NAME> --device-tape /dev/tape/by-id/<DRIVE>-nst  \
                 (or tapectl setup)"
            }
            SetupGap::NoLocation => "tapectl location add <LOCATION>",
            SetupGap::NoUnit => {
                "tapectl collection add <NAME> <ROOT> --tenant <TENANT>  (or one folder: \
                 tapectl unit init <PATH> --tenant <TENANT>)"
            }
        }
    }
}

impl HomeScreen {
    /// Pending: Never Archived, Dirty, and Unstaged (CONTEXT.md; ADR-0012
    /// item 247).
    pub fn pending(&self) -> usize {
        self.never_archived.len() + self.dirty.len() + self.unstaged.len()
    }

    /// At most three next commands: first what setup has not made (UX-5),
    /// then OQ9's order: an interrupted session, pending units, staged or
    /// under-copied units, volumes due a verify.
    pub fn next_commands(&self) -> Vec<String> {
        let mut next = Vec::new();
        if let Some(gap) = self.setup_gap {
            next.push(gap.command().to_string());
        }
        if let Some((first, rest)) = self.interrupted.split_first() {
            let more = if rest.is_empty() {
                String::new()
            } else {
                format!("  ({} more interrupted: {})", rest.len(), rest.join(", "))
            };
            next.push(format!("tapectl volume resume {first}{more}"));
        }
        let pending: Vec<&String> = self.never_archived.iter().chain(&self.dirty).collect();
        // A collection's run snapshots (a no-op for an unstaged version) and
        // stages every pending unit under it; outside one, an unstaged unit
        // needs the stage alone (`snapshot create` mints nothing for it).
        let collection_run = self.pending_collections.first().map(|(_, c)| c);
        if !pending.is_empty() || (collection_run.is_some() && !self.unstaged.is_empty()) {
            next.push(match self.pending_collections.first() {
                Some((_, collection)) => crate::cli::audit::collection_run(collection),
                // One pending unit is named; several are one flag (item 225).
                None if pending.len() == 1 => format!("tapectl snapshot create {}", pending[0]),
                None => {
                    let shown: Vec<&str> = pending.iter().take(3).map(|n| n.as_str()).collect();
                    let more = if pending.len() > 3 { ", …" } else { "" };
                    format!(
                        "tapectl snapshot create --all-pending  ({} units: {}{more})",
                        pending.len(),
                        shown.join(", ")
                    )
                }
            });
        }
        // `collection sync` takes no NAME: it syncs every collection (U1).
        if !self.unsynced.is_empty() {
            next.push("tapectl collection sync".to_string());
        }
        if collection_run.is_none() && !self.unstaged.is_empty() {
            let units: Vec<&String> = self.unstaged.iter().collect();
            next.push(format!("tapectl stage create {}", some_names(&units)));
        }
        if !self.staged.is_empty() {
            next.push(
                "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <LOCATION>"
                    .to_string(),
            );
        } else if let (Some((_, rest)), Some(remedy)) = (
            self.short_beyond_run.split_first(),
            &self.under_copied_remedy,
        ) {
            // Nothing staged to write: the remedy `audit` gives for the first
            // unit's state (#539), not a bare `stage create` that refuses.
            let more = if rest.is_empty() {
                String::new()
            } else {
                format!("  ({} more under-copied: {})", rest.len(), rest.join(", "))
            };
            next.push(format!("{remedy}{more}"));
        }
        if let Some(due) = self.due_verify.first() {
            next.push(format!("tapectl volume verify {}", due.label));
        }
        next.truncate(3);
        next
    }
}

/// Up to three names for a command line, and how many more there are.
fn some_names(names: &[&String]) -> String {
    const SHOWN: usize = 3;
    let shown: Vec<&str> = names.iter().take(SHOWN).map(|n| n.as_str()).collect();
    if names.len() <= SHOWN {
        shown.join(" ")
    } else {
        format!("{}  ({} more)", shown.join(" "), names.len() - SHOWN)
    }
}

/// Read the catalog's half of the home screen. `config` is the home's
/// config, loaded as `report` loads it.
pub fn gather(conn: &Connection, config: &Config) -> Result<HomeScreen> {
    let mut screen = HomeScreen {
        import: crate::db::marks::UnsettledImports::of(&crate::db::marks::open(conn, None)?).map(
            |i| {
                (
                    i.at.get(..10).unwrap_or(&i.at).to_string(),
                    i.in_doubt.len(),
                    !i.not_compared(),
                )
            },
        ),
        ..HomeScreen::default()
    };
    for row in crate::cli::report::dirty_rows(conn, None, &config.defaults.global_excludes)? {
        screen.active += 1;
        match row.state {
            "new" => screen.never_archived.push(row.name),
            "dirty" => screen.dirty.push(row.name),
            "unstaged" => screen.unstaged.push(row.name),
            "unreadable" => screen.not_scanned.push(row.name),
            _ => {}
        }
    }
    for lib in &config.collections {
        let n = crate::collection::sync::unregistered_folders(conn, lib)?.len();
        if n > 0 {
            screen.unsynced.push((lib.name.clone(), n));
        }
    }
    // The one lookup `audit`'s first-copy fix asks too (review 17 U3).
    let roots = crate::collection::Roots::of(config);
    screen.pending_collections = pending_collections(
        conn,
        &roots,
        screen
            .never_archived
            .iter()
            .chain(&screen.dirty)
            .chain(&screen.unstaged),
    )?;

    let mut staged: Vec<String> = crate::cli::stage::stage_set_rows(
        conn,
        config,
        crate::cli::stage::Shown::Status("staged"),
    )?
    .into_iter()
    .filter(|r| r.owing)
    .map(|r| r.unit)
    .collect();
    staged.dedup();
    screen.staged = staged;

    for row in crate::cli::report::fire_risk_rows(conn, config)? {
        match row.risk {
            crate::cli::report::FireRisk::PolicyUnresolvable => {
                screen.policy_unresolvable.push(row.unit)
            }
            _ if screen.never_archived.contains(&row.unit) => {}
            _ => screen.under_copied.push(row.unit),
        }
    }

    // The run `next_commands` gives for the pending units.
    let run = screen
        .pending_collections
        .first()
        .map(|(_, c)| (c.as_str(), crate::cli::audit::collection_run(c)));
    for name in &screen.under_copied {
        let Some(unit) = crate::db::queries::get_unit_by_name(conn, name)? else {
            continue;
        };
        let collection = roots.collection_of(unit.current_path.as_deref());
        let in_the_run = run.as_ref().filter(|(c, _)| collection == Some(*c));
        // Asked for the first unit left, whose remedy is the one shown, and
        // for each the run may cover.
        if screen.under_copied_remedy.is_none() || in_the_run.is_some() {
            let remedy = crate::cli::audit::under_copied_remedy(conn, &unit, collection)?;
            if in_the_run.is_some_and(|(_, line)| *line == remedy) {
                continue;
            }
            screen.under_copied_remedy.get_or_insert(remedy);
        }
        screen.short_beyond_run.push(name.clone());
    }

    screen.due_verify = due_verify(conn, config.defaults.verify_interval_days)?;
    screen.interrupted = interrupted_write_targets(conn)?;
    screen.last_backup = crate::db::events::last_backup(conn)?;
    screen.setup_gap = setup_gap(conn, config, &screen)?;
    Ok(screen)
}

/// The first rung of `setup` this home lacks (UX-5): an operator, the
/// escrow identity, a drive, a location, a unit (or a collection folder for
/// `collection sync` to register).
fn setup_gap(conn: &Connection, config: &Config, screen: &HomeScreen) -> Result<Option<SetupGap>> {
    if crate::db::queries::get_operator_tenant(conn)?.is_none() {
        return Ok(Some(SetupGap::NoOperator));
    }
    if !crate::db::queries::escrow_key_exists(conn)? {
        return Ok(Some(SetupGap::NoEscrow));
    }
    if config.backends.lto.is_empty() {
        return Ok(Some(SetupGap::NoDrive));
    }
    let locations: i64 = conn.query_row("SELECT COUNT(*) FROM locations", [], |r| r.get(0))?;
    if locations == 0 {
        return Ok(Some(SetupGap::NoLocation));
    }
    // Any unit at all, of any status: a home whose units are all tape-only
    // has units, and its ladder says what they need.
    let units: i64 = conn.query_row("SELECT COUNT(*) FROM units", [], |r| r.get(0))?;
    if units == 0 && screen.unsynced.is_empty() {
        return Ok(Some(SetupGap::NoUnit));
    }
    Ok(None)
}

/// The configured collection each of `pending` lies under (by path, as
/// `collection status` finds its units), in `pending`'s order.
fn pending_collections<'a>(
    conn: &Connection,
    roots: &crate::collection::Roots,
    pending: impl Iterator<Item = &'a String>,
) -> Result<Vec<(String, String)>> {
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for name in pending {
        let Some(unit) = crate::db::queries::get_unit_by_name(conn, name)? else {
            continue;
        };
        if let Some(collection) = roots.collection_of(unit.current_path.as_deref()) {
            out.push((name.clone(), collection.to_string()));
        }
    }
    Ok(out)
}

/// The volumes due a verify, the never-read-back first (in label order),
/// then those past their interval, oldest readback first.
///
/// The first half is `report verify-status`'s and `audit`'s `no_full_verify`
/// query ([`crate::policy::evidence::sealed_without_full_verify`]). The
/// second is `audit`'s per-volume clock (`volume_verify_age`): each volume
/// that counts as a copy and holds a completed write or a range, its newest
/// passed full readback dated by its start, against the shortest
/// `verify_interval_days` of the units on it (an archive set's, else
/// `defaults_interval`); past it by whole days, or with a date that does not
/// parse, it is due.
fn due_verify(conn: &Connection, defaults_interval: i64) -> Result<Vec<DueVerify>> {
    let mut due: Vec<DueVerify> = crate::policy::evidence::sealed_without_full_verify(conn, None)?
        .into_iter()
        .map(|label| DueVerify {
            label,
            last_full: None,
            interval_days: None,
        })
        .collect();
    let mut overdue =
        crate::policy::evidence::volumes_past_verify_interval(conn, Some(defaults_interval))?;
    // The longest overdue first, as before the rule was shared.
    overdue.sort_by(|x, y| x.last_full.cmp(&y.last_full).then(x.label.cmp(&y.label)));
    due.extend(overdue.into_iter().map(|v| DueVerify {
        label: v.label,
        last_full: Some(v.last_full),
        interval_days: Some(v.interval_days),
    }));
    Ok(due)
}

/// Write targets with an interrupted write session (`volume resume`
/// continues it). A crashed session's rows were turned `interrupted` by the
/// catalog's open; a live one's stay `in_progress` and show as running.
fn interrupted_write_targets(conn: &Connection) -> Result<Vec<String>> {
    write_targets_where(conn, "w.status = 'interrupted'")
}

/// [`interrupted_write_targets`] of a catalog no open has swept, one opened
/// read-only (`setup-service sessions`): a row still `in_progress` counts,
/// since a session that crashed is told from one that runs only by the sweep.
pub(crate) fn unfinished_write_targets(conn: &Connection) -> Result<Vec<String>> {
    write_targets_where(conn, "w.status IN ('interrupted', 'in_progress')")
}

fn write_targets_where(conn: &Connection, session: &str) -> Result<Vec<String>> {
    let rows: Vec<(String, String, String)> = conn
        .prepare(&format!(
            "SELECT DISTINCT v.label, v.status, v.observed_condition
               FROM volumes v JOIN writes w ON w.volume_id = v.id
              WHERE {session}
              ORDER BY v.label"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, status, condition)| {
            crate::policy::coverage::is_write_target(status, condition)
        })
        .map(|(label, _, _)| label)
        .collect())
}

/// Open the home's catalog for the overview, deciding before SQLite sees the
/// file (which reports a missing file and a forbidden one alike): missing is
/// "not initialized", forbidden is the `[ops] group` view, and anything else
/// that stops the read is an error.
pub fn overview(startup: &Startup) -> Overview {
    let paths = &startup.paths;
    match std::fs::File::open(&paths.db_file) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Overview::Unreadable(crate::startup::not_initialized_message(startup));
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Overview::NeedsServiceUser;
        }
        Err(e) => {
            return Overview::Unreadable(format!(
                "cannot open the catalog {}: {e}",
                paths.db_file.display()
            ));
        }
    }
    // `status` never reaches a drive, so a backend collision does not stop
    // it (the #261 reasoning `report` follows).
    let config = match Config::load_tolerating_backend_ambiguity(&paths.config_file) {
        Ok(c) => c.settle_on(paths),
        Err(e) => return Overview::Unreadable(format!("failed to load config: {e}")),
    };
    let conn = match crate::db::open(&paths.db_file) {
        Ok(c) => c,
        Err(e) => return Overview::catalog_error("failed to open the catalog", &e),
    };
    match gather(&conn, &config) {
        Ok(screen) => Overview::Read(Box::new(screen)),
        Err(e) => Overview::catalog_error("cannot read the catalog", &e),
    }
}

/// The human screen's `next:` block with each command spelled for the home
/// this invocation was given (review 16 CSD-4): under `--home DIR` a printed
/// `tapectl volume write …` went to another home, so each carries the flag.
/// The block is the screen's last; what precedes it is left as it is, and so
/// is the `--json` document, whose `next` a script completes itself.
fn next_for_this_home(startup: &Startup, screen: &str) -> String {
    let at = if screen.starts_with("next:") {
        Some(0)
    } else {
        screen.rfind("\nnext:").map(|i| i + 1)
    };
    match at {
        Some(at) => format!(
            "{}{}",
            &screen[..at],
            startup.commands_for_this_home(&screen[at..])
        ),
        None => screen.to_string(),
    }
}

/// The catalog half of the human screen.
pub fn render_overview(overview: &Overview) -> String {
    let screen = match overview {
        Overview::Read(screen) => screen,
        Overview::NeedsServiceUser => return format!("{NEEDS_SERVICE_USER}\n"),
        // Said on stderr, as an error.
        Overview::Unreadable(_) | Overview::Busy(_) => return String::new(),
    };
    use crate::render::plural;
    let mut out = format!("units: {} active\n", screen.active);
    let pending = if screen.pending() == 0 {
        "0".to_string()
    } else {
        let unstaged = match screen.unstaged.len() {
            0 => String::new(),
            n => format!(", {n} unstaged"),
        };
        format!(
            "{} ({} never archived, {} dirty{unstaged})",
            screen.pending(),
            screen.never_archived.len(),
            screen.dirty.len()
        )
    };
    let mut rows = vec![
        vec!["pending".to_string(), pending],
        vec![
            "staged".to_string(),
            format!("{}, awaiting a write", screen.staged.len()),
        ],
        vec![
            "under-copied".to_string(),
            format!("{}, below their copy floor", screen.under_copied.len()),
        ],
    ];
    if !screen.not_scanned.is_empty() {
        rows.push(vec![
            "not scanned".to_string(),
            format!(
                "{} (the source could not be read: tapectl report dirty says why)",
                screen.not_scanned.len()
            ),
        ]);
    }
    if !screen.unsynced.is_empty() {
        let n: usize = screen.unsynced.iter().map(|(_, n)| n).sum();
        rows.push(vec![
            "not units".to_string(),
            format!(
                "{} under collections, in no unit (tapectl collection sync registers them)",
                crate::render::plural(n as i64, "folder", "folders")
            ),
        ]);
    }
    if !screen.policy_unresolvable.is_empty() {
        rows.push(vec![
            "unjudged".to_string(),
            format!(
                "{} (the policy does not resolve: tapectl audit says why)",
                screen.policy_unresolvable.len()
            ),
        ]);
    }
    out.push_str(&indent(&crate::render::table_with(
        &["state", "units"],
        rows,
        None,
    )));
    if screen.due_verify.is_empty() {
        out.push_str("volumes due a verify: none\n");
    } else {
        out.push_str(&format!(
            "volumes due a verify: {}\n",
            plural(screen.due_verify.len() as i64, "volume", "volumes")
        ));
        let rows = screen
            .due_verify
            .iter()
            .map(|d| {
                let why = match (&d.last_full, d.interval_days) {
                    (Some(at), Some(days)) => format!(
                        "last read back in full {}, past its {days}-day interval",
                        crate::render::table_time(at)
                    ),
                    _ => "never read back in full".to_string(),
                };
                vec![d.label.clone(), why]
            })
            .collect();
        out.push_str(&indent(&crate::render::table(&["volume", "why"], rows)));
    }
    if let Some((date, volumes, all)) = &screen.import {
        let came_back = match (volumes, all) {
            (0, false) => "what came back into service may be no copy any more".to_string(),
            (n, all) => format!(
                "{} brought back into service{}",
                plural(*n as i64, "volume", "volumes"),
                match all {
                    true => "",
                    false => ", and more that may be no copy any more",
                }
            ),
        };
        out.push_str(&format!(
            "catalog: imported {date}, not settled ({came_back}): tapectl audit\n"
        ));
    }
    let next = screen.next_commands();
    if next.is_empty() {
        // Review 15 #11 (B7-5): the home screen judges writes and verifies
        // only; "nothing to do" read as "safe" while `audit` found places,
        // keys, drills or tapes short.
        out.push_str(
            "next: nothing to write or verify; `tapectl audit` judges places, keys, drills \
             and tapes\n",
        );
    } else {
        out.push_str("next:\n");
        for n in next {
            out.push_str(&format!("  {n}\n"));
        }
    }
    out
}

/// `text`'s lines, each indented two spaces.
fn indent(text: &str) -> String {
    text.lines().map(|l| format!("  {l}\n")).collect()
}

/// The `--json` document: `logs_dir` and `sessions` as before 1.9.0, and the
/// home, the units by state, the volumes due a verify and the next commands
/// (`null` where the catalog was not read, with `note` or `error` saying
/// why).
pub fn overview_json(
    startup: &Startup,
    sessions: &[SessionStatus],
    overview: &Overview,
) -> serde_json::Value {
    let mut doc = serde_json::json!({
        "home": startup.paths.home.display().to_string(),
        "home_source": startup.source.key(),
        "home_pointer": match &startup.source {
            crate::startup::HomeSource::Pointer(p) => Some(p.display().to_string()),
            _ => None,
        },
        "logs_dir": startup.paths.logs_dir.display().to_string(),
        "sessions": sessions,
        "units": null,
        "due_verify": null,
        "interrupted": null,
        "next": null,
        "last_backup": null,
        "setup_gap": null,
    });
    match overview {
        Overview::Read(s) => {
            doc["units"] = serde_json::json!({
                "active": s.active,
                "pending": s.pending(),
                "never_archived": s.never_archived,
                "dirty": s.dirty,
                "unstaged": s.unstaged,
                "not_scanned": s.not_scanned,
                "unsynced_folders": s.unsynced.iter().map(|(_, n)| n).sum::<usize>(),
                "staged": s.staged,
                "under_copied": s.under_copied,
                "policy_unresolvable": s.policy_unresolvable,
            });
            doc["due_verify"] = s
                .due_verify
                .iter()
                .map(|d| {
                    serde_json::json!({
                        "volume": d.label,
                        "last_full": d.last_full.as_deref().map(crate::render::json_time),
                        "interval_days": d.interval_days,
                    })
                })
                .collect();
            doc["interrupted"] = serde_json::json!(s.interrupted);
            doc["last_backup"] = match &s.last_backup {
                Some((at, path, check, age_days)) => serde_json::json!({
                    "at": crate::render::json_time(at),
                    "path": path,
                    "check": check,
                    "age_days": age_days,
                }),
                None => serde_json::Value::Null,
            };
            doc["next"] = serde_json::json!(s.next_commands());
            doc["setup_gap"] = serde_json::json!(s.setup_gap.map(SetupGap::key));
        }
        Overview::NeedsServiceUser => doc["note"] = serde_json::json!(NEEDS_SERVICE_USER),
        // The JSON error every command prints under `--json` (ADR-0012 item
        // 212), its two keys beside what `status` could show.
        Overview::Unreadable(why) | Overview::Busy(why) => {
            if let (Some(doc), serde_json::Value::Object(error)) = (
                doc.as_object_mut(),
                crate::render::json_error(why, overview.exit_code()),
            ) {
                doc.extend(error);
            }
        }
    }
    doc
}

/// What `setup` or an upgrade left for a person to finish (2.6.0). Each is
/// read with no catalog, so it is known when the catalog is not. `None`: this
/// account cannot tell, or there is nothing to tell of such a home.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Unfinished {
    /// Whether an escrow secret was shown and no one has said it is on paper.
    escrow_not_confirmed: Option<bool>,
    /// Whether this build has passed its rehearsal on this host. Only an
    /// archive the system config places has one to pass.
    rehearsed: Option<bool>,
    /// The upgrade by package no one has finished.
    upgrade_pending: Option<PendingUpgrade>,
    /// Whether this is the archive the system config places, which `setup
    /// --system` sets up.
    system: bool,
}

/// The two versions `/etc/tapectl/upgrade-pending` names; `None` for one that
/// cannot be read there. The file counts either way: while it is there the
/// scheduled jobs are off.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
struct PendingUpgrade {
    from: Option<String>,
    to: Option<String>,
}

impl Unfinished {
    /// As far as this account can see, for the program in `around`.
    fn read(startup: &Startup, around: &Surroundings) -> Unfinished {
        let state = &startup.paths.home;
        let config = &startup.paths.config_file;
        // Compared with the file, not with the rule that chose it:
        // `tapectl-op` names it with `--config`.
        let system = startup
            .system_config_file
            .as_deref()
            .is_some_and(|file| same_file(file, config));
        let rehearsed = || {
            Some(is_there(&state.join(REHEARSALS_DIR))? && read_rehearsal(state, around).is_some())
        };
        let pending = config.with_file_name("upgrade-pending");
        Unfinished {
            escrow_not_confirmed: is_there(&escrow_mark_file(state)),
            rehearsed: if system { rehearsed() } else { None },
            upgrade_pending: (system && is_there(&pending) == Some(true))
                .then(|| PendingUpgrade::from_text(&std::fs::read_to_string(&pending).ok())),
            system,
        }
    }

    /// The screen's lines: only what there is to finish, so most homes show
    /// none.
    fn render(&self, startup: &Startup) -> String {
        let setup = if self.system {
            "tapectl setup --system".to_string()
        } else {
            format!("{} setup", startup.command_word())
        };
        let mut out = String::new();
        if let Some(PendingUpgrade { from, to }) = &self.upgrade_pending {
            let versions = match (from, to) {
                (Some(from), Some(to)) => format!(" from {from} to {to}"),
                _ => String::new(),
            };
            out += &format!(
                "upgrade: the one{versions} is not finished, and no scheduled job runs until it \
                 is: {setup}\n"
            );
        }
        if self.escrow_not_confirmed == Some(true) {
            out += &format!("escrow: no one has said that its secret is on paper: {setup} asks\n");
        }
        if self.rehearsed == Some(false) {
            out += "rehearsal: this build has not passed one on this host: tapectl rehearse \
                    --device DEVICE\n";
        }
        out
    }

    /// The keys of the `--json` document.
    fn add_to(&self, doc: &mut serde_json::Value) {
        doc["escrow_not_confirmed"] = serde_json::json!(self.escrow_not_confirmed);
        doc["rehearsed"] = serde_json::json!(self.rehearsed);
        doc["upgrade_pending"] = serde_json::json!(self.upgrade_pending);
    }
}

impl PendingUpgrade {
    /// `<from> <to> <time>`, as the package's `preinst` writes it.
    fn from_text(text: &Option<String>) -> PendingUpgrade {
        let words: Vec<&str> = text.iter().flat_map(|t| t.split_whitespace()).collect();
        match words[..] {
            [from, to, _] => PendingUpgrade {
                from: Some(from.to_string()),
                to: Some(to.to_string()),
            },
            _ => PendingUpgrade::default(),
        }
    }
}

/// Whether `path` is there; `None` when this account cannot tell, which is
/// never "no" (the state folder is closed to everyone but the service user).
fn is_there(path: &Path) -> Option<bool> {
    match path.symlink_metadata() {
        Ok(_) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    a == b || real(a) == real(b)
}

/// `tapectl status`: its exit code (OQ6).
pub fn run(startup: &Startup, last: usize, json_output: bool) -> Result<i32> {
    let logs_dir = &startup.paths.logs_dir;
    // The home is named first, whatever follows: even when the session logs
    // cannot be read (an account outside the `[ops] group`).
    if !json_output {
        println!("{}", startup.home_line());
    }
    let unfinished = Unfinished::read(startup, &surroundings(&SystemPlaces::host()));
    if !json_output {
        print!("{}", unfinished.render(startup));
    }
    // A home with no logs directory yet has run no session; any other
    // failure to read it is said as before.
    let sessions = match std::fs::symlink_metadata(logs_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        _ => {
            let paths = &startup.paths;
            let config_file = paths.is_split().then_some(paths.config_file.as_path());
            read_sessions_of(logs_dir, last, config_file)?
        }
    };
    let overview = overview(startup);
    if json_output {
        let mut doc = overview_json(startup, &sessions, &overview);
        unfinished.add_to(&mut doc);
        crate::render::print_json(&doc);
    } else {
        print!(
            "{}{}",
            render(logs_dir, &sessions),
            next_for_this_home(startup, &render_overview(&overview))
        );
    }
    // The error line goes to stderr under `--json` too, as every command's
    // does (`error::exit_reporting_with`): a script reading stderr sees it.
    if let Some(why) = overview.error() {
        eprintln!("error: {why}");
    }
    Ok(overview.exit_code())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    const RUNNING: &str = "\
2026-10-01T03:12:40.118Z session start: volume write L6-0001 (tapectl 1.1.0, pid 4242, display Lines)
2026-10-01T03:12:40.200Z phase start: contact-open
2026-10-01T03:12:42.600Z phase end: contact-open        2.4 s
2026-10-01T03:12:42.700Z phase start: write (1.20 TiB)
2026-10-01T03:13:12.700Z progress: write 4.2 GiB of 1.20 TiB (0.3%), 143.0 MiB/s, ETA 2h 26m, elapsed 30 s — file 5 of 43
2026-10-01T03:13:13.000Z wrote file 5 (data_slice): 1.00 GiB in 7.0 s; tape waited 0.1 s for data, queue full 6.2 s
";

    /// Long after every fixture's last line.
    fn later() -> chrono::DateTime<chrono::Utc> {
        "2026-10-02T00:00:00Z".parse().unwrap()
    }

    fn parse(text: &str, alive: bool) -> SessionStatus {
        parse_at(text, alive, later())
    }

    fn parse_at(text: &str, alive: bool, now: chrono::DateTime<chrono::Utc>) -> SessionStatus {
        parse_log(
            "20261001T031240Z-volume-write-L6-0001-4242",
            Path::new("/x.log"),
            text,
            |_| alive,
            now,
        )
    }

    #[test]
    fn a_live_session_shows_its_phase_and_progress() {
        let s = parse(RUNNING, true);
        assert_eq!(s.state, State::Running);
        assert_eq!(s.command.as_deref(), Some("volume write L6-0001"));
        assert_eq!(s.pid, Some(4242));
        assert_eq!(s.tapectl_version.as_deref(), Some("1.1.0"));
        assert_eq!(s.phase.as_deref(), Some("write"));
        assert!(s
            .progress
            .as_deref()
            .unwrap()
            .starts_with("write 4.2 GiB of 1.20 TiB"));
        assert_eq!(s.progress_at.as_deref(), Some("2026-10-01T03:13:12.700Z"));
        assert_eq!(s.phases, ["contact-open        2.4 s"]);
    }

    #[test]
    fn a_session_whose_process_is_gone_says_so() {
        let s = parse(RUNNING, false);
        assert_eq!(s.state, State::Vanished);
        assert_eq!(s.phase.as_deref(), Some("write"), "where it stopped");
        assert!(render(Path::new("/l"), &[s]).contains("killed, crashed or power lost"));
    }

    /// Issue #393: `/proc` hides another user's process under `hidepid`
    /// (and another PID namespace's always), so a pid this account cannot
    /// see is not proof the writer died. While its log is still being
    /// written it is "process not visible", listed as running; once the log
    /// has been quiet for a few progress intervals, it ended with no end
    /// line.
    /// home2, 2026-10-14: a stamped build's version holds ", "
    /// (`1.1.0 (v1.1.0, 2026-10-13)`), and the pid was read from the first
    /// comma on, so a live `volume write` showed as killed.
    #[test]
    fn a_stamped_version_does_not_hide_the_pid() {
        let text = "2026-10-14T12:27:06.939Z session start: volume write L6-0001 \
                    (tapectl 1.1.0 (v1.1.0, 2026-10-13), pid 6109, display Lines)\n\
                    2026-10-14T12:27:07.018Z phase start: write\n";
        let s = parse_log("s", Path::new("/l"), text, |pid| pid == 6109, later());
        assert_eq!(s.pid, Some(6109));
        assert_eq!(
            s.tapectl_version.as_deref(),
            Some("1.1.0 (v1.1.0, 2026-10-13)")
        );
        assert_eq!(s.command.as_deref(), Some("volume write L6-0001"));
        assert!(matches!(s.state, State::Running), "{:?}", s.state);
    }

    /// The header the session writer really writes parses back to this
    /// process's pid: the writer and this parser cannot drift apart again.
    #[test]
    fn the_writers_own_header_parses_back_to_its_pid() {
        let dir = tempfile::tempdir().unwrap();
        {
            let _session = crate::progress::start_session(
                Some(dir.path()),
                "volume write L6-0001",
                crate::progress::Display::Off,
                false,
            );
        }
        let log = std::fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let text = std::fs::read_to_string(&log).unwrap();
        let s = parse_log("s", &log, &text, |_| true, later());
        assert_eq!(s.pid, Some(std::process::id()), "{text}");
        assert_eq!(
            s.tapectl_version.as_deref(),
            Some(crate::build_info::VERSION)
        );
    }

    #[test]
    fn a_writer_hidden_from_proc_is_not_called_killed_while_its_log_is_fresh() {
        let last_line: chrono::DateTime<chrono::Utc> = "2026-10-01T03:13:13.000Z".parse().unwrap();
        let fresh = last_line + chrono::Duration::seconds(45);
        let s = parse_at(RUNNING, false, fresh);
        assert_eq!(s.state, State::ProcessNotVisible);
        let text = render(Path::new("/l"), &[s]);
        assert!(text.contains("running: volume write L6-0001"), "{text}");
        assert!(text.contains("process not visible"), "{text}");
        assert!(!text.contains("killed"), "{text}");

        let stale = last_line
            + chrono::Duration::from_std(STALE_AFTER).unwrap()
            + chrono::Duration::seconds(1);
        assert_eq!(parse_at(RUNNING, false, stale).state, State::Vanished);
        // A visible live process is Running whatever the log's age.
        assert_eq!(parse_at(RUNNING, true, stale).state, State::Running);
    }

    #[test]
    fn a_finished_session_reports_its_outcome() {
        let ok = format!(
            "{RUNNING}2026-10-01T05:40:00.000Z phase end: write  2h 27m  1.20 TiB  142.9 MiB/s\n\
             2026-10-01T05:40:01.000Z session result: ok\n\
             2026-10-01T05:40:01.100Z session end after 2h 27m\n"
        );
        let s = parse(&ok, true);
        assert_eq!(
            s.state,
            State::Ended {
                outcome: "ok".into()
            },
            "an end line wins over a recycled pid"
        );
        assert_eq!(s.phase, None);
        assert_eq!(s.phases.len(), 2);

        let failed = format!(
            "{RUNNING}2026-10-01T03:20:00.000Z phase end: write  7m  60 GiB  (failed)\n\
             2026-10-01T03:20:00.100Z session result: failed — stopped by a signal: …\n\
             2026-10-01T03:20:00.200Z session end after 7m\n"
        );
        match parse(&failed, false).state {
            State::Ended { outcome } => assert!(outcome.starts_with("failed"), "{outcome}"),
            other => panic!("{other:?}"),
        }

        // `volume verify` exits 2/3 through `process::exit`, which logs its
        // own line instead of a result.
        let exited =
            format!("{RUNNING}2026-10-01T04:00:00.000Z session exit with code 3 after 47m\n");
        assert_eq!(
            parse(&exited, false).state,
            State::Ended {
                outcome: "exit 3".into()
            }
        );

        // A log from before outcomes were recorded.
        let old = format!("{RUNNING}2026-10-01T05:40:01.100Z session end after 2h 27m\n");
        assert_eq!(parse(&old, false).state, State::EndedUnrecorded);
    }

    #[test]
    fn running_sessions_are_listed_whatever_their_age_and_the_rest_up_to_last() {
        let dir = tempfile::tempdir().unwrap();
        let finished = |cmd: &str| {
            format!(
                "2026-10-01T00:00:00.000Z session start: {cmd} (tapectl 1.1.0, pid 1, display Off)\n\
                 2026-10-01T00:00:01.000Z session result: ok\n\
                 2026-10-01T00:00:01.000Z session end after 1.0 s\n"
            )
        };
        for i in 0..8 {
            std::fs::write(
                dir.path()
                    .join(format!("2026100{i}T000000Z-stage-create-u-1.log")),
                finished("stage create u"),
            )
            .unwrap();
        }
        // The live one: this very process.
        let me = std::process::id();
        std::fs::write(
            dir.path().join("20261009T000000Z-volume-write-L-9.log"),
            format!(
                "2026-10-09T00:00:00.000Z session start: volume write L (tapectl 1.1.0, pid {me}, display Off)\n\
                 2026-10-09T00:00:00.100Z phase start: write (1 GiB)\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("not-a-log.txt"), "x").unwrap();

        let got = read_sessions(dir.path(), 3).unwrap();
        // This test binary's comm is not "tapectl…" — the live one is
        // only Running where /proc says a tapectl owns the pid.
        let running = got.iter().filter(|s| s.state == State::Running).count();
        assert!(running <= 1);
        assert_eq!(
            got.len(),
            4,
            "the newest 3 that are not running, plus the live one: {got:#?}"
        );
        assert_eq!(
            got.iter()
                .filter(|s| matches!(&s.state, State::Ended { outcome } if outcome == "ok"))
                .count(),
            3
        );
    }

    /// A `collection run --jobs N` logs each unit to a child session whose
    /// name sorts after the command's own; the command, still running (it
    /// writes the tape after the staging), must not be pushed out of the
    /// listing by however many of its children finished after it started.
    #[test]
    fn a_running_session_is_listed_however_many_finished_logs_are_newer() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        // Stamped now: read as Running where /proc names this binary a
        // tapectl, and as ProcessNotVisible (a fresh log) where it does not.
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
        std::fs::write(
            dir.path()
                .join(format!("20261012T000000Z-collection-run-k-{me}.log")),
            format!(
                "{now} session start: collection run k (tapectl 1.1.0, pid {me}, display Off)\n\
                 {now} phase start: write (1 GiB)\n"
            ),
        )
        .unwrap();
        let last = 5;
        for i in 0..last + 21 {
            std::fs::write(
                dir.path()
                    .join(format!("20261012T0001{i:02}Z-stage-create-u{i}-{me}.log")),
                format!(
                    "2026-10-12T00:01:{i:02}.000Z session start: stage create u{i} (tapectl 1.1.0, pid {me}, display Off)\n\
                     2026-10-12T00:01:{i:02}.500Z session result: ok\n\
                     2026-10-12T00:01:{i:02}.500Z session end after 0.5 s\n"
                ),
            )
            .unwrap();
        }

        let got = read_sessions(dir.path(), last).unwrap();
        let running: Vec<_> = got.iter().filter(|s| s.is_probably_running()).collect();
        assert_eq!(running.len(), 1, "{got:#?}");
        assert_eq!(running[0].command.as_deref(), Some("collection run k"));
        assert_eq!(
            got.iter().filter(|s| !s.is_probably_running()).count(),
            last,
            "the newest {last} finished: {got:#?}"
        );
    }

    /// Past the finished list, a log whose end line sits further back than
    /// the tail that is read is read in full and still counts as finished.
    #[test]
    fn a_finished_log_with_a_long_tail_past_its_end_line_is_not_called_running() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::from(
            "2026-10-01T00:00:00.000Z session start: volume verify L (tapectl 1.1.0, pid 1, display Off)\n\
             2026-10-01T00:00:01.000Z session result: ok\n\
             2026-10-01T00:00:01.000Z session end after 1.0 s\n",
        );
        while text.len() as u64 <= 2 * TAIL_BYTES {
            text.push_str("2026-10-01T00:00:01.001Z  INFO tapectl: a late tee line\n");
        }
        std::fs::write(
            dir.path().join("20261001T000000Z-volume-verify-L-1.log"),
            text,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("20261002T000000Z-audit-1.log"),
            "2026-10-02T00:00:00.000Z session start: audit (tapectl 1.1.0, pid 1, display Off)\n\
             2026-10-02T00:00:01.000Z session result: ok\n\
             2026-10-02T00:00:01.000Z session end after 1.0 s\n",
        )
        .unwrap();
        let got = read_sessions(dir.path(), 1).unwrap();
        assert_eq!(got.len(), 1, "{got:#?}");
        assert_eq!(got[0].command.as_deref(), Some("audit"));
    }

    /// The tail check that keeps `status` from reading every finished log in
    /// full finds an end line wherever it sits in the tail, and only one
    /// that is a timestamped line of its own.
    #[test]
    fn the_tail_check_finds_an_end_line_and_only_a_real_one() {
        assert!(has_end_line(&format!(
            "{RUNNING}2026-10-01T05:40:01.000Z session result: ok\n\
             2026-10-01T05:40:01.100Z session end after 2h 27m\n"
        )));
        // A tee line can land after the end line.
        assert!(has_end_line(
            "2026-10-01T05:40:01.100Z session end after 2h 27m\n\
             2026-10-01T05:40:01.101Z  INFO tapectl: late\n"
        ));
        assert!(has_end_line(
            "2026-10-01T05:40:01.100Z session exit with code 4 after 1 s\n"
        ));
        assert!(!has_end_line(RUNNING));
        assert!(!has_end_line(
            "2026-10-01T05:40:01.101Z  INFO x: session end after 3 s\nsession end after 3 s\n"
        ));
    }

    // ---- the home screen (ADR-0012 item 213) ----

    /// A catalog in memory and source folders on disk.
    struct Catalog {
        conn: Connection,
        tenant: i64,
        dir: tempfile::TempDir,
    }

    impl Catalog {
        fn new() -> Self {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tenant = conn.last_insert_rowid();
            Catalog {
                conn,
                tenant,
                dir: tempfile::tempdir().unwrap(),
            }
        }

        /// An active unit; `with_source` gives it a folder holding one file.
        fn unit(&self, name: &str, with_source: bool) -> i64 {
            let path = with_source.then(|| {
                let p = self.dir.path().join(name);
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join("f.txt"), "x").unwrap();
                p.display().to_string()
            });
            self.conn
                .execute(
                    "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode,
                                        encrypt, status)
                     VALUES (?1, ?1, ?2, ?3, 'mtime_size', 1, 'active')",
                    params![name, self.tenant, path],
                )
                .unwrap();
            self.conn.last_insert_rowid()
        }

        /// Version 1 of `unit`, current; its snapshot id.
        fn snapshot(&self, unit: i64) -> i64 {
            self.conn
                .execute(
                    "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     VALUES (?1, 1, 'full', 'current', '/src')",
                    params![unit],
                )
                .unwrap();
            self.conn.last_insert_rowid()
        }

        /// A staged stage set of `snapshot`; its id.
        fn staged(&self, snapshot: i64) -> i64 {
            self.conn
                .execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices)
                     VALUES (?1, 'staged', 1048576, 1)",
                    params![snapshot],
                )
                .unwrap();
            self.conn.last_insert_rowid()
        }

        /// A volume `label` in `status`, condition ok.
        fn volume(&self, label: &str, status: &str) -> i64 {
            self.conn
                .execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status, sealed_at)
                     VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, ?2,
                             CASE WHEN ?2 = 'sealed' THEN '2026-10-21 10:00:00' END)",
                    params![label, status],
                )
                .unwrap();
            self.conn.last_insert_rowid()
        }

        /// What `setup` makes, rung by rung up to `upto` (UX-5): an
        /// operator, the escrow identity, a drive in `config`, a location.
        fn set_up_to(&self, config: &mut Config, upto: usize) {
            if upto >= 1 {
                self.conn
                    .execute(
                        "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
                        [],
                    )
                    .unwrap();
            }
            if upto >= 2 {
                let op = self.conn.last_insert_rowid();
                self.conn
                    .execute(
                        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, is_escrow)
                         VALUES (?1, 'escrow', 'fp-escrow', 'age1pq1escrow', 1)",
                        params![op],
                    )
                    .unwrap();
            }
            if upto >= 3 {
                config.backends.lto.push(
                    toml::from_str(
                        "name = 'lto0'\ndevice_tape = '/dev/nst0'\ngeneration = 'LTO-6'",
                    )
                    .unwrap(),
                );
            }
            if upto >= 4 {
                self.conn
                    .execute("INSERT INTO locations (name) VALUES ('shelf')", [])
                    .unwrap();
            }
        }

        /// Every rung of `setup` made; the config with its drive.
        fn set_up(&self) -> Config {
            let mut config = Config::default();
            self.set_up_to(&mut config, 4);
            config
        }

        /// A write of `set` to `volume` in `status`.
        fn write(&self, set: i64, volume: i64, status: &str) {
            self.conn
                .execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     SELECT id, snapshot_id, ?2, ?3 FROM stage_sets WHERE id = ?1",
                    params![set, volume, status],
                )
                .unwrap();
        }

        /// A passed full readback of `volume`, started `days` ago.
        fn read_back(&self, volume: i64, days: i64) {
            let at = (chrono::Utc::now().naive_utc() - chrono::Duration::days(days))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            self.conn
                .execute(
                    "INSERT INTO verification_sessions
                         (volume_id, verify_type, outcome, started_at, completed_at)
                     VALUES (?1, 'full', 'passed', ?2, ?2)",
                    params![volume, at],
                )
                .unwrap();
        }
    }

    /// Every state the screen counts, from one catalog: a never-archived
    /// unit, a staged one owing its copy (so under-copied too), an
    /// interrupted write, a sealed copy never read back in full and one read
    /// back past its interval.
    #[test]
    fn the_home_screen_counts_units_by_state_and_names_what_is_due() {
        let c = Catalog::new();
        c.unit("fresh", true);
        let held = c.unit("held", false);
        let set = c.staged(c.snapshot(held));
        let copied = c.unit("copied", false);
        let copied_set = c.staged(c.snapshot(copied));
        c.conn
            .execute(
                "UPDATE stage_sets SET status = 'cleaned' WHERE id = ?1",
                params![copied_set],
            )
            .unwrap();
        let never = c.volume("L-NEVER", "sealed");
        c.write(copied_set, never, "completed");
        let stale = c.volume("L-STALE", "sealed");
        c.write(copied_set, stale, "completed");
        c.read_back(stale, 400);
        let fresh_read = c.volume("L-FRESH", "sealed");
        c.write(copied_set, fresh_read, "completed");
        c.read_back(fresh_read, 10);
        let open = c.volume("L-INT", "initialized");
        c.write(set, open, "interrupted");

        let screen = gather(&c.conn, &c.set_up()).unwrap();
        assert_eq!(screen.active, 3);
        assert_eq!(screen.never_archived, ["fresh"]);
        assert!(screen.dirty.is_empty(), "{screen:?}");
        assert_eq!(screen.pending(), 1);
        assert_eq!(screen.staged, ["held"]);
        assert_eq!(
            screen.under_copied,
            ["held"],
            "the never-archived unit is pending, not counted twice"
        );
        assert_eq!(screen.interrupted, ["L-INT"]);
        let due: Vec<(&str, Option<i64>)> = screen
            .due_verify
            .iter()
            .map(|d| (d.label.as_str(), d.interval_days))
            .collect();
        assert_eq!(
            due,
            [("L-NEVER", None), ("L-STALE", Some(365))],
            "never read back first, then past the default interval; L-FRESH is not due"
        );

        assert_eq!(
            screen.next_commands(),
            [
                "tapectl volume resume L-INT",
                "tapectl snapshot create fresh",
                "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <LOCATION>",
            ],
            "OQ9's order, at most three"
        );

        let text = render_overview(&Overview::Read(Box::new(screen)));
        assert!(text.starts_with("units: 3 active\n"), "{text}");
        assert!(
            text.contains("next:\n  tapectl volume resume L-INT\n"),
            "{text}"
        );
        // Column widths are the render kit's; the words are this screen's.
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for want in [
            "pending 1 (1 never archived, 0 dirty)",
            "staged 1, awaiting a write",
            "under-copied 1, below their copy floor",
            "volumes due a verify: 2 volumes",
            "L-NEVER never read back in full",
            "past its 365-day interval",
        ] {
            assert!(flat.contains(want), "{want:?} in:\n{text}");
        }
    }

    /// OQ9's order holds whichever categories are present, and a volume to
    /// verify comes last.
    #[test]
    fn the_next_commands_follow_oq9_order() {
        let screen = |f: &dyn Fn(&mut HomeScreen)| {
            let mut s = HomeScreen::default();
            f(&mut s);
            s.next_commands()
        };
        let due = DueVerify {
            label: "L1".into(),
            last_full: None,
            interval_days: None,
        };
        assert!(screen(&|_| {}).is_empty());
        assert_eq!(
            screen(&|s| {
                s.dirty = vec!["d".into()];
                s.due_verify = vec![due.clone()];
            }),
            ["tapectl snapshot create d", "tapectl volume verify L1"]
        );
        // Under-copied with nothing staged: the remedy `audit` gives for the
        // first unit's state (#539; it was a bare `stage create a b`, which
        // refuses a unit whose current version is unchanged), the others named.
        assert_eq!(
            screen(&|s| {
                s.under_copied = vec!["a".into(), "b".into()];
                s.short_beyond_run = s.under_copied.clone();
                s.under_copied_remedy = Some("tapectl stage create a --version 1 && W".into());
            }),
            ["tapectl stage create a --version 1 && W  (1 more under-copied: b)"]
        );
        // A pending unit in a collection: the collection run.
        assert_eq!(
            screen(&|s| {
                s.never_archived = vec!["movies/x".into()];
                s.pending_collections = vec![("movies/x".into(), "movies".into())];
            }),
            ["tapectl collection run movies --label <NEW-LABEL> --init --full-confirm --move-to <LOCATION>"]
        );
        // Several interrupted sessions: the first, and the others named.
        assert_eq!(
            screen(&|s| s.interrupted = vec!["A".into(), "B".into()]),
            ["tapectl volume resume A  (1 more interrupted: B)"]
        );
        // Every category: the first three, the verify dropped.
        let all = screen(&|s| {
            s.interrupted = vec!["A".into()];
            s.never_archived = vec!["n1".into(), "n2".into(), "n3".into(), "n4".into()];
            s.staged = vec!["st".into()];
            s.due_verify = vec![due.clone()];
        });
        assert_eq!(all.len(), 3, "{all:?}");
        assert_eq!(
            all[1],
            "tapectl snapshot create --all-pending  (4 units: n1, n2, n3, …)"
        );
        assert!(all[2].starts_with("tapectl volume write"), "{all:?}");
    }

    fn startup_at(home: &Path) -> Startup {
        crate::startup::resolve_from(Some(home.to_str().unwrap()), None, None, None, None).unwrap()
    }

    /// A host with the system config, its archive's state folder beside it.
    struct SystemHost {
        tmp: tempfile::TempDir,
    }

    impl SystemHost {
        fn new() -> SystemHost {
            let host = SystemHost {
                tmp: tempfile::tempdir().unwrap(),
            };
            for dir in ["etc", "state", "own"] {
                std::fs::create_dir(host.p(dir)).unwrap();
            }
            std::fs::write(
                host.p("etc/config.toml"),
                format!("[paths]\nstate = {:?}\n", host.p("state")),
            )
            .unwrap();
            std::fs::write(host.p("tapectl"), "the program").unwrap();
            host
        }

        fn p(&self, rel: &str) -> PathBuf {
            self.tmp.path().join(rel)
        }

        /// What `status` finds unfinished, and prints, in the archive that
        /// `--config`, as `tapectl-op` gives it, or `--home` names.
        fn look(&self, home: Option<&str>, config: Option<&str>) -> (Unfinished, String) {
            let (home, config) = (home.map(|h| self.p(h)), config.map(|c| self.p(c)));
            let mut startup = crate::startup::resolve_from(
                home.as_deref().map(|h| h.to_str().unwrap()),
                config.as_deref().map(|c| c.to_str().unwrap()),
                None,
                None,
                None,
            )
            .unwrap();
            startup.system_config_file = Some(self.p("etc/config.toml"));
            let around = Surroundings {
                program: self.p("tapectl"),
                host: "here".into(),
                ..surroundings(&SystemPlaces::host())
            };
            let found = Unfinished::read(&startup, &around);
            let text = found.render(&startup);
            (found, text)
        }

        fn rehearsed_on(&self, host: &str) {
            use crate::setup::system::state::{rehearsal_record_file, RehearsalRecord};
            use sha2::Digest;
            let sha256 = format!("{:x}", sha2::Sha256::digest("the program"));
            let file = rehearsal_record_file(&self.p("state"), &sha256);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let record = RehearsalRecord {
                at: "2026-12-28T08:00:00Z".into(),
                serial: "E01001L6".into(),
                version: "2.6.0".into(),
                host: host.into(),
            };
            std::fs::write(file, record.to_text()).unwrap();
        }
    }

    const SYSTEM: Option<&str> = Some("etc/config.toml");

    /// 2.6.0 T3.4: what is left to finish on a host with the system config.
    #[test]
    fn a_system_archive_names_what_is_unfinished() {
        let host = SystemHost::new();
        let (found, text) = host.look(None, SYSTEM);
        assert_eq!(found.escrow_not_confirmed, Some(false));
        assert_eq!(found.rehearsed, Some(false));
        assert_eq!(found.upgrade_pending, None);
        assert!(
            text.starts_with("rehearsal: ") && text.lines().count() == 1,
            "{text}"
        );

        // Another host's record does not count; this one's does.
        host.rehearsed_on("elsewhere");
        assert_eq!(host.look(None, SYSTEM).0.rehearsed, Some(false));
        host.rehearsed_on("here");
        let (found, text) = host.look(None, SYSTEM);
        assert_eq!((found.rehearsed, text.as_str()), (Some(true), ""));
        // Another build has not passed it.
        std::fs::write(host.p("tapectl"), "another program").unwrap();
        assert_eq!(host.look(None, SYSTEM).0.rehearsed, Some(false));

        std::fs::write(host.p("state/escrow-not-confirmed"), "").unwrap();
        std::fs::write(
            host.p("etc/upgrade-pending"),
            "2.6.0 2.7.0 2027-01-02T03:04:05Z\n",
        )
        .unwrap();
        let (found, text) = host.look(None, SYSTEM);
        let mut json = serde_json::json!({});
        found.add_to(&mut json);
        assert_eq!(
            json,
            serde_json::json!({
                "escrow_not_confirmed": true,
                "rehearsed": false,
                "upgrade_pending": {"from": "2.6.0", "to": "2.7.0"},
            })
        );
        assert!(
            text.contains("from 2.6.0 to 2.7.0 is not finished"),
            "{text}"
        );
        assert!(text.contains("tapectl setup --system asks\n"), "{text}");

        // A mark that cannot be read is an upgrade all the same.
        std::fs::write(host.p("etc/upgrade-pending"), "").unwrap();
        let (found, text) = host.look(None, SYSTEM);
        assert_eq!(found.upgrade_pending, Some(PendingUpgrade::default()));
        assert!(text.contains("upgrade: the one is not finished"), "{text}");
    }

    /// A home of an account's own on the same host has no upgrade and no
    /// rehearsal; it is told of its own escrow secret alone.
    #[test]
    fn an_own_home_is_told_of_its_escrow_secret_alone() {
        let host = SystemHost::new();
        std::fs::write(host.p("etc/upgrade-pending"), "2.6.0 2.7.0 x\n").unwrap();
        let (found, text) = host.look(Some("own"), None);
        assert_eq!(text, "");
        assert_eq!(
            found,
            Unfinished {
                escrow_not_confirmed: Some(false),
                ..Unfinished::default()
            }
        );
        std::fs::write(host.p("own/escrow-not-confirmed"), "").unwrap();
        let (_, text) = host.look(Some("own"), None);
        let command = format!("tapectl --home {} setup asks", host.p("own").display());
        assert!(text.contains(&command), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    /// An operator may not look into the state folder: that is "not known",
    /// never "no".
    #[test]
    fn what_this_account_cannot_see_is_null() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            eprintln!("skipped: root enters a mode-0 folder");
            return;
        }
        let host = SystemHost::new();
        let close = |mode| {
            std::fs::set_permissions(host.p("state"), std::fs::Permissions::from_mode(mode))
                .unwrap()
        };
        close(0o000);
        let (found, text) = host.look(None, SYSTEM);
        close(0o700);
        assert_eq!((found.escrow_not_confirmed, found.rehearsed), (None, None));
        assert_eq!(text, "");
    }

    /// OQ6: no catalog is "not initialized", exit 2, naming the path; JSON
    /// keeps `logs_dir` and `sessions` and says why in `error`.
    #[test]
    fn a_missing_catalog_is_not_initialized_and_exits_2() {
        let home = tempfile::tempdir().unwrap();
        let startup = startup_at(home.path());
        let o = overview(&startup);
        assert_eq!(o.exit_code(), EXIT_ERROR);
        match &o {
            Overview::Unreadable(why) => {
                assert!(why.contains("not initialized"), "{why}");
                assert!(why.contains(&home.path().display().to_string()), "{why}");
            }
            other => panic!("{other:?}"),
        }
        assert!(
            !home.path().join("tapectl.db").exists(),
            "status made no catalog"
        );
        let json = overview_json(&startup, &[], &o);
        assert_eq!(
            json["logs_dir"],
            home.path().join("logs").display().to_string()
        );
        assert_eq!(json["sessions"], serde_json::json!([]));
        assert_eq!(json["home_source"], "home_flag");
        assert_eq!(json["exit_code"], EXIT_ERROR);
        assert!(json["units"].is_null() && json["next"].is_null(), "{json}");
    }

    /// U6 (ADR-0012 item 347, Q14): a busy catalog is the exit table's 75,
    /// "run it again", in the exit status and the JSON's `exit_code`, as for
    /// every other command that opens the catalog; any other failure to
    /// open or read it stays 2.
    #[test]
    fn a_busy_catalog_exits_75_and_any_other_failure_2() {
        let home = tempfile::tempdir().unwrap();
        let startup = startup_at(home.path());
        let sqlite_busy = || {
            TapectlError::Database(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            ))
        };
        for busy in [
            sqlite_busy(),
            TapectlError::CatalogBusy("the catalog was busy".into()),
        ] {
            let o = Overview::catalog_error("cannot read the catalog", &busy);
            assert_eq!(o.exit_code(), crate::error::EXIT_CATALOG_BUSY, "{o:?}");
            let json = overview_json(&startup, &[], &o);
            assert_eq!(json["exit_code"], crate::error::EXIT_CATALOG_BUSY, "{json}");
            assert!(
                json["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("cannot read the catalog: "),
                "{json}"
            );
            assert_eq!(render_overview(&o), "", "said on stderr, as an error");
        }
        let corrupt = TapectlError::Other("file is not a database".into());
        let o = Overview::catalog_error("failed to open the catalog", &corrupt);
        assert_eq!(o.exit_code(), EXIT_ERROR, "{o:?}");
        assert_eq!(overview_json(&startup, &[], &o)["exit_code"], EXIT_ERROR);
    }

    /// OQ9: an account that may not open the catalog is shown its part and
    /// told who sees the rest; that is the designed view, exit 0.
    #[test]
    fn a_catalog_this_account_may_not_open_is_the_ops_view_and_exits_0() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            eprintln!("skipped: root opens a mode-0 file");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("tapectl.db");
        std::fs::write(&db, "").unwrap();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o000)).unwrap();
        let startup = startup_at(home.path());
        let o = overview(&startup);
        assert!(matches!(o, Overview::NeedsServiceUser), "{o:?}");
        assert_eq!(o.exit_code(), EXIT_SUCCESS);
        assert_eq!(render_overview(&o), format!("{NEEDS_SERVICE_USER}\n"));
        assert!(NEEDS_SERVICE_USER.contains("tapectl-op status"));
        let json = overview_json(&startup, &[], &o);
        assert_eq!(json["note"], NEEDS_SERVICE_USER);
        assert!(json.get("error").is_none(), "{json}");
    }

    #[test]
    fn an_unreadable_logs_directory_names_the_ops_group() {
        let err = read_sessions(Path::new("/nonexistent/tapectl/logs"), 5)
            .unwrap_err()
            .to_string();
        assert!(err.contains("[ops] group"), "{err}");
        assert!(err.contains("that home's config.toml"), "{err}");
    }

    /// R3 risk 5, a split layout: an account that can read the config and
    /// not the state folder is shown the sessions in the logs folder that
    /// `[paths]` names, and sent to the service user for the rest; one that
    /// cannot read the logs is told which config names their group.
    #[test]
    fn a_split_layout_s_logs_are_found_by_its_config() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (state, logs) = (tmp.path().join("state"), tmp.path().join("log"));
        for d in [&state, &logs] {
            std::fs::create_dir(d).unwrap();
        }
        let config = tmp.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "[paths]\nstate = {:?}\nlogs = {:?}\n",
                state.to_str().unwrap(),
                logs.to_str().unwrap()
            ),
        )
        .unwrap();
        std::fs::write(state.join("tapectl.db"), "").unwrap();
        std::fs::write(
            logs.join("20261001T031240Z-volume-write-L6-0001-4242.log"),
            RUNNING,
        )
        .unwrap();
        let startup =
            crate::startup::resolve_from(None, config.to_str(), None, None, None).unwrap();
        let mode = |dir: &Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&state, 0o000);
        let root = std::fs::read_dir(&state).is_ok();
        let seen = overview(&startup);
        let code = run(&startup, 5, true);
        mode(&state, 0o700);
        if root {
            return; // root reads anything: nothing to prove here
        }
        assert!(matches!(seen, Overview::NeedsServiceUser), "{seen:?}");
        assert_eq!(code.unwrap(), 0);
        assert_eq!(read_sessions(&startup.paths.logs_dir, 5).unwrap().len(), 1);

        mode(&logs, 0o000);
        let err = run(&startup, 5, true);
        mode(&logs, 0o700);
        let err = err.unwrap_err().to_string();
        for needed in [
            logs.to_str().unwrap(),
            config.to_str().unwrap(),
            "[ops] group",
        ] {
            assert!(err.contains(needed), "{needed}: {err}");
        }
        assert!(!err.contains("that home's config.toml"), "{err}");
    }

    /// #529: v1 current, v2 minted and never staged, the source equal to v2.
    /// The home screen counts it pending and its next command stages it.
    #[test]
    fn the_home_screen_counts_a_newest_snapshot_never_staged_as_pending() {
        let c = Catalog::new();
        c.unit("moved-on", true);
        let config = Config::default();
        crate::staging::snapshot_create(&c.conn, "moved-on", &config).unwrap();
        c.conn
            .execute("UPDATE snapshots SET status = 'current'", [])
            .unwrap();
        std::fs::write(c.dir.path().join("moved-on").join("f.txt"), "a longer edit").unwrap();
        crate::staging::snapshot_create(&c.conn, "moved-on", &config).unwrap();

        let screen = gather(&c.conn, &c.set_up()).unwrap();
        assert_eq!(screen.unstaged, ["moved-on"], "{screen:?}");
        assert_eq!(screen.pending(), 1);
        assert_eq!(screen.next_commands()[0], "tapectl stage create moved-on");
        let text = render_overview(&Overview::Read(Box::new(screen)));
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("pending 1 (0 never archived, 0 dirty, 1 unstaged)"),
            "{text}"
        );
    }

    /// #539 (C2): a tape-only unit below its copy floor is on the home screen,
    /// and the suggestion for an under-copied unit is the command `audit`
    /// gives, not a bare `stage create` that refuses.
    #[test]
    fn a_tape_only_unit_below_its_floor_is_under_copied_with_audits_remedy() {
        let c = Catalog::new();
        let unit = c.unit("gone", false);
        c.conn
            .execute(
                "UPDATE units SET status = 'tape_only' WHERE id = ?1",
                params![unit],
            )
            .unwrap();
        let set = c.staged(c.snapshot(unit));
        c.conn
            .execute(
                "UPDATE stage_sets SET status = 'cleaned' WHERE id = ?1",
                params![set],
            )
            .unwrap();
        // Its only copy is on a volume that is no longer in service.
        let lost = c.volume("L-LOST", "retired");
        c.write(set, lost, "completed");
        let screen = gather(&c.conn, &c.set_up()).unwrap();
        assert_eq!(screen.under_copied, ["gone"], "{screen:?}");
        let remedy = screen.under_copied_remedy.clone().expect("a remedy");
        assert!(
            remedy.contains("catalog locate gone"),
            "no source to stage from, so no `stage create`: {remedy}"
        );
        assert_eq!(screen.next_commands()[0], remedy);
    }

    /// A collection's unit that no tape holds, changed since its snapshot, is
    /// pending and under-copied at once: the collection's run is the whole
    /// remedy, as in `audit --action-plan`. The home screen gave a `snapshot
    /// create && stage create && volume write` of the unit beside it, which,
    /// followed after the run, staged the version the run had superseded.
    #[test]
    fn a_collections_changed_unwritten_unit_is_one_next_command() {
        let c = Catalog::new();
        let root = |name: &str| {
            let dir = c.dir.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir.canonicalize().unwrap()
        };
        let mut config = c.set_up();
        for name in ["photo box", "video"] {
            config.collections.push(crate::config::CollectionConfig {
                name: name.into(),
                root: root(name).to_string_lossy().to_string(),
                tenant: "t".into(),
                unit_depth: 1,
                exclude: vec![],
                archive_set: None,
                dotfiles: true,
                snapshot_command: None,
                release_command: None,
            });
        }
        let next = || gather(&c.conn, &config).unwrap().next_commands();
        let changed = |unit: &str| {
            c.unit(unit, true);
            crate::staging::snapshot_create(&c.conn, unit, &config).unwrap();
            std::fs::write(c.dir.path().join(unit).join("g.txt"), "more").unwrap();
        };
        let run = |name: &str| {
            format!(
                "tapectl collection run {name} --label <NEW-LABEL> --init --full-confirm \
                 --move-to <LOCATION>"
            )
        };

        changed("photo box/a");
        let screen = gather(&c.conn, &config).unwrap();
        assert_eq!(screen.dirty, ["photo box/a"], "{screen:?}");
        assert_eq!(screen.under_copied, ["photo box/a"], "{screen:?}");
        assert_eq!(screen.next_commands(), [run("'photo box'")]);

        // Not changed, only never staged: the run too.
        c.unit("photo box/b", true);
        crate::staging::snapshot_create(&c.conn, "photo box/b", &config).unwrap();
        assert_eq!(gather(&c.conn, &config).unwrap().unstaged, ["photo box/b"]);
        assert_eq!(next(), [run("'photo box'")]);

        // A unit the run does not remedy keeps its own line, named alone:
        // one copy on tape, and its policy asks two.
        let set = c.staged(c.snapshot(c.unit("solo", false)));
        c.conn
            .execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();
        c.write(set, c.volume("L-ONE", "sealed"), "completed");
        let lines = next();
        assert_eq!(lines[0], run("'photo box'"));
        assert!(
            lines[1].starts_with("tapectl volume read-slices solo --from L-ONE"),
            "{lines:?}"
        );
        assert!(!lines[1].contains("under-copied"), "{lines:?}");

        // Another collection's unit is fixed by that collection's run.
        changed("video/v");
        let screen = gather(&c.conn, &config).unwrap();
        assert_eq!(screen.under_copied.len(), 4, "{screen:?}");
        let lines = screen.next_commands();
        assert_eq!(lines[0], run("'photo box'"));
        assert!(
            lines[1].ends_with("(1 more under-copied: video/v)"),
            "{lines:?}"
        );
        c.conn
            .execute("DELETE FROM writes", [])
            .and_then(|_| c.conn.execute("DELETE FROM stage_sets", []))
            .and_then(|_| {
                c.conn
                    .execute("DELETE FROM snapshots WHERE source_path = '/src'", [])
            })
            .and_then(|_| c.conn.execute("DELETE FROM units WHERE name = 'solo'", []))
            .unwrap();
        assert_eq!(next()[..2], [run("'photo box'"), run("video")]);
    }

    /// #534: a folder under a collection root that is no unit is counted on
    /// the home screen, with `collection sync` as the next command.
    #[test]
    fn the_home_screen_counts_a_folder_under_a_collection_root_that_is_no_unit() {
        let c = Catalog::new();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("fresh-folder")).unwrap();
        let mut config = c.set_up();
        config.collections.push(crate::config::CollectionConfig {
            name: "keepsake".into(),
            root: root.path().to_string_lossy().to_string(),
            tenant: "t".into(),
            unit_depth: 1,
            exclude: vec![],
            archive_set: None,
            dotfiles: true,
            snapshot_command: None,
            release_command: None,
        });
        let screen = gather(&c.conn, &config).unwrap();
        assert_eq!(screen.unsynced, [("keepsake".to_string(), 1)]);
        assert_eq!(screen.next_commands(), ["tapectl collection sync"]);
        // U1 (ADR-0012 item 347, Q14): the printed command parses as shown;
        // `collection sync` takes no NAME and syncs every collection.
        use clap::Parser;
        let line = &screen.next_commands()[0];
        crate::cli::Cli::try_parse_from(line.split(' '))
            .unwrap_or_else(|e| panic!("{line:?} does not parse: {e}"));
        let text = render_overview(&Overview::Read(Box::new(screen)));
        assert!(text.contains("1 folder under collections"), "{text}");
    }

    /// UX-5 (ADR-0012 item 339): before the ladder, `status` names the first
    /// rung of `setup` the home lacks, in setup's order: an operator, the
    /// escrow identity, a drive, a location, a unit. A home with all of them
    /// and nothing to do says so; `--json` names the gap beside `next`.
    #[test]
    fn the_next_command_first_finishes_setup_rung_by_rung() {
        let rungs = [
            (SetupGap::NoOperator, "tapectl setup"),
            (SetupGap::NoEscrow, "tapectl key generate --escrow"),
            (SetupGap::NoDrive, "tapectl drive add --name <NAME>"),
            (SetupGap::NoLocation, "tapectl location add <LOCATION>"),
            (SetupGap::NoUnit, "tapectl collection add <NAME> <ROOT>"),
        ];
        for (made, (gap, command)) in rungs.iter().enumerate() {
            let c = Catalog::new();
            let mut config = Config::default();
            c.set_up_to(&mut config, made);
            let screen = gather(&c.conn, &config).unwrap();
            assert_eq!(screen.setup_gap, Some(*gap), "{made} rungs made");
            let next = screen.next_commands();
            assert!(next[0].starts_with(command), "{gap:?}: {next:?}");
            let text = render_overview(&Overview::Read(Box::new(screen.clone())));
            // Review 15 delta w1-catalog-3: the empty-next line, as it is
            // spelled now, never shows while a rung is missing.
            assert!(!text.contains("next: nothing to write"), "{gap:?}: {text}");
            let startup = startup_at(c.dir.path());
            let json = overview_json(&startup, &[], &Overview::Read(Box::new(screen)));
            assert_eq!(json["setup_gap"], gap.key(), "{json}");
            assert_eq!(json["next"][0], next[0].as_str(), "{json}");
        }
        assert!(SetupGap::NoUnit
            .command()
            .contains("tapectl unit init <PATH>"));
        assert!(SetupGap::NoEscrow
            .command()
            .contains("tapectl key import --escrow"));

        // Every rung made and a unit: the ladder alone.
        let c = Catalog::new();
        let config = c.set_up();
        c.unit("u", false);
        let screen = gather(&c.conn, &config).unwrap();
        assert_eq!(screen.setup_gap, None, "{screen:?}");
        let startup = startup_at(c.dir.path());
        let json = overview_json(&startup, &[], &Overview::Read(Box::new(screen.clone())));
        assert!(json["setup_gap"].is_null(), "{json}");
        let next = screen.next_commands();
        assert!(!next.is_empty(), "{screen:?}");
        for (_, command) in rungs {
            assert!(!next.iter().any(|n| n.starts_with(command)), "{next:?}");
        }

        // A unit that is tape-only is a unit: no `collection add` for it.
        let c = Catalog::new();
        let config = c.set_up();
        let gone = c.unit("gone", false);
        c.conn
            .execute(
                "UPDATE units SET status = 'tape_only' WHERE id = ?1",
                params![gone],
            )
            .unwrap();
        let screen = gather(&c.conn, &config).unwrap();
        assert_eq!(screen.setup_gap, None, "{screen:?}");
    }

    /// Review 15 #11 (B7-5) and delta w1-catalog-3: with every rung made
    /// and nothing to write or verify, the home screen says that is all it
    /// judged and names `audit` for the rest; it never says "nothing to do"
    /// (read as "safe" while `audit` found places, keys, drills or tapes
    /// short).
    #[test]
    fn an_empty_next_names_audit_for_what_status_does_not_judge() {
        // Every rung made (no setup gap), and nothing pending.
        let screen = HomeScreen::default();
        assert!(
            screen.next_commands().is_empty(),
            "positive control: nothing to write or verify: {screen:?}"
        );
        let text = render_overview(&Overview::Read(Box::new(screen)));
        assert!(
            text.contains(
                "next: nothing to write or verify; `tapectl audit` judges places, keys, \
                 drills and tapes\n"
            ),
            "{text}"
        );
        assert!(!text.contains("nothing to do"), "{text}");
    }

    /// UX-5: a home that lacks a location but holds a staged unit names
    /// `location add` first, then the write, whose placeholder is
    /// `<LOCATION>`.
    #[test]
    fn a_missing_location_comes_before_the_write_it_would_move_to() {
        let c = Catalog::new();
        let mut config = Config::default();
        c.set_up_to(&mut config, 3);
        let held = c.unit("held", false);
        c.staged(c.snapshot(held));
        let screen = gather(&c.conn, &config).unwrap();
        assert_eq!(
            screen.next_commands(),
            [
                "tapectl location add <LOCATION>",
                "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <LOCATION>",
            ]
        );
    }
}
