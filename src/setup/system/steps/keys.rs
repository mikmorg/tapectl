//! Step 5 of 13, `keys`: keys.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: `init` as the service user: operator name, the escrow question as
//! > `setup` has it today (`ask_escrow`): adopted (`--escrow-public-key`),
//! > minted (asked; under `--yes` only with `--mint-escrow`), or none
//! > (`--no-escrow`). Under `--yes` it behaves as `first-run.sh --auto` did (R1
//! > step 7). The secret goes to the terminal alone. **Before it prints, the
//! > mark `<state>/escrow-not-confirmed` is written; setup waits for the word
//! > `written`; the mark is removed.** A run that died in between is asked again
//! > by the next `setup` and named by `status`
//! >
//! > Done when: an operator tenant and an escrow key exist, and no mark
//! >
//! > Was: 7
//!
//! **No secret passes through here.** `init` (and `key generate --escrow`)
//! prints the escrow secret itself, on the terminal
//! ([`crate::setup::system::host::Host::service_terminal`] captures nothing), and what is typed at the
//! question about it is compared with one word and dropped
//! ([`crate::setup::Ask::typed_word`]).
//!
//! The mark is asked about before the first step ([`before_the_steps`]), and
//! by this step, which the finish of an upgrade runs first.

use super::{Cx, Step, StepError, StepState};
use crate::setup::system::answers::Resolved;
use crate::setup::system::host::HostError;
use crate::setup::system::state::CatalogState;
use crate::setup::system::values::{ArgumentPath, EscrowKey, TenantName};
use crate::setup::system::{ServiceSide, SetupError};
use crate::setup::{
    set_aside_line, EscrowRefusal, Mode, Unconfirmed, ABOUT_THE_ESCROW, ADOPT_QUESTION,
    CLEAR_THE_SCREEN, MINT_QUESTION, ON_PAPER, ON_PAPER_EARLIER, SECRET_IN_A_FILE, SHOWN_EARLIER,
    WHICH_KEY, WRITTEN,
};

/// The step's name, and `--through`'s word for it.
const NAME: &str = "keys";

const SETUP: &str = "tapectl setup --system";

/// The service user's commands that set and clear the mark.
const MARK_SET: [&str; 3] = ["setup-service", "escrow-mark", "set"];
const MARK_CLEAR: [&str; 3] = ["setup-service", "escrow-mark", "clear"];

/// What a yes at the escrow question would be on the command line.
const ESCROW_FLAG: &str = "--escrow-public-key";

/// Said when the mark of a run that minted nothing is taken away.
const NOTHING_SHOWN: &str =
    "An earlier run stopped before it made an escrow identity: no secret was shown.";

/// Step 5, `keys`.
pub struct Keys;

/// Why the step stopped. (Of the escrow secret and paper:
/// [`EscrowRefusal`].)
#[derive(Debug, thiserror::Error)]
pub enum KeysRefusal {
    /// `--yes`, no escrow key, and nothing says which it is to be.
    #[error(
        "--yes never decides about the escrow identity, the one key that reads every tape if \
         everything else is lost: nothing was made. Run it again with --mint-escrow (its secret \
         is shown once, to copy onto paper), --escrow-public-key FILE to adopt the public key of \
         one you already hold, or --no-escrow to go on without one{}",
        match not_known {
            Some(side) => format!(
                ". What this host has already is not known yet ({side}): if it may have an archive, \
                 run `{SETUP}` without --yes instead"
            ),
            None => String::new(),
        }
    )]
    NoEscrowAnswer {
        /// Why the service user's side could not be asked whether there is
        /// an escrow key; `None` when it was, and there is none.
        not_known: Option<ServiceSide>,
    },

    /// `--adopt-keys-from` names a folder that does not hold the operator's
    /// key. It never becomes a new one (the guarantees ledger's G7).
    #[error(
        "there is no {} to adopt as the operator's key, so nothing was made. Put the operator's \
         key file there under that name, or give --operator the name it has, then run `{SETUP}` \
         again. A new key would not open the tapes the old one does",
        file.as_str()
    )]
    OperatorKeyMissing {
        /// The file.
        file: ArgumentPath,
    },

    /// The escrow public key does not parse.
    #[error(
        "the escrow public key was refused and nothing was made: {why}. Give the escrow's \
         post-quantum public key (age1pq1…), or the file `age-keygen -y escrow.key` writes"
    )]
    EscrowKeyInvalid {
        /// The parser's words.
        why: String,
    },

    /// The archive has an escrow key, and it is not the one given. Tapes
    /// would go on being sealed to the first.
    #[error(
        "this archive's escrow key is not the one given: the archive has the key with the \
         FINGERPRINT {registered}, and the one given has {given}. No command replaces an escrow \
         identity. To go on with the archive's own, leave {ESCROW_FLAG} out (or \
         `escrow-public-key` in the answers file). {}",
        other_key_way_out(state, *volumes)
    )]
    OtherEscrowKey {
        /// The FINGERPRINT of the archive's.
        registered: String,
        /// The FINGERPRINT of the one given.
        given: String,
        /// The state folder.
        state: std::path::PathBuf,
        /// How many volumes the catalog records.
        volumes: u64,
    },

    /// `init --dry-run` refused, so `init` was not run.
    #[error("{}", init_refused(line, *status, unreadable))]
    InitRefused {
        /// The command line.
        line: String,
        /// Its exit status.
        status: i32,
        /// The key files it was given, which the service user has to be able
        /// to read.
        unreadable: Vec<String>,
    },

    /// The command that makes the keys failed.
    #[error(
        "`{line}` exited {status}; why is above.{} Run `{SETUP}` again once that is put right",
        match escrow {
            AfterFailure::NothingMinted => " No escrow identity was made.",
            AfterFailure::MayBeMinted => {
                " An escrow identity may have been made, so the next run asks whether its secret \
                 is on paper."
            }
            AfterFailure::NotMinting => "",
        }
    )]
    Failed {
        /// The command line.
        line: String,
        /// Its exit status.
        status: i32,
        /// What became of the escrow identity.
        escrow: AfterFailure,
    },

    /// The catalog is there and no `init` finished it.
    #[error(
        "{} holds a catalog with no operator: an `init` stopped half way. Set what it left aside \
         with `{aside}`, then run `{SETUP}` again",
        state.display()
    )]
    HalfMade {
        /// The state folder.
        state: std::path::PathBuf,
        /// The command that sets it aside.
        aside: String,
    },

    /// Keys, and no catalog: it is lost. A new archive beside them would have
    /// an escrow identity none of its tapes knows, so `init` refuses it too
    /// ([`crate::startup::refuse_a_lost_catalog`]).
    #[error(
        "{state} holds an archive's keys and no catalog, so its catalog is lost and setup makes no \
         keys beside them. Put it back from the newest `db backup` copy: `tapectl-op db import \
         BACKUP`. With no copy, it comes back from the tapes: docs/keys-and-recovery.md, runbook \
         C, which has you move {keys} out of that folder and keep it. Then run `{SETUP}` again. (For a \
         new archive, move {keys} out too, and keep it)",
        state = state.display(),
        keys = state.join("keys").display()
    )]
    CatalogLost {
        /// The state folder.
        state: std::path::PathBuf,
    },

    /// The catalog does not open, so whether the keys are there is not
    /// known. Setup makes none beside it.
    #[error(
        "the catalog in {} cannot be read, so setup makes no keys: {why}",
        state.display()
    )]
    CatalogOutOfReach {
        /// The state folder.
        state: std::path::PathBuf,
        /// Why, and what to do.
        why: String,
    },
}

/// Whether a command that failed made an escrow identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterFailure {
    /// It was not to make one.
    NotMinting,
    /// The catalog was read afterwards and has none.
    NothingMinted,
    /// The catalog has one, or could not be read.
    MayBeMinted,
}

fn init_refused(line: &str, status: i32, unreadable: &[String]) -> String {
    let mut text = format!("`{line}` exited {status}, so nothing was made; why is above.");
    if !unreadable.is_empty() {
        let files = unreadable.join(" ");
        text += &format!(
            " If it could not read {}: `sudo setfacl -m u:tapectl:r {files}`, and `sudo setfacl \
             -m u:tapectl:x` on each folder above that is closed to it.",
            unreadable.join(" or ")
        );
    }
    text + &format!(" Put that right, then run `{SETUP}` again")
}

/// How an archive comes to have the escrow key that was given.
fn other_key_way_out(state: &std::path::Path, volumes: u64) -> String {
    let anew = format!(
        "Only a new archive can have the one given: set this one aside with `{}`, delete the \
         .tapectl-unit.toml of each unit it has registered, then run `{SETUP}` again",
        set_aside_line(state, true, false)
    );
    match volumes {
        0 => anew,
        n => format!(
            "The catalog records {n} volume{}, sealed to the archive's own key: keep that key's \
             paper, and the folder this archive is set aside in, as long as those tapes. {anew}",
            if n == 1 { "" } else { "s" }
        ),
    }
}

/// What becomes of the escrow identity.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Escrow {
    /// A new one; its secret is shown once.
    Mint,
    /// The public key, or the file only the service user may be able to
    /// read, as `init` takes either.
    Adopt(String),
    /// None: `--no-escrow`.
    Without,
}

/// What the archive has.
enum Found {
    /// No catalog: `init` makes everything.
    Nothing,
    /// An operator, and whether an escrow key.
    Operator { name: String, escrow_key: bool },
}

fn found(cx: &Cx) -> Result<Found, StepError> {
    let state = cx.answers.state.value.as_path().to_path_buf();
    let out_of_reach = |why: String| {
        StepError::refused(KeysRefusal::CatalogOutOfReach {
            state: state.clone(),
            why,
        })
    };
    match &cx.state.catalog {
        CatalogState::Absent if cx.state.keys_without_catalog => {
            return Err(StepError::refused(KeysRefusal::CatalogLost { state }))
        }
        CatalogState::Absent => return Ok(Found::Nothing),
        CatalogState::Unreadable { why } => {
            return Err(out_of_reach(format!(
                "{why}. `tapectl-op db fsck` says more, and docs/troubleshooting.md how a catalog \
                 is put back from a copy"
            )))
        }
        CatalogState::Newer { schema, latest } => {
            return Err(out_of_reach(format!(
                "a newer tapectl made it (schema {schema}, and this one knows {latest}). Install \
                 that version again"
            )))
        }
        CatalogState::Current { .. } | CatalogState::Older { .. } => {}
    }
    let archive = cx.state.archive.as_ref();
    match archive.and_then(|archive| Some((archive.operator.clone()?, archive.escrow_key))) {
        Some((name, escrow_key)) => Ok(Found::Operator { name, escrow_key }),
        None => Err(StepError::refused(KeysRefusal::HalfMade {
            aside: set_aside_line(&state, true, cx.state.escrow_not_confirmed),
            state,
        })),
    }
}

/// Whether the mark is there and the catalog can say what it is about. A
/// catalog that is not there says nothing: it may be lost, with the keys
/// still there and the secret on no paper. `init --dry-run` tells that from a
/// run that stopped early, and the mark stays until it has ([`init`]).
fn marked(cx: &Cx) -> bool {
    cx.state.escrow_not_confirmed && cx.state.catalog != CatalogState::Absent
}

/// Whether the archive may have an escrow identity, whose secret was then
/// shown. Asked of an absent catalog only once `init --dry-run` has passed.
fn shown(cx: &Cx) -> bool {
    match (&cx.state.catalog, &cx.state.archive) {
        (CatalogState::Absent, _) => false,
        (_, Some(archive)) => archive.escrow_key,
        (_, None) => true,
    }
}

fn unconfirmed(cx: &Cx) -> Unconfirmed {
    Unconfirmed {
        state: cx.answers.state.value.as_path().to_path_buf(),
        volumes: cx.state.archive.as_ref().map(|archive| archive.volumes),
        system: true,
    }
}

/// Before the first step: the mark an earlier run left is asked about before
/// anything else is done, and `--yes` with no word about the escrow identity
/// is refused before anything is made. Nothing to do where `steps` has no
/// `keys`.
pub(in crate::setup::system) fn before_the_steps(
    steps: &[Box<dyn Step>],
    cx: &mut Cx,
    through: Option<&str>,
) -> Result<(), SetupError> {
    let at = |name: &str| steps.iter().position(|step| step.name() == name);
    let Some(keys) = at(NAME) else {
        return Ok(());
    };
    let stopped = |source| SetupError::Step {
        number: keys + 1,
        of: steps.len(),
        step: NAME,
        source,
    };
    if marked(cx) {
        if cx.mode == Mode::DryRun {
            cx.say(&format!("before the first step, would: {}", would_ask(cx)));
        } else {
            ask_first(cx).map_err(stopped)?;
        }
    }
    let reached = through.and_then(at).is_none_or(|last| last >= keys);
    let has_one = cx.state.archive.as_ref().is_some_and(|a| a.escrow_key);
    if cx.mode == Mode::Yes && reached && !has_one && !answered(&cx.answers) {
        let mut not_known = Some(cx.service_side);
        if cx.service_side == ServiceSide::Ready {
            // An archive that is there and cannot be used has its own
            // refusal: an answer about the escrow would not help it.
            found(cx).map_err(stopped)?;
            not_known = None;
        }
        return Err(stopped(StepError::refused(KeysRefusal::NoEscrowAnswer {
            not_known,
        })));
    }
    Ok(())
}

/// Whether a flag or the file says what becomes of the escrow identity.
fn answered(answers: &Resolved) -> bool {
    answers.mint_escrow || answers.no_escrow || answers.escrow_public_key.is_some()
}

fn would_ask(cx: &Cx) -> &'static str {
    if shown(cx) {
        "ask whether the escrow secret an earlier run showed is on paper"
    } else {
        "take away the mark of a run that stopped before it made an escrow identity"
    }
}

/// Ask about the secret an earlier run showed. `--yes`, which cannot ask, is
/// refused. A mark beside an archive with no escrow key is a run that
/// stopped before it made one, and is taken away.
fn ask_first(cx: &mut Cx) -> Result<(), StepError> {
    if !shown(cx) {
        cx.say(NOTHING_SHOWN);
        cx.service_ok(&MARK_CLEAR)?;
    } else if cx.mode == Mode::Yes {
        return Err(StepError::refused(EscrowRefusal::CannotAsk(unconfirmed(
            cx,
        ))));
    } else {
        cx.say(SHOWN_EARLIER);
        on_paper(cx, ON_PAPER_EARLIER)?;
    }
    Ok(cx.read_state()?)
}

/// Wait for the word [`WRITTEN`], then take the mark away.
fn on_paper(cx: &mut Cx, question: &str) -> Result<(), StepError> {
    if !cx.ask.typed_word(question, WRITTEN, SETUP)? {
        cx.transcript
            .note("  the escrow secret is not confirmed as on paper");
        return Err(StepError::refused(EscrowRefusal::NotOnPaper(unconfirmed(
            cx,
        ))));
    }
    cx.transcript
        .note("  the escrow secret is confirmed as on paper");
    cx.service_ok(&MARK_CLEAR)?;
    cx.say(&format!("  {CLEAR_THE_SCREEN}"));
    Ok(())
}

/// What becomes of the escrow identity: as a flag or the file says, else
/// asked. With someone there to read it off the screen, none is minted while
/// its secret would go into a file or a pipe.
fn settle_escrow(cx: &mut Cx) -> Result<Escrow, StepError> {
    let escrow = match given(&cx.answers)? {
        Some(escrow) => escrow,
        None => ask_escrow(cx)?,
    };
    if escrow == Escrow::Mint && cx.mode == Mode::Ask && !cx.host.stderr_is_terminal() {
        return Err(StepError::refused(EscrowRefusal::NotOnATerminal {
            setup: SETUP,
        }));
    }
    Ok(escrow)
}

/// What a flag or the file says becomes of the escrow identity.
fn given(answers: &Resolved) -> Result<Option<Escrow>, StepError> {
    if answers.no_escrow {
        return Ok(Some(Escrow::Without));
    }
    if answers.mint_escrow {
        return Ok(Some(Escrow::Mint));
    }
    answers
        .escrow_public_key
        .as_ref()
        .map(|key| adopt(&key.value))
        .transpose()
}

/// The key to adopt, typed out: the service user cannot enter most people's
/// homes, so a file is read here, as the operator, and `init` is given what
/// it holds. One this account may not read is left to `init` to read.
fn adopt(key: &EscrowKey) -> Result<Escrow, StepError> {
    if let EscrowKey::File(path) = key {
        if let Err(e) = std::fs::File::open(path.as_path()) {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                return Ok(Escrow::Adopt(path.as_str().to_string()));
            }
        }
    }
    match crate::crypto::keys::read_or_parse_public_key(key.as_str()) {
        Ok(key) => Ok(Escrow::Adopt(key)),
        Err(e) => Err(StepError::refused(KeysRefusal::EscrowKeyInvalid {
            why: e.to_string(),
        })),
    }
}

/// What there is to say of answers about the escrow key an archive already
/// has. A key given that is another one is refused.
fn escrow_key_there(cx: &Cx) -> Result<Vec<String>, StepError> {
    let mut notes = Vec::new();
    if cx.answers.mint_escrow {
        notes.push("--mint-escrow made none, since an archive has one for good".to_string());
    }
    let Some(key) = &cx.answers.escrow_public_key else {
        return Ok(notes);
    };
    let Some(archive) = &cx.state.archive else {
        return Ok(notes);
    };
    match (adopt(&key.value)?, &archive.escrow_public_key) {
        (Escrow::Adopt(given), Some(registered)) if !given.starts_with('/') => {
            if given != *registered {
                use crate::crypto::escrow_kit::fingerprint;
                return Err(StepError::refused(KeysRefusal::OtherEscrowKey {
                    registered: fingerprint(registered),
                    given: fingerprint(&given),
                    state: cx.answers.state.value.as_path().to_path_buf(),
                    volumes: archive.volumes,
                }));
            }
        }
        _ => notes.push(format!(
            "{} was not compared with it: it cannot be read from here",
            key.value.as_str()
        )),
    }
    Ok(notes)
}

/// What there is to say when a name was given and the operator has another.
fn operator_there(cx: &Cx, name: &str) -> Option<String> {
    let given = &cx.answers.operator;
    (given.chosen() && given.value.as_str() != name)
        .then(|| format!("not \"{}\": an operator keeps its name", given.value))
}

/// `notes` after what a line says.
fn noted(line: String, notes: impl IntoIterator<Item = String>) -> String {
    let notes: Vec<String> = notes.into_iter().collect();
    if notes.is_empty() {
        line
    } else {
        format!("{line} ({})", notes.join("; "))
    }
}

/// The question, as `tapectl setup` has it: Enter mints nothing, then adopts
/// nothing, and the run stops with nothing made.
fn ask_escrow(cx: &mut Cx) -> Result<Escrow, StepError> {
    cx.say(&format!("  {ABOUT_THE_ESCROW}"));
    if cx.confirm(MINT_QUESTION, false)? {
        return Ok(Escrow::Mint);
    }
    if cx.confirm(ADOPT_QUESTION, false)? {
        let flag = format!("{ESCROW_FLAG} KEY_OR_FILE");
        if let Some(key) = cx.ask_text(WHICH_KEY, None, &flag)? {
            return adopt(&EscrowKey::new(ESCROW_FLAG, &key)?);
        }
    }
    Err(StepError::Declined {
        what: format!(
            "no escrow identity was made or adopted. Run `{SETUP}` again when you have paper \
             ready, or with {ESCROW_FLAG} FILE; --no-escrow goes on without one"
        ),
    })
}

/// The operator's name: the one given for this run, else asked.
fn operator_name(cx: &mut Cx) -> Result<TenantName, StepError> {
    let name = cx.answers.operator.value.clone();
    if cx.answers.operator.chosen() {
        return Ok(name);
    }
    let typed = cx.ask_text(
        "The operator's name",
        Some(name.as_str()),
        "--operator NAME",
    )?;
    Ok(match typed {
        Some(typed) => TenantName::new("--operator", &typed)?,
        None => name,
    })
}

/// The operator's key to adopt, when a folder of keys was given. One that is
/// not there is refused; one that cannot be told of from here is `init`'s to
/// judge, as the service user, before it makes anything.
fn operator_key(cx: &Cx, name: &TenantName) -> Result<Option<ArgumentPath>, StepError> {
    let Some(dir) = &cx.answers.adopt_keys_from else {
        return Ok(None);
    };
    let file = format!("{}/{name}.key", dir.value.as_str().trim_end_matches('/'));
    let file = ArgumentPath::new("--adopt-keys-from", &file)?;
    match cx.host.stat(file.as_path()) {
        Ok(None) => Err(StepError::refused(KeysRefusal::OperatorKeyMissing { file })),
        Ok(Some(_)) | Err(HostError::CannotTell { .. }) => Ok(Some(file)),
        Err(e) => Err(e.into()),
    }
}

/// Run `args`, which make the archive's escrow identity as `escrow` says,
/// on the terminal: the mark before it and the word after it, when it mints
/// and there is someone to ask.
fn make(cx: &mut Cx, args: &[&str], escrow: &Escrow) -> Result<(), StepError> {
    let mints = *escrow == Escrow::Mint;
    let waits = mints && cx.mode == Mode::Ask;
    if waits {
        cx.service_ok(&MARK_SET)?;
    }
    let ran = cx.host.service_terminal(args);
    if !matches!(ran, Ok(0)) {
        let after = match mints {
            false => AfterFailure::NotMinting,
            // The identity is in the catalog before its secret is printed, so
            // a catalog without one says that no secret was shown.
            true if cx.read_state().is_ok() && !shown(cx) => AfterFailure::NothingMinted,
            true => AfterFailure::MayBeMinted,
        };
        if waits && after == AfterFailure::NothingMinted {
            cx.service_ok(&MARK_CLEAR)?;
        }
        return Err(match ran {
            Err(e) => e.into(),
            Ok(status) => StepError::refused(KeysRefusal::Failed {
                line: cx.host.service_line(args),
                status,
                escrow: after,
            }),
        });
    }
    if waits {
        // For the way out of a no, which depends on what the catalog has.
        cx.read_state()?;
        on_paper(cx, ON_PAPER)?;
    } else if mints {
        cx.say(
            "  The escrow secret is above, once: copy it onto paper now. --yes does not wait for \
             it, and no command shows it again.",
        );
        if !cx.host.stderr_is_terminal() {
            cx.say(&format!("  {SECRET_IN_A_FILE}"));
        }
    }
    Ok(())
}

/// Make the operator, its keys, the catalog and the escrow identity.
fn init(cx: &mut Cx) -> Result<(), StepError> {
    let operator = operator_name(cx)?;
    let key = operator_key(cx, &operator)?;
    let escrow = settle_escrow(cx)?;
    let mut args = vec!["init", "--operator", operator.as_str()];
    match &escrow {
        Escrow::Mint => {}
        Escrow::Adopt(key) => args.extend([ESCROW_FLAG, key]),
        Escrow::Without => args.push("--no-escrow"),
    }
    if let Some(key) = &key {
        args.extend(["--operator-key", key.as_str()]);
    }
    // What `init` refuses is refused here, with nothing made and no mark.
    let mut first = args.clone();
    first.push("--dry-run");
    let out = cx.host.service(&first)?;
    if !out.success() {
        let mut unreadable: Vec<String> = key.iter().map(|key| word(key.as_str())).collect();
        if let Escrow::Adopt(file) = &escrow {
            if file.starts_with('/') {
                unreadable.push(word(file));
            }
        }
        return Err(StepError::refused(KeysRefusal::InitRefused {
            line: cx.host.service_line(&first),
            status: out.status,
            unreadable,
        }));
    }
    if cx.state.escrow_not_confirmed && !(escrow == Escrow::Mint && cx.mode == Mode::Ask) {
        // `init` found no archive here, lost or not: the mark is a stopped
        // run's. (Minting with someone to ask sets it again.)
        cx.say(NOTHING_SHOWN);
        cx.service_ok(&MARK_CLEAR)?;
    }
    make(cx, &args, &escrow)?;
    cx.say(&format!("  the operator is \"{operator}\""));
    if escrow == Escrow::Without {
        cx.say(
            "  no escrow identity, as --no-escrow asks: if this archive's keys are lost, nothing \
             reads its tapes",
        );
    }
    Ok(())
}

fn word(text: &str) -> String {
    crate::unit::shell_word(text)
}

/// Give an archive that has an operator its escrow identity.
fn escrow_alone(cx: &mut Cx) -> Result<(), StepError> {
    let escrow = settle_escrow(cx)?;
    match &escrow {
        Escrow::Without => Ok(()),
        Escrow::Mint => make(cx, &["key", "generate", "--escrow"], &escrow),
        Escrow::Adopt(key) => make(cx, &["key", "import", "--escrow", key], &escrow),
    }
}

impl Step for Keys {
    fn name(&self) -> &'static str {
        NAME
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        if cx.service_side != ServiceSide::Ready {
            return Ok(StepState::Todo(vec![
                "make the operator's keys and the escrow identity, unless this host has them: \
                 that is not known until step 1 has run"
                    .to_string(),
            ]));
        }
        if marked(cx) {
            return Ok(StepState::Todo(vec![would_ask(cx).to_string()]));
        }
        let mut lines = Vec::new();
        match found(cx)? {
            Found::Operator {
                name,
                escrow_key: true,
            } => {
                let mut notes = escrow_key_there(cx)?;
                notes.extend(operator_there(cx, &name));
                return Ok(StepState::Done(noted(
                    format!("the operator \"{name}\" and an escrow key are there"),
                    notes,
                )));
            }
            Found::Operator { name, .. } if cx.answers.no_escrow => {
                return Ok(StepState::Done(noted(
                    format!(
                        "the operator \"{name}\" is there, and no escrow key, as --no-escrow asks"
                    ),
                    operator_there(cx, &name),
                )))
            }
            Found::Operator { name, .. } => lines.extend(
                operator_there(cx, &name)
                    .map(|note| noted(format!("keep the operator \"{name}\""), [note])),
            ),
            Found::Nothing => {
                let name = cx.answers.operator.value.clone();
                // A name still to be asked may be another, whose key is there.
                let settled = cx.answers.operator.chosen() || cx.mode != Mode::Ask;
                let key = if settled {
                    operator_key(cx, &name)?
                } else {
                    None
                };
                lines.push(match key {
                    Some(file) => format!(
                        "make the operator \"{name}\", with the key in {}",
                        file.as_str()
                    ),
                    None => format!("make the operator \"{name}\", with new keys"),
                });
            }
        }
        lines.push(
            match given(&cx.answers)? {
                Some(Escrow::Mint) => "make a new escrow identity and show its secret once",
                Some(Escrow::Adopt(_)) => "adopt the escrow public key given",
                Some(Escrow::Without) => "make no escrow identity, as --no-escrow asks",
                None => "ask whether to make a new escrow identity or adopt one",
            }
            .to_string(),
        );
        Ok(StepState::Todo(lines))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        if marked(cx) {
            ask_first(cx)?;
            // The rest of the step may be done already.
            if let StepState::Done(_) = self.state(cx)? {
                return Ok(());
            }
        }
        match found(cx)? {
            Found::Nothing => init(cx),
            Found::Operator { name, .. } => {
                if let Some(note) = operator_there(cx, &name) {
                    cx.say(&noted(format!("  the operator is \"{name}\""), [note]));
                }
                escrow_alone(cx)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::setup::system::answers::SystemFlags;
    use crate::setup::system::host::{Account, Call, FakeHost, FileStat, Output};
    use crate::setup::system::places::{SystemPlaces, SERVICE_USER};
    use crate::setup::system::state::{ArchiveState, CatalogFacts};
    use crate::setup::system::transcript::Transcript;
    use crate::setup::system::{run_these, Invocation, LOG_ARGS, STATE_ARGS};
    use crate::setup::Facts;
    use crate::startup::HomeSource;

    const STATE: &str = "tapectl setup-service state";
    const SET: &str = "tapectl setup-service escrow-mark set";
    const CLEAR: &str = "tapectl setup-service escrow-mark clear";
    const DRY: &str = "tapectl init --operator op --dry-run";
    const INIT: &str = "terminal: tapectl init --operator op";

    fn fresh() -> ArchiveState {
        ArchiveState {
            state_dir_exists: true,
            ..ArchiveState::default()
        }
    }

    fn made(escrow_key: bool) -> ArchiveState {
        ArchiveState {
            catalog: CatalogState::Current { schema: 1 },
            archive: Some(CatalogFacts {
                operator: Some("op".into()),
                escrow_key,
                ..CatalogFacts::default()
            }),
            ..fresh()
        }
    }

    fn with_mark(state: ArchiveState) -> ArchiveState {
        ArchiveState {
            escrow_not_confirmed: true,
            ..state
        }
    }

    fn with_volumes(mut state: ArchiveState, volumes: u64) -> ArchiveState {
        state.archive.as_mut().unwrap().volumes = volumes;
        state
    }

    /// Stands for the steps on either side: it notes that it was reached.
    struct Other(&'static str);

    impl Step for Other {
        fn name(&self) -> &'static str {
            self.0
        }
        fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
            cx.say(&format!("reached {}", self.0));
            Ok(StepState::Done(String::new()))
        }
        fn run(&self, _: &mut Cx) -> Result<(), StepError> {
            unreachable!("it is always done")
        }
    }

    struct World {
        host: FakeHost,
        transcript: Transcript,
        flags: SystemFlags,
        mode: Mode,
        input: String,
    }

    impl World {
        /// A host the package is installed on, whose archive is each of
        /// `states` in turn, the last repeating.
        fn new(states: &[ArchiveState]) -> World {
            World::with_dry_run(states, Output::ok(""))
        }

        /// The same, where `init --dry-run` answers `dry_run`.
        fn with_dry_run(states: &[ArchiveState], dry_run: Output) -> World {
            let transcript = Transcript::new();
            let mut host = FakeHost::new(SystemPlaces::host());
            host.set_transcript(transcript.clone());
            host.with_user(Account {
                name: SERVICE_USER.into(),
                uid: 990,
                gid: 990,
                home: "/var/lib/tapectl".into(),
                shell: "/usr/sbin/nologin".into(),
            });
            host.with_stat("/usr/bin/tapectl", FileStat::file(0, 0, 0o755));
            host.with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o2750));
            for state in states {
                host.script_service(&STATE_ARGS, Output::ok(state.to_json()));
            }
            host.script_service(&["init", "--operator", "op", "--dry-run"], dry_run);
            for args in [MARK_SET, MARK_CLEAR] {
                host.script_service(&args, Output::ok(""));
            }
            World {
                host,
                transcript,
                flags: SystemFlags::default(),
                mode: Mode::Ask,
                input: String::new(),
            }
        }

        fn mode(mut self, mode: Mode) -> World {
            self.mode = mode;
            self
        }

        fn typed(mut self, input: &str) -> World {
            self.input = input.into();
            self
        }

        fn run(&mut self) -> Result<(), SetupError> {
            run_these(
                &[
                    Box::new(Other("before")),
                    Box::new(Keys),
                    Box::new(Other("after")),
                ],
                &self.flags,
                Invocation {
                    arguments: &["setup".into(), "--system".into()],
                    cwd: Path::new("/home/op"),
                    home_source: &HomeSource::Default,
                    build: "2.6.0 (test)",
                    version: "2.6.0",
                },
                &SystemPlaces::host(),
                &Facts {
                    user: "op".into(),
                    euid: 1000,
                    user_home: "/home/op".into(),
                    groups: vec!["op".into()],
                    path_var: "".into(),
                    unit_dir: "/nonexistent".into(),
                    by_id_dir: "/nonexistent".into(),
                    tapectl_exe: "/usr/bin/tapectl".into(),
                    stdin_is_terminal: true,
                    linger: false,
                },
                self.mode,
                &mut self.host,
                &self.transcript,
                &mut self.input.as_bytes(),
            )
        }

        /// The step's own error of a run that stops at it.
        fn stop(&mut self) -> StepError {
            match self.run().unwrap_err() {
                SetupError::Step {
                    number: 2,
                    of: 3,
                    step: "keys",
                    source,
                } => source,
                other => panic!("{other:?}"),
            }
        }

        /// Every call but the log, in order; one on the terminal says so.
        fn calls(&self) -> Vec<String> {
            self.host
                .calls()
                .iter()
                .filter_map(|call| match call {
                    Call::Service { args } => Some(format!("tapectl {}", args.join(" "))),
                    Call::ServiceTerminal { args } => {
                        Some(format!("terminal: tapectl {}", args.join(" ")))
                    }
                    Call::ServiceInput { args, .. } if args == &LOG_ARGS => None,
                    other => panic!("{other:?}"),
                })
                .collect()
        }

        fn said(&self) -> String {
            self.transcript.text()
        }

        /// How far the run came.
        fn reached(&self) -> Vec<&'static str> {
            let said = self.said();
            let steps = ["before", "after"];
            steps
                .into_iter()
                .filter(|step| said.contains(&format!("reached {step}")))
                .collect()
        }
    }

    #[test]
    fn a_fresh_host_marks_before_it_mints_and_waits_for_the_word() {
        // The operator's name, yes to paper, a slip, then the word.
        let mut world =
            World::new(&[fresh(), with_mark(made(true)), made(true)]).typed("\ny\nyes\nwritten\n");
        world.run().unwrap();
        assert_eq!(
            world.calls(),
            [STATE, DRY, SET, INIT, STATE, CLEAR, STATE],
            "{}",
            world.said()
        );
        assert_eq!(world.reached(), ["before", "after"]);
        assert!(world.said().contains("clear-history"), "{}", world.said());
    }

    #[test]
    fn what_is_typed_at_the_word_is_never_kept() {
        let row = "QPZRY9X8GF2TVDW0";
        let mut world = World::new(&[fresh(), with_mark(made(true)), made(true)])
            .typed(&format!("\ny\n{row}\nwritten\n"));
        world.run().unwrap();
        assert!(!world.said().contains(row));
        // The control: another answer is kept, in the same record.
        assert!(world.said().contains("The operator's name: op"));

        // Nor when the run stops there.
        let mut world = World::new(&[fresh(), with_mark(made(true))])
            .typed(&format!("\ny\n{}", format!("{row}\n").repeat(5)));
        let error = world.stop();
        assert!(!format!("{error} {error:?}").contains(row));
        assert!(!world.said().contains(row));
    }

    #[test]
    fn a_finished_host_runs_nothing() {
        let mut world = World::new(&[made(true)]);
        world.run().unwrap();
        assert_eq!(world.calls(), [STATE]);
        assert!(world
            .said()
            .contains("already done: the operator \"op\" and an escrow key are there"));
    }

    #[test]
    fn enter_at_both_questions_makes_nothing_and_stops() {
        let mut world = World::new(&[fresh()]).typed("\n\n\n");
        let error = world.stop();
        let StepError::Declined { what } = &error else {
            panic!("{error:?}");
        };
        assert!(what.contains("--no-escrow"), "{what}");
        assert_eq!(world.calls(), [STATE]);
        assert_eq!(world.reached(), ["before"]);
        // Paper is spoken of before the question.
        let said = world.said();
        let (paper, asked) = (said.find("have paper"), said.find(MINT_QUESTION));
        assert!(paper.is_some() && paper < asked, "{said}");
    }

    #[test]
    fn an_adopted_key_is_typed_out_for_init_and_sets_no_mark() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::crypto::keys::generate_keypair().public_key;
        let file = dir.path().join("escrow.pub");
        std::fs::write(&file, format!("{key}\n")).unwrap();
        let dry = [
            "init",
            "--operator",
            "op",
            "--escrow-public-key",
            &key,
            "--dry-run",
        ];
        let expected = [
            STATE.to_string(),
            format!("tapectl {}", dry.join(" ")),
            format!("terminal: tapectl {}", dry[..5].join(" ")),
            STATE.to_string(),
        ];
        // Given on the command line, and typed at the question.
        for (flag, typed) in [
            (true, "\n".to_string()),
            (false, format!("\nn\ny\n{}\n", file.display())),
        ] {
            let mut world = World::new(&[fresh(), made(true)]).typed(&typed);
            world.host.script_service(&dry, Output::ok(""));
            if flag {
                world.flags.escrow_public_key = Some(file.display().to_string());
            }
            world.run().unwrap();
            assert_eq!(world.calls(), expected);
        }
    }

    #[test]
    fn a_bad_key_typed_at_the_question_makes_nothing() {
        let mut world = World::new(&[fresh()]).typed("\nn\ny\n/nonexistent/escrow.pub\n");
        assert!(matches!(
            world.stop().refusal(),
            Some(KeysRefusal::EscrowKeyInvalid { .. })
        ));
        assert_eq!(world.calls(), [STATE]);
    }

    #[test]
    fn yes_and_mint_escrow_waits_for_nothing_and_leaves_no_mark() {
        let mut world = World::new(&[fresh(), made(true)]).mode(Mode::Yes);
        world.flags.mint_escrow = true;
        world.run().unwrap();
        assert_eq!(world.calls(), [STATE, DRY, INIT, STATE]);
        assert!(world.said().contains("--yes does not wait"));
    }

    /// `tapectl setup --system 2>&1 | tee setup.txt`: stdin is a terminal, so
    /// the questions work, and the secret would be in the file.
    #[test]
    fn nothing_is_minted_into_a_file_or_a_pipe() {
        for (state, typed) in [(fresh(), "\ny\n"), (made(false), "y\n")] {
            for flag in [false, true] {
                let mut world = World::new(std::slice::from_ref(&state)).typed(typed);
                world.flags.mint_escrow = flag;
                world.host.redirect_stderr();
                assert!(matches!(
                    world.stop().refusal(),
                    Some(EscrowRefusal::NotOnATerminal { .. })
                ));
                assert_eq!(world.calls(), [STATE], "no mark, and nothing made");
            }
        }

        // Where no secret is shown it does not matter.
        let mut world = World::new(&[fresh(), made(false)]).typed("\n");
        world.flags.no_escrow = true;
        world.host.redirect_stderr();
        let dry = ["init", "--operator", "op", "--no-escrow", "--dry-run"];
        world.host.script_service(&dry, Output::ok(""));
        world.run().unwrap();

        // --yes --mint-escrow goes on as it always did, and says where the
        // secret went. On a terminal it does not say so.
        for redirected in [true, false] {
            let mut world = World::new(&[fresh(), made(true)]).mode(Mode::Yes);
            world.flags.mint_escrow = true;
            if redirected {
                world.host.redirect_stderr();
            }
            world.run().unwrap();
            assert_eq!(world.calls(), [STATE, DRY, INIT, STATE]);
            assert_eq!(world.said().contains(SECRET_IN_A_FILE), redirected);
        }
    }

    #[test]
    fn no_escrow_is_said_and_is_done_the_next_time() {
        let mut world = World::new(&[fresh(), made(false)]).mode(Mode::Yes);
        world.flags.no_escrow = true;
        let dry = ["init", "--operator", "op", "--no-escrow", "--dry-run"];
        world.host.script_service(&dry, Output::ok(""));
        world.run().unwrap();
        assert_eq!(
            world.calls(),
            [
                STATE.to_string(),
                format!("tapectl {}", dry.join(" ")),
                format!("{INIT} --no-escrow"),
                STATE.to_string()
            ]
        );
        assert!(world.said().contains("nothing reads its tapes"));

        let mut world = World::new(&[made(false)]).mode(Mode::Yes);
        world.flags.no_escrow = true;
        world.run().unwrap();
        assert_eq!(world.calls(), [STATE]);
    }

    #[test]
    fn yes_with_no_word_on_the_escrow_is_refused_before_the_first_step() {
        for archive in [fresh(), made(false)] {
            let mut world = World::new(&[archive]).mode(Mode::Yes);
            assert!(matches!(
                world.stop().refusal(),
                Some(KeysRefusal::NoEscrowAnswer { not_known: None })
            ));
            assert_eq!(world.calls(), [STATE]);
            assert!(world.reached().is_empty());
        }
        // No one could be asked what the host has.
        let mut world = World::new(&[]).mode(Mode::Yes);
        world.host.remove(Path::new("/etc/tapectl"));
        let error = world.stop();
        assert!(matches!(
            error.refusal(),
            Some(KeysRefusal::NoEscrowAnswer {
                not_known: Some(ServiceSide::NoConfigFolder)
            })
        ));
        assert!(error.to_string().contains("not known yet"), "{error}");
        assert!(world.calls().is_empty() && world.reached().is_empty());
        // A run that ends before this step needs none, and neither does an
        // archive that has its key.
        let mut world = World::new(&[fresh()]).mode(Mode::Yes);
        world.flags.through = Some("before".into());
        world.run().unwrap();
        World::new(&[made(true)]).mode(Mode::Yes).run().unwrap();
    }

    #[test]
    fn a_mark_is_asked_about_before_anything_else() {
        let mut world = World::new(&[with_mark(made(true)), made(true)]).typed("written\n");
        world.run().unwrap();
        assert_eq!(world.calls(), [STATE, CLEAR, STATE]);
        let said = world.said();
        assert!(
            said.find(SHOWN_EARLIER).unwrap() < said.find("reached before").unwrap(),
            "{said}"
        );
        // A closed stdin (a second crash) leaves the mark.
        let mut world = World::new(&[with_mark(made(true))]);
        assert!(matches!(world.stop(), StepError::Question(_)));
        assert_eq!(world.calls(), [STATE]);
        assert!(world.reached().is_empty());
    }

    #[test]
    fn five_wrong_words_stop_with_the_mark_and_a_way_on_by_the_volumes() {
        let refusal = |state: ArchiveState| {
            let mut world = World::new(&[with_mark(state)]).typed("\nno\ny\nwrote\nn\nwritten\n");
            let error = world.stop();
            assert_eq!(world.calls(), [STATE], "the mark stays");
            assert!(world.reached().is_empty());
            let Some(EscrowRefusal::NotOnPaper(archive)) = error.refusal() else {
                panic!("{error:?}");
            };
            (archive.volumes, error.to_string())
        };
        let aside = "`sudo -u tapectl sh -c 'cd \"$1\" && mkdir -m 0700 \"$2\" && mv tapectl.db* \
                     keys escrow-not-confirmed \"$2\"' sh /var/lib/tapectl set-aside-";
        let (volumes, text) = refusal(made(true));
        assert_eq!(volumes, Some(0));
        assert!(text.contains("no tape is lost"), "{text}");
        assert!(text.contains(aside), "{text}");
        assert!(!text.contains("rm "), "{text}");

        let (volumes, text) = refusal(with_volumes(made(true), 3));
        assert_eq!(volumes, Some(3));
        assert!(text.contains("records 3 volumes"), "{text}");
        assert!(text.contains("/var/lib/tapectl/keys"), "{text}");
        assert!(text.contains("--include-keys"), "{text}");
        assert!(text.contains(aside), "{text}");

        // A catalog no one can read may record volumes.
        let unreadable = ArchiveState {
            catalog: CatalogState::Unreadable { why: "torn".into() },
            ..fresh()
        };
        let (volumes, text) = refusal(unreadable);
        assert_eq!(volumes, None);
        assert!(text.contains("may record volumes"), "{text}");
    }

    #[test]
    fn yes_cannot_answer_for_the_paper() {
        let mut world = World::new(&[with_mark(made(true))]).mode(Mode::Yes);
        world.flags.mint_escrow = true;
        assert!(matches!(
            world.stop().refusal(),
            Some(EscrowRefusal::CannotAsk(_))
        ));
        assert_eq!(world.calls(), [STATE]);
        assert!(world.reached().is_empty());
    }

    #[test]
    fn a_mark_with_no_escrow_key_is_taken_away_and_the_step_goes_on() {
        let mut world = World::new(&[
            with_mark(made(false)),
            made(false),
            with_mark(made(true)),
            made(true),
        ])
        .typed("y\nwritten\n");
        world.run().unwrap();
        assert_eq!(
            world.calls(),
            [
                STATE,
                CLEAR,
                STATE,
                SET,
                "terminal: tapectl key generate --escrow",
                STATE,
                CLEAR,
                STATE
            ]
        );
        assert!(world.said().contains(NOTHING_SHOWN));
    }

    /// A mark beside no catalog: a run that stopped before `init`, or a lost
    /// catalog whose secret may be on no paper. `init --dry-run` tells.
    #[test]
    fn a_mark_beside_no_catalog_stays_until_init_finds_nothing_lost() {
        let mut world =
            World::with_dry_run(&[with_mark(fresh())], Output::exited(2, "")).typed("\ny\n");
        assert!(matches!(
            world.stop().refusal(),
            Some(KeysRefusal::InitRefused { .. })
        ));
        assert_eq!(world.calls(), [STATE, DRY]);
        assert!(!world.said().contains(NOTHING_SHOWN));

        let states = [with_mark(fresh()), with_mark(made(true)), made(true)];
        let mut world = World::new(&states).typed("\ny\nwritten\n");
        world.run().unwrap();
        assert_eq!(world.calls(), [STATE, DRY, SET, INIT, STATE, CLEAR, STATE]);

        let mut world = World::new(&[with_mark(fresh()), made(true)]).mode(Mode::Yes);
        world.flags.mint_escrow = true;
        world.run().unwrap();
        assert_eq!(world.calls(), [STATE, DRY, CLEAR, INIT, STATE]);
        assert!(world.said().contains(NOTHING_SHOWN));
    }

    #[test]
    fn the_operators_key_is_looked_for_under_the_name_that_is_typed() {
        let mut world = World::new(&[fresh(), made(true)]).typed("archivist\n");
        world.flags.adopt_keys_from = Some("/srv/keys".into());
        world.flags.no_escrow = true;
        world.host.with_file("/srv/keys/archivist.key", "");
        let dry = [
            "init",
            "--operator",
            "archivist",
            "--no-escrow",
            "--operator-key",
            "/srv/keys/archivist.key",
            "--dry-run",
        ];
        world.host.script_service(&dry, Output::ok(""));
        world.run().unwrap();
        assert_eq!(world.calls()[1], format!("tapectl {}", dry.join(" ")));
    }

    #[test]
    fn the_step_alone_asks_about_a_mark_too() {
        // As the finish of an upgrade runs it: no driver before it.
        let transcript = Transcript::new();
        let mut world = World::new(&[made(true)]);
        let facts = Facts {
            user: "op".into(),
            euid: 1000,
            user_home: "/home/op".into(),
            groups: vec![],
            path_var: "".into(),
            unit_dir: "/nonexistent".into(),
            by_id_dir: "/nonexistent".into(),
            tapectl_exe: "/usr/bin/tapectl".into(),
            stdin_is_terminal: true,
            linger: false,
        };
        let places = SystemPlaces::host();
        let mut input = "written\n".as_bytes();
        let answers = Resolved::resolve(
            &SystemFlags::default(),
            None,
            &crate::setup::system::answers::OnHost::read(&made(true), None),
            &places,
            "op",
        )
        .unwrap();
        let mut cx = Cx {
            mode: Mode::Ask,
            answers,
            host: &mut world.host,
            ask: crate::setup::Ask {
                mode: Mode::Ask,
                input: &mut input,
            },
            places,
            facts: &facts,
            state: with_mark(made(true)),
            service_side: ServiceSide::Ready,
            transcript,
            version: "2.6.0".into(),
        };
        assert!(matches!(Keys.state(&mut cx), Ok(StepState::Todo(_))));
        Keys.run(&mut cx).unwrap();
        assert_eq!(world.calls(), [CLEAR, STATE]);
    }

    #[test]
    fn an_init_that_would_refuse_is_not_run_and_leaves_no_mark() {
        let mut world = World::with_dry_run(&[fresh()], Output::exited(2, "")).typed("\ny\n");
        assert!(matches!(
            world.stop().refusal(),
            Some(KeysRefusal::InitRefused { status: 2, .. })
        ));
        assert_eq!(world.calls(), [STATE, DRY]);
    }

    #[test]
    fn an_init_that_fails_keeps_the_mark_only_when_a_secret_may_have_been_shown() {
        for (after, minted, clears) in [
            (with_mark(made(false)), AfterFailure::NothingMinted, true),
            (with_mark(fresh()), AfterFailure::NothingMinted, true),
            (with_mark(made(true)), AfterFailure::MayBeMinted, false),
        ] {
            let mut world = World::new(&[fresh(), after]).typed("\ny\n");
            world
                .host
                .script_service_terminal(&["init", "--operator", "op"], 2);
            let error = world.stop();
            let Some(KeysRefusal::Failed {
                status: 2, escrow, ..
            }) = error.refusal()
            else {
                panic!("{error:?}");
            };
            assert_eq!(*escrow, minted);
            let mut expected = vec![STATE, DRY, SET, INIT, STATE];
            if clears {
                expected.push(CLEAR);
            }
            assert_eq!(world.calls(), expected);
        }
    }

    /// What was given and is not what the archive has is never passed over.
    #[test]
    fn an_answer_the_archive_does_not_agree_with_is_named() {
        let [ours, other] = [(); 2].map(|()| crate::crypto::keys::generate_keypair().public_key);
        let with_key = |volumes| {
            let mut state = with_volumes(made(true), volumes);
            state.archive.as_mut().unwrap().escrow_public_key = Some(ours.clone());
            state
        };
        for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
            for volumes in [0, 2] {
                let mut world = World::new(&[with_key(volumes)]).mode(mode);
                world.flags.escrow_public_key = Some(other.clone());
                let error = world.stop();
                let Some(KeysRefusal::OtherEscrowKey {
                    registered, given, ..
                }) = error.refusal()
                else {
                    panic!("{error:?}");
                };
                use crate::crypto::escrow_kit::fingerprint;
                assert_eq!(*registered, fingerprint(&ours));
                assert_eq!(*given, fingerprint(&other));
                let text = error.to_string();
                assert!(text.contains(registered) && text.contains(given), "{text}");
                assert!(text.contains("set-aside-"), "{text}");
                assert_eq!(text.contains("records 2 volumes"), volumes == 2, "{text}");
                assert_eq!(world.calls(), [STATE]);
                assert_eq!(world.reached(), ["before"]);
            }
        }

        let done = |state: ArchiveState, set: &dyn Fn(&mut SystemFlags)| {
            let mut world = World::new(&[state]).mode(Mode::Yes);
            set(&mut world.flags);
            world.run().unwrap();
            assert_eq!(world.calls(), [STATE]);
            world.said()
        };
        // The same key is the same answer.
        let said = done(with_key(0), &|flags| {
            flags.escrow_public_key = Some(ours.clone())
        });
        assert!(said.contains("an escrow key are there\n"), "{said}");
        let said = done(with_key(0), &|flags| flags.mint_escrow = true);
        assert!(said.contains("--mint-escrow made none"), "{said}");
        // A program that does not say which key it is.
        let said = done(made(true), &|flags| {
            flags.escrow_public_key = Some(ours.clone())
        });
        assert!(said.contains("was not compared"), "{said}");
        for (state, no_escrow) in [(with_key(0), false), (made(false), true)] {
            let said = done(state, &|flags| {
                flags.operator = Some("archivist".into());
                flags.no_escrow = no_escrow;
            });
            assert!(said.contains("not \"archivist\""), "{said}");
        }
        let mut world =
            World::new(&[made(false), with_mark(made(true)), made(true)]).typed("y\nwritten\n");
        world.flags.operator = Some("archivist".into());
        world.run().unwrap();
        assert!(world.said().contains("not \"archivist\""));
    }

    #[test]
    fn an_archive_without_an_escrow_key_gets_one_alone() {
        let mut world =
            World::new(&[made(false), with_mark(made(true)), made(true)]).typed("y\nwritten\n");
        world.run().unwrap();
        assert_eq!(
            world.calls(),
            [
                STATE,
                SET,
                "terminal: tapectl key generate --escrow",
                STATE,
                CLEAR,
                STATE
            ]
        );

        let key = crate::crypto::keys::generate_keypair().public_key;
        let mut world = World::new(&[made(false), made(true)]).mode(Mode::Yes);
        world.flags.escrow_public_key = Some(key.clone());
        world.run().unwrap();
        assert_eq!(
            world.calls(),
            [
                STATE.to_string(),
                format!("terminal: tapectl key import --escrow {key}"),
                STATE.to_string()
            ]
        );
    }

    #[test]
    fn the_operators_key_is_adopted_by_its_path_alone() {
        let mut world = World::new(&[fresh(), made(true)]).mode(Mode::Yes);
        world.flags.mint_escrow = true;
        world.flags.adopt_keys_from = Some("/root-only/keys/".into());
        world.host.close_dir("/root-only");
        let dry = [
            "init",
            "--operator",
            "op",
            "--operator-key",
            "/root-only/keys/op.key",
            "--dry-run",
        ];
        world.host.script_service(&dry, Output::ok(""));
        world.run().unwrap();
        assert_eq!(
            world.calls(),
            [
                STATE.to_string(),
                format!("tapectl {}", dry.join(" ")),
                format!("terminal: tapectl {}", dry[..5].join(" ")),
                STATE.to_string()
            ]
        );

        // One the service user cannot read: refused, naming what opens it.
        let mut world = World::new(&[fresh()]).mode(Mode::Yes);
        world.flags.mint_escrow = true;
        world.flags.adopt_keys_from = Some("/root-only/keys".into());
        world.host.close_dir("/root-only");
        world.host.script_service(&dry, Output::exited(2, ""));
        let error = world.stop();
        assert!(matches!(
            error.refusal(),
            Some(KeysRefusal::InitRefused { status: 2, .. })
        ));
        assert!(error
            .to_string()
            .contains("`sudo setfacl -m u:tapectl:r /root-only/keys/op.key`"));
        assert_eq!(world.calls().len(), 2);
    }

    #[test]
    fn a_missing_operator_key_never_becomes_a_new_one() {
        for mode in [Mode::Yes, Mode::Ask, Mode::DryRun] {
            let mut world = World::new(&[fresh()]).mode(mode).typed("\n");
            world.flags.mint_escrow = true;
            world.flags.adopt_keys_from = Some("/srv/keys".into());
            let error = world.stop();
            let Some(KeysRefusal::OperatorKeyMissing { file }) = error.refusal() else {
                panic!("{error:?}");
            };
            assert_eq!(file.as_str(), "/srv/keys/op.key");
            assert_eq!(world.calls(), [STATE]);
        }
    }

    #[test]
    fn a_catalog_that_cannot_be_used_is_refused() {
        let mut half = made(false);
        half.archive.as_mut().unwrap().operator = None;
        let mut world = World::new(&[half]);
        let error = world.stop();
        let Some(KeysRefusal::HalfMade { aside, .. }) = error.refusal() else {
            panic!("{error:?}");
        };
        // No mark, so the command does not name one.
        assert!(aside.contains("mv tapectl.db* keys \"$2\""), "{aside}");
        assert_eq!(world.calls(), [STATE]);

        for catalog in [
            CatalogState::Unreadable { why: "torn".into() },
            CatalogState::Newer {
                schema: 9,
                latest: 1,
            },
        ] {
            let mut world = World::new(&[ArchiveState { catalog, ..fresh() }]);
            assert!(matches!(
                world.stop().refusal(),
                Some(KeysRefusal::CatalogOutOfReach { .. })
            ));
            assert_eq!(world.calls(), [STATE]);
        }
    }

    /// `--yes` with no word on the escrow: what is wrong with the archive is
    /// said, not that a word is missing, and before the first step.
    #[test]
    fn yes_names_what_is_wrong_with_the_archive_first() {
        let refusal = |state: ArchiveState| {
            let mut world = World::new(&[state]).mode(Mode::Yes);
            let error = world.stop();
            assert_eq!(world.calls(), [STATE]);
            assert!(world.reached().is_empty());
            error
        };
        for catalog in [
            CatalogState::Unreadable { why: "torn".into() },
            CatalogState::Newer {
                schema: 9,
                latest: 1,
            },
        ] {
            let error = refusal(ArchiveState { catalog, ..fresh() });
            assert!(
                matches!(error.refusal(), Some(KeysRefusal::CatalogOutOfReach { .. })),
                "{error:?}"
            );
        }
        let error = refusal(ArchiveState {
            keys_without_catalog: true,
            ..fresh()
        });
        assert!(matches!(
            error.refusal(),
            Some(KeysRefusal::CatalogLost { .. })
        ));
        let mut half = made(false);
        half.archive.as_mut().unwrap().operator = None;
        assert!(matches!(
            refusal(half).refusal(),
            Some(KeysRefusal::HalfMade { .. })
        ));
    }

    /// Before a question is asked, and with the mark, if there is one, left.
    #[test]
    fn a_lost_catalog_is_refused_before_anything_is_asked() {
        let lost = ArchiveState {
            keys_without_catalog: true,
            ..fresh()
        };
        for state in [lost.clone(), with_mark(lost)] {
            for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
                let mut world = World::new(std::slice::from_ref(&state))
                    .mode(mode)
                    .typed("\ny\n");
                world.flags.mint_escrow = mode == Mode::Yes;
                let error = world.stop();
                assert!(
                    matches!(error.refusal(), Some(KeysRefusal::CatalogLost { .. })),
                    "{error:?}"
                );
                let text = error.to_string();
                assert!(text.contains("tapectl-op db import BACKUP"), "{text}");
                assert!(text.contains("move /var/lib/tapectl/keys out"), "{text}");
                assert_eq!(world.calls(), [STATE]);
                let said = world.said();
                assert!(!said.contains("The operator's name"), "{said}");
                assert!(!said.contains("would: make"), "{said}");
            }
        }
    }

    #[test]
    fn a_dry_run_says_it_and_changes_nothing() {
        let said = |state: ArchiveState, set: fn(&mut SystemFlags)| {
            let mut world = World::new(&[state]).mode(Mode::DryRun);
            set(&mut world.flags);
            world.run().unwrap();
            assert_eq!(world.calls(), [STATE]);
            world.said()
        };
        let text = said(fresh(), |_| {});
        assert!(
            text.contains("would: make the operator \"op\", with new keys"),
            "{text}"
        );
        assert!(text.contains("would: ask whether to make"), "{text}");
        let text = said(fresh(), |flags| flags.mint_escrow = true);
        assert!(text.contains("would: make a new escrow identity"), "{text}");
        let text = said(with_mark(made(true)), |_| {});
        assert!(
            text.contains("before the first step, would: ask whether the escrow secret"),
            "{text}"
        );
        said(made(true), |_| {});

        // The service user cannot be asked yet: not known, never "none".
        let mut world = World::new(&[]).mode(Mode::DryRun);
        world.host.remove(Path::new("/etc/tapectl"));
        world.run().unwrap();
        assert!(world.calls().is_empty());
        assert!(
            world.said().contains("not known until step 1 has run"),
            "{}",
            world.said()
        );
    }
}
