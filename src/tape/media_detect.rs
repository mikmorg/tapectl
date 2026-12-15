//! Medium generation detection (ADR-0010): what generation the loaded
//! cartridge actually is, independent of what a drive's configured
//! `generation` says it natively writes.
//!
//! Detection order, per the ADR: MAM *medium* density code, then MAM
//! *format* density code, then the `st` driver's density register
//! (`MTIOCGET`). Every step is best-effort — a MAM read failure (a common,
//! expected case: `sg_read_attr` needs a real sg node) is logged at `warn`
//! and treated as "this source gave nothing", never as a hard failure of
//! detection as a whole. `detect` never returns an `Err`; a caller that
//! cannot determine a generation this way falls back to a declaration
//! (`--generation`, a bound cartridge row, or the drive's own `generation`) —
//! that fallback is `volume_init`'s job, not this module's.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;

use tracing::warn;

use crate::config::{Config, LtoBackendConfig};
use crate::error::{Result, TapectlError};
use crate::media::{CapacitySource, Generation};
use crate::tape::ioctl;
use crate::tape::mam::{self, MamCapture, MamInfo};

/// Which source (if any) produced [`Detected::generation`].
///
/// Named `None` to mirror the ADR's own vocabulary for "no source
/// detected anything" — never glob-import this enum (`use DetectSource::*`)
/// or that variant shadows `Option::None`; every call site in this crate
/// spells it out as `DetectSource::None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectSource {
    MamMedium,
    MamFormat,
    Driver,
    None,
}

/// The outcome of [`detect`].
#[derive(Debug, Clone)]
pub struct Detected {
    /// The recognised generation, if any source produced a code
    /// [`Generation::from_density_code`] understands.
    pub generation: Option<Generation>,
    /// The raw density code byte that produced `generation` (or that was
    /// read but not recognised, if `generation` is `None`).
    pub code: Option<u8>,
    pub source: DetectSource,
    /// The full MAM read (best-effort), for callers that also want the
    /// serial number, capacity, manufacturer, etc.
    pub mam: MamInfo,
    /// The MAM read verbatim, for the caller to journal (issue #297). A
    /// sibling of `mam`, never folded into it: this module has no database,
    /// so the caller — which does — writes the row. A failed read is a
    /// capture too (`ok() == false`).
    pub capture: MamCapture,
}

/// Detect the loaded medium's generation.
///
/// `device_sg` is queried first (MAM, two fields in priority order);
/// `device_tape` is queried only if neither MAM field yielded a recognised
/// generation.
pub fn detect(device_tape: &str, device_sg: &str) -> Detected {
    let read = mam::read_mam(device_sg);
    if let Some(e) = &read.error {
        warn!(sg_device = %device_sg, err = %e, "MAM read failed during media detection (continuing)");
    }
    let mam = read.info;
    let mut capture = read.capture;
    capture.device_tape = Some(device_tape.to_string());

    if let Some(code) = mam.medium_density_code {
        if let Some(generation) = Generation::from_density_code(code) {
            return Detected {
                generation: Some(generation),
                code: Some(code),
                source: DetectSource::MamMedium,
                mam,
                capture,
            };
        }
    }

    if let Some(code) = mam.format_density_code {
        if let Some(generation) = Generation::from_density_code(code) {
            return Detected {
                generation: Some(generation),
                code: Some(code),
                source: DetectSource::MamFormat,
                mam,
                capture,
            };
        }
    }

    match ioctl::density_code(device_tape) {
        Ok(Some(code)) => {
            let generation = Generation::from_density_code(code);
            let source = if generation.is_some() {
                DetectSource::Driver
            } else {
                DetectSource::None
            };
            Detected {
                generation,
                code: Some(code),
                source,
                mam,
                capture,
            }
        }
        Ok(None) => Detected {
            generation: None,
            code: None,
            source: DetectSource::None,
            mam,
            capture,
        },
        Err(e) => {
            warn!(device_tape = %device_tape, err = %e, "driver density read failed during media detection (continuing)");
            Detected {
                generation: None,
                code: None,
                source: DetectSource::None,
                mam,
                capture,
            }
        }
    }
}

/// Cheap, NON-BLOCKING pre-check for "is any medium loaded at all", run by a
/// caller BEFORE [`detect`] (issue #152).
///
/// `detect`'s driver-density fallback ([`ioctl::density_code`]) opens the
/// tape node with a plain blocking `open()`. On a drive with no cartridge
/// loaded, the `st` driver's `open()` blocks until its own no-medium timeout
/// expires — observed as a ~2m05s stall between the MAM failure and the
/// driver-density failure on an empty mhvtl drive. That is not a correctness
/// bug (the code falls back to a declared generation and the write later
/// fails safely), but a bare drive is an ordinary operator slip and should be
/// reported in under a second, not after a multi-minute silent hang.
///
/// This does NOT open the tape node the way `ioctl::density_code` or
/// `ioctl::TapeDevice` do. It opens with `O_NONBLOCK` — which is the entire
/// point: per the kernel's own `Documentation/scsi/st.txt`, "If the open
/// option O_NONBLOCK is used, open succeeds even if the drive is not ready.
/// If O_NONBLOCK is not used, the driver waits for the drive to become
/// ready... If this does not happen in ST_BLOCK_SECONDS seconds, open fails
/// with the errno value EIO" — that wait loop (`st_open` -> `test_ready`,
/// gated on exactly `(filp->f_flags & O_NONBLOCK) == 0`) is the 2-minute
/// stall this issue is about, and `O_NONBLOCK` is documented to skip it
/// outright, not merely shorten it. `MTIOCGET`'s `mt_gstat` register is then
/// read for the `GMT_DR_OPEN` bit, which both the kernel doc and `man 4 st`
/// on this box define as "the drive does not have a tape in place" — exactly
/// the bit `mt status` reports as `DR_OPEN`, and exactly what
/// `scripts/first-run.sh` already greps `mt status` output for before its own
/// write step. This is an in-process version of the same check, not a new
/// idea, and the ENOMEDIUM this issue's own report captured (the driver-
/// density failure logged 2m05s after the MAM one) is itself evidence that
/// mhvtl already drives the driver into exactly this state — it is the
/// slow-path proof that the fast path below is asking the right question.
///
/// Residual: this only ever answers `true` for `GMT_DR_OPEN` specifically —
/// "no tape in place". A drive stuck `NOT READY` for a different reason (no
/// medium-absent sense code, e.g. still spinning up, or a genuine hardware
/// fault) reports neither `DR_OPEN` nor `ONLINE`, this returns `false`, and
/// `detect`'s blocking open still waits out its own `ST_BLOCK_SECONDS` for
/// that case — a legitimate "still becoming ready" wait this fix does not
/// touch, deliberately: distinguishing "briefly busy" from "truly stuck" is
/// not this probe's job.
///
/// The `MTIOCGET` request number and `mtget` layout are duplicated here from
/// `tape::ioctl` (private there) rather than exposed from that module: this
/// probe's entire reason to exist is a DIFFERENT open mode than every
/// `tape::ioctl` caller uses, so sharing code would mean either splitting
/// `tape::ioctl`'s open from its ioctl calls (a real refactor, out of scope
/// for this fix) or making its blocking-open internals `pub` for a caller
/// that specifically must not use them. Duplicating ~10 lines of ioctl
/// plumbing seemed the smaller risk; see the issue #152 report for the
/// alternative considered.
///
/// Best-effort like every other source in this module: `detect` itself never
/// returns an `Err`, and neither does this. If the device can't even be
/// opened non-blockingly, or the ioctl fails outright (wrong path,
/// permissions, a driver that answers `MTIOCGET` oddly), that is a DIFFERENT
/// problem than "no medium" and is logged at `warn` and treated as
/// "couldn't tell" — returning `false` (proceed) so the caller falls through
/// to `detect`'s own slower-but-authoritative sources rather than refusing
/// for a reason that has nothing to do with a missing cartridge.
///
/// Returns `true` only when the drive *positively* reports `DR_OPEN` — no
/// cartridge loaded.
pub fn probe_no_medium(device_tape: &str) -> bool {
    match read_gstat_nonblocking(device_tape) {
        Some(gstat) => gstat_reports_no_medium(gstat),
        None => false,
    }
}

/// The one refusal every tape-touching command gives on an empty drive
/// (issue #355): [`probe_no_medium`], turned into
/// [`TapectlError::NoCartridgeLoaded`] — "no cartridge loaded in <device>".
///
/// Until #355 only `volume init` asked (issue #152). Every other command's
/// first contact with the drive was a blocking `open()` — `detect`'s density
/// fallback, or the store itself — which on an empty drive waits out the st
/// driver's `ST_BLOCK_SECONDS` (~2 minutes) and then fails with a bare
/// `tape I/O error` that never says the drive is simply empty.
///
/// Where it runs, so that nothing a command does precedes it:
/// - every READ path: as the first act of [`check_read_contact`], which
///   each takes before anything else touches the drive, through the one
///   opener `contact_runner::ReadCheck` (held by its
///   `only_the_read_check_opens_a_read_paths_drive`) — and
///   before that function's no-backend early return, so the DR machine with
///   keys and no `drive add` (ADR-0005) is covered too;
/// - every WRITE path (`volume init`, `volume write` and everything built on
///   it, `volume resume`): before its own `detect`, and before `volume
///   write`'s quiet-host question — an empty drive is refused for its own
///   reason, not asked about first.
///
/// A physical fact, not a risk judgement: no `--force` reaches it — there is
/// nothing for one to override.
pub fn ensure_medium_loaded(device_tape: &str) -> Result<()> {
    ensure_medium_loaded_with(device_tape, probe_no_medium)
}

/// [`ensure_medium_loaded`] with the probe injected — the same testing
/// discipline as `cli::consent::confirm_with`: the refusal can be proved with
/// no drive at all, because the only hardware fact in it is the probe's
/// answer.
pub fn ensure_medium_loaded_with(
    device_tape: &str,
    no_medium: impl FnOnce(&str) -> bool,
) -> Result<()> {
    if no_medium(device_tape) {
        return Err(TapectlError::NoCartridgeLoaded {
            device: device_tape.to_string(),
        });
    }
    Ok(())
}

/// `GMT_DR_OPEN(x)`, `<linux/mtio.h>`: `(x) & 0x00040000`, "door open (no
/// tape)". Split out from [`probe_no_medium`] purely so the bit-test logic is
/// callable with a literal `i64` in tests, with no device involved at all.
fn gstat_reports_no_medium(gstat: i64) -> bool {
    gstat & 0x0004_0000 != 0
}

// Duplicated from `tape::ioctl` (private there — see `probe_no_medium`'s doc
// comment for why). `MTIOCGET` from <linux/mtio.h>: `_IOR('m', 2, struct
// mtget)`.
use crate::tape::ioctl::{MtGet, MTIOCGET};

// Duplicated from `tape::ioctl` (private there): the `mtget` struct shape
// from <linux/mtio.h>. Only `mt_gstat` is read; the rest exist so the ioctl
// writes into a correctly-sized buffer.

/// Open `device_tape` with `O_NONBLOCK` and read `MTIOCGET`'s `mt_gstat`
/// register. `None` on any failure (open or ioctl) — logged at `warn` and
/// otherwise swallowed; see `probe_no_medium`'s doc comment for why a failure
/// here must never look like a positive "no medium" answer.
fn read_gstat_nonblocking(device_tape: &str) -> Option<i64> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(device_tape)
    {
        Ok(f) => f,
        Err(e) => {
            warn!(device_tape = %device_tape, err = %e, "non-blocking open failed during no-medium probe (continuing)");
            return None;
        }
    };
    let mut mtget = MtGet::default();
    let rc = unsafe { nix::libc::ioctl(file.as_raw_fd(), MTIOCGET, &mut mtget as *mut MtGet) };
    if rc != 0 {
        warn!(
            device_tape = %device_tape,
            err = %io::Error::last_os_error(),
            "MTIOCGET failed during no-medium probe (continuing)"
        );
        return None;
    }
    Some(mtget.mt_gstat)
}

/// Where [`resolve_media`]'s generation came from — detected off the medium,
/// or, when nothing could be read, which declaration stood in for it.
///
/// The caller prints this: ADR-0010 requires that a fallback SAY it is a
/// fallback ("assuming <gen> (from ...)"), because an assumed generation is
/// an assumed capacity, and an assumed capacity that is too large is exactly
/// the multi-hour wasted write issue #141 is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    /// Read off the medium itself, by the named detection source. The only
    /// non-fallback answer.
    Detected(DetectSource),
    /// `--generation` on the command line.
    Declared,
    /// The registered `media_type` of the cartridge whose serial matches the
    /// loaded medium (or which `--cartridge` named). Carries the barcode so
    /// the message can name it.
    CartridgeRow(String),
    /// Last resort: assume the medium is the drive's own native generation.
    /// This is the pre-ADR-0010 behaviour, now reached only when every other
    /// source is silent, and announced when it is.
    DriveGeneration,
}

impl MediaSource {
    /// Did this come off the medium, rather than from someone's word for it?
    pub fn is_detected(&self) -> bool {
        matches!(self, Self::Detected(_))
    }

    /// The parenthetical for the "assuming <gen> (from ...)" warning. Only
    /// meaningful for the fallback variants; `Detected` has nothing to
    /// apologise for and renders as "the medium itself".
    pub fn describe(&self) -> String {
        match self {
            Self::Detected(_) => "the medium itself".to_string(),
            Self::Declared => "--generation".to_string(),
            Self::CartridgeRow(barcode) => format!("cartridge {barcode}"),
            Self::DriveGeneration => "the drive's generation".to_string(),
        }
    }

    /// The stable spelling `--json` carries for this source (additive keys
    /// in `volume init --json`, issue #482). Never a rendering of
    /// [`MediaSource::describe`]: that is prose and may be reworded.
    pub fn key(&self) -> &'static str {
        match self {
            Self::Detected(DetectSource::MamMedium) => "mam_medium_density",
            Self::Detected(DetectSource::MamFormat) => "mam_format_density",
            Self::Detected(DetectSource::Driver) => "driver_density_register",
            // `resolve_media` wraps only a source that produced a recognised
            // code, so `DetectSource::None` cannot be inside `Detected`; the
            // arm exists so the match stays total, not because it is reached.
            Self::Detected(DetectSource::None) => "medium",
            Self::Declared => "generation_flag",
            Self::CartridgeRow(_) => "cartridge_row",
            Self::DriveGeneration => "drive_generation",
        }
    }
}

/// What `volume init` decided about the loaded medium, and what decided it
/// (issue #482): the generation, the capacity stored on the volume row, and
/// the one source behind each.
///
/// Built ONCE, at the one place `volume init` resolves both
/// ([`resolve_media`] and [`crate::media::resolve_capacity`]) and handed up
/// to the CLI, which prints [`MediumDecision::operator_line`] -- the same
/// values that go to the session log's `volume media resolved` line and onto
/// `volumes.media_type`/`volumes.capacity_bytes`. Nothing here re-derives a
/// decision: a second derivation is a second place that can disagree with the
/// row the operator is then told about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediumDecision {
    pub generation: Generation,
    /// What decided `generation`: a detection source, or the declaration
    /// that stood in when nothing could be read.
    pub generation_source: MediaSource,
    /// The density code detection read, recognised or not (`None` when no
    /// source answered). For a detected generation it is the code that
    /// decided it; for a fallback it is what the medium said instead, if
    /// anything.
    pub density_code: Option<u8>,
    /// `volumes.capacity_bytes`: decimal (ADR-0012), decided here once.
    pub capacity_bytes: u64,
    /// What decided `capacity_bytes`.
    pub capacity_source: CapacitySource,
}

impl MediumDecision {
    /// The one line `volume init` prints after `volume "<label>" initialized`:
    ///
    /// `medium: LTO-5, 1.50 TB (the cartridge chip's medium density code 0x58)`
    ///
    /// The parenthetical names what decided the GENERATION (the chip's
    /// medium density code, its format density code, the st driver's density
    /// register -- or, when none of them could say, the declaration that
    /// stood in, as an assumption). When the CAPACITY did not come from the
    /// generation table, a second clause names what did decide it (the
    /// cartridge row, the drive's `capacity_override`): an mhvtl LTO-8 that
    /// reads 2.4 GB is alarming until the line says a drive override
    /// declared it. Capacities are decimal (ADR-0012).
    pub fn operator_line(&self) -> String {
        let mut why = self.generation_phrase();
        if self.capacity_source != CapacitySource::GenerationTable {
            why.push_str(&format!(
                "; capacity from {}",
                self.capacity_source.describe()
            ));
        }
        format!(
            "medium: {}, {} ({why})",
            self.generation,
            crate::util::format_bytes_decimal(self.capacity_bytes as i64),
        )
    }

    fn generation_phrase(&self) -> String {
        let code = |c: Option<u8>| c.map(|c| format!(" 0x{c:02x}")).unwrap_or_default();
        match &self.generation_source {
            MediaSource::Detected(DetectSource::MamMedium) => {
                format!(
                    "the cartridge chip's medium density code{}",
                    code(self.density_code)
                )
            }
            MediaSource::Detected(DetectSource::MamFormat) => {
                format!(
                    "the cartridge chip's format density code{}",
                    code(self.density_code)
                )
            }
            MediaSource::Detected(DetectSource::Driver) => {
                format!(
                    "the st driver's density register{}",
                    code(self.density_code)
                )
            }
            MediaSource::Detected(DetectSource::None) => "the medium itself".to_string(),
            fallback => {
                let read = match self.density_code {
                    Some(c) => format!(
                        "the medium reported density code 0x{c:02x}, which is not an LTO generation"
                    ),
                    None => "no density code was read from the medium".to_string(),
                };
                let stood_in = match fallback {
                    MediaSource::Declared => "--generation".to_string(),
                    MediaSource::CartridgeRow(barcode) => {
                        format!("the generation registered for cartridge {barcode}")
                    }
                    _ => "the drive's generation".to_string(),
                };
                format!("not detected: {read}; assumed from {stood_in}")
            }
        }
    }

    /// The same facts for `--json` (a `medium` object in `volume init` and
    /// `volume write --init`): raw values, not prose. `media_type` and
    /// `capacity_bytes` are the keys `volume info --json` already uses for
    /// the stored columns; the two sources are the stable [`MediaSource::key`]
    /// and [`CapacitySource::key`] spellings; `density_code` is the byte as a
    /// number (`null` when no source answered).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "media_type": self.generation.as_str(),
            "capacity_bytes": self.capacity_bytes,
            "generation_source": self.generation_source.key(),
            "density_code": self.density_code,
            "capacity_source": self.capacity_source.key(),
        })
    }
}

/// Decide the loaded medium's generation (ADR-0010, decision 2), purely.
///
/// Detection wins outright. The medium's own density code is a fact about
/// the physical tape; `--generation` and a registered `media_type` are claims
/// about it, and a claim that contradicts the fact is an ERROR rather than a
/// hint — either the wrong tape is loaded or the claim is wrong, and tapectl
/// cannot tell which. Only when no source read a recognised density code
/// does a declaration stand in, in the order `--generation` → the matched
/// cartridge row → the drive's own generation.
///
/// Arguments:
/// - `det` — what [`detect`] found (`det.code` is only used to make the
///   contradiction message specific).
/// - `declared` — a parsed `--generation`.
/// - `row` — the matched cartridge's `(generation, barcode)`, if a row was
///   matched by serial or named by `--cartridge`.
/// - `drive_gen` — the drive's configured native generation.
///
/// Deliberately does NOT apply the `can_write` compatibility rule: that is a
/// separate question about the DRIVE (and a refusal `--force` cannot bypass),
/// not about what the medium is. The caller asks it next.
pub fn resolve_media(
    det: &Detected,
    declared: Option<Generation>,
    row: Option<(Generation, &str)>,
    drive_gen: Generation,
) -> Result<(Generation, MediaSource)> {
    // 1. A declaration may not contradict the medium's own density code.
    if let (Some(detected), Some(d)) = (det.generation, declared) {
        if d != detected {
            return Err(TapectlError::Other(format!(
                "loaded medium is {detected} ({}), --generation says {d}. \
                 The medium's own density code is a fact about the tape; \
                 --generation is a claim about it. Either the wrong \
                 cartridge is loaded or --generation is wrong.",
                density_phrase(det.code),
            )));
        }
    }

    // 2. The ladder: detection, else --generation, else the row, else the drive.
    let (generation, source) = if let Some(detected) = det.generation {
        (detected, MediaSource::Detected(det.source))
    } else if let Some(d) = declared {
        (d, MediaSource::Declared)
    } else if let Some((row_gen, barcode)) = row {
        (row_gen, MediaSource::CartridgeRow(barcode.to_string()))
    } else {
        (drive_gen, MediaSource::DriveGeneration)
    };

    // 3. A matched row must agree with whatever won — this is ADR-0010's
    //    "registered row whose media_type disagrees ... is an error". It is
    //    checked against the RESOLVED generation, not only against a detected
    //    one, so that `--generation LTO-8` on a cartridge registered LTO-6 is
    //    caught too: those are two claims by the same operator that
    //    contradict each other, and tapectl can see the contradiction even
    //    when it cannot see the tape. Vacuous when the row itself won.
    if let Some((row_gen, barcode)) = row {
        if row_gen != generation {
            let what_says = if source.is_detected() {
                format!(
                    "the loaded medium is {generation} ({})",
                    density_phrase(det.code)
                )
            } else {
                format!("--generation says {generation}")
            };
            return Err(TapectlError::Other(format!(
                "cartridge {barcode} is registered as {row_gen}, {what_says}. Either the \
                 registration is wrong or the wrong cartridge is loaded, and tapectl \
                 cannot tell which. If the registration is wrong: `tapectl cartridge edit \
                 {barcode} --generation {generation}`. If the wrong cartridge is loaded: \
                 load the right one."
            )));
        }
    }

    Ok((generation, source))
}

/// "density 0x5a", or "no density code reported" when nothing was read.
fn density_phrase(code: Option<u8>) -> String {
    match code {
        Some(c) => format!("density 0x{c:02x}"),
        None => "no density code reported".to_string(),
    }
}

// ── The drive/medium fact refusal, applied at every contact (issue #166) ──
//
// ADR-0010 decision 2 says a drive that cannot write the detected generation
// is a hard refusal `--force` does not override — a physical fact, not a
// consent tier (ADR-0008). Until issue #178/#166, that refusal was checked
// only at `volume_init`, inline. It now lives here, ONCE, so `volume_init`,
// `volume_write` and `volume_resume` (and everything that delegates to
// `volume_write`: `compact_write`, `quick-archive`, `collection run`) all
// reach the exact same message rather than three copies that could drift.
// The read half (`check_drive_can_read`) is the mirror ADR-0010's own ruling
// ("Read paths stay usable without a configured drive") extends the same
// fact check to.

/// The refusal when this drive cannot write the medium that is loaded
/// (ADR-0010 decision 2; ADR-0008 Tier 3 — `--force` is not consulted, and
/// deliberately absent from this function's signature: there is no
/// `force` parameter for a physical fact to override).
///
/// Two halves, and the second is the one issue #178 added. The physics is
/// only half an answer: the *other* reason this fires is that `generation`
/// in the `[[backends.lto]]` block is wrong — which is exactly what happened
/// when `first-run.sh` defaulted the DRIVE's generation from whatever
/// cartridge was loaded during setup. An operator reading only the physics
/// sentence goes looking for the wrong cartridge, when the cartridge is fine
/// and the config is not.
///
/// Names the block, the drive it claims to be and the device path, and the
/// exact `config set` that corrects it (issue #467; there is no `backend
/// edit`, but `config set 'backends.lto[NAME].generation'` has done the job
/// since 1.1.0): the operator needs to know which block.
fn cannot_write_message(
    drive_gen: Generation,
    medium_gen: Generation,
    backend: &LtoBackendConfig,
) -> String {
    format!(
        "an {drive_gen} drive cannot write {medium_gen} media. This is a physical \
         limit of the drive, not a policy — --force does not override it. Load an \
         {drive_gen}-writable cartridge, or write this one in a drive that can.\n\n\
         If this drive is not really an {drive_gen}, `generation` in the \
         [[backends.lto]] block named \"{name}\" ({tape}) is wrong — correct it with \
         `tapectl config set 'backends.lto[{name}].generation' LTO-N` (N is the drive's \
         own generation; `tapectl config show` prints the file) and run `tapectl \
         config check`.",
        name = backend.name,
        tape = backend.device_tape,
    )
}

/// The read-side mirror of [`cannot_write_message`]: a drive that cannot
/// READ the medium that is loaded. No `--force` here either — a read path
/// has no consent tier to defeat in the first place, and the fact is exactly
/// as physical as the write side's.
///
/// Names the drive generation, the medium generation, and the
/// `[[backends.lto]]` entry the drive generation came from — the same
/// recoverable half `cannot_write_message` carries, for the same reason:
/// the fix may be the config, not the tape.
fn cannot_read_message(
    drive_gen: Generation,
    medium_gen: Generation,
    backend: &LtoBackendConfig,
) -> String {
    format!(
        "an {drive_gen} drive cannot read {medium_gen} media. This is a physical limit \
         of the drive, not a policy. Read this tape in a drive that can, or move it to \
         one that can before restoring, verifying, or rebuilding from it.\n\n\
         If this drive is not really an {drive_gen}, `generation` in the \
         [[backends.lto]] block named \"{name}\" ({tape}) is wrong — correct it with \
         `tapectl config set 'backends.lto[{name}].generation' LTO-N` (N is the drive's \
         own generation; `tapectl config show` prints the file) and run `tapectl \
         config check`.",
        name = backend.name,
        tape = backend.device_tape,
    )
}

/// Refuse if `backend`'s native generation cannot WRITE `medium` (ADR-0010
/// decision 2). The one write-side fact check, called at every write contact:
/// `volume_init`, `volume_write` (and everything that delegates to it) and
/// `volume_resume`.
///
/// No `force` parameter, by construction — a physical fact is not a consent
/// tier (ADR-0008 Tier 3), so nothing here could honour one anyway.
pub fn check_drive_can_write(backend: &LtoBackendConfig, medium: Generation) -> Result<()> {
    let drive_gen = backend.native_generation()?;
    if Generation::can_write(drive_gen, medium) {
        return Ok(());
    }
    Err(TapectlError::Other(cannot_write_message(
        drive_gen, medium, backend,
    )))
}

/// Refuse if `backend`'s native generation cannot READ `medium` (ADR-0010's
/// ruling extending decision 2 to the read paths, issue #166). The mirror of
/// [`check_drive_can_write`] over [`Generation::can_read`].
pub fn check_drive_can_read(backend: &LtoBackendConfig, medium: Generation) -> Result<()> {
    let drive_gen = backend.native_generation()?;
    if Generation::can_read(drive_gen, medium) {
        return Ok(());
    }
    Err(TapectlError::Other(cannot_read_message(
        drive_gen, medium, backend,
    )))
}

/// The read-path orchestrator (issue #166): refuse before a read-only store
/// is opened if THIS drive cannot read the medium that is loaded, while
/// staying usable with no configured backend at all (ADR-0010, "Read paths
/// stay usable without a configured drive" — the DR path, ADR-0005).
///
/// Three ways this returns `Ok(())` without ever consulting
/// [`check_drive_can_read`]:
/// - no backend resolves for `device` at all (the rebuilt machine with keys
///   and no `drive add` yet);
/// - a backend resolves, but nothing on the medium yields a recognised
///   generation (the same cannot-see-cannot-refuse rule
///   `volume::write::check_loaded_generation` already follows — a check
///   that cannot see a fact cannot refuse on it).
///
/// **Must run before the caller opens its store for real** (`TapeStore::open`
/// / `open_read`) **on the same device**: [`detect`] opens the device
/// read-only and drops the fd, and the `st` driver refuses a second
/// concurrent open.
///
/// **Returns the MAM capture beside the verdict** (issue #297): the read
/// really happened, whether or not this check then refuses, and this module
/// has no database to journal it in. `None` exactly when no MAM read was
/// attempted (no backend resolved). Production callers go through
/// [`crate::tape::mam_journal::MamReads::check_read_contact`], which holds
/// the capture for the contact.
///
/// **An empty drive is refused FIRST** (issue #355), before the backend is
/// even resolved: [`ensure_medium_loaded`] is this function's first act, so
/// the no-backend early return cannot skip it (that path's blocking
/// open is the store's, a few lines later in every caller), and a refusal
/// carries no capture — no MAM read was taken, so none is journalled.
pub fn check_read_contact(config: &Config, device: &str) -> (Option<MamCapture>, Result<()>) {
    check_read_contact_with(config, device, probe_no_medium)
}

/// [`check_read_contact`] with the no-medium probe injected (see
/// [`ensure_medium_loaded_with`]). Production passes [`probe_no_medium`].
pub fn check_read_contact_with(
    config: &Config,
    device: &str,
    no_medium: impl FnOnce(&str) -> bool,
) -> (Option<MamCapture>, Result<()>) {
    if let Err(e) = ensure_medium_loaded_with(device, no_medium) {
        return (None, Err(e));
    }
    let backend = match crate::config::resolve_device(config, Some(device)) {
        Ok((_, backend)) => backend,
        Err(e) => return (None, Err(e)),
    };
    let Some(backend) = backend else {
        return (None, Ok(()));
    };
    let detected = detect(device, &backend.device_sg);
    let capture = Some(detected.capture);
    let Some(medium) = detected.generation else {
        return (capture, Ok(()));
    };
    (capture, check_drive_can_read(backend, medium))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Neither a real sg node nor a real tape device: every source fails or
    /// finds nothing, and `detect` must still return cleanly rather than
    /// erroring or panicking — this is exactly the disaster-recovery /
    /// mhvtl-absent shape ADR-0010 requires to degrade gracefully.
    #[test]
    fn detect_on_nonexistent_devices_returns_nothing_detected_without_panicking() {
        let d = detect(
            "/nonexistent/tapectl-media-detect-tape",
            "/nonexistent/tapectl-media-detect-sg",
        );
        assert_eq!(d.generation, None);
        assert_eq!(d.code, None);
        assert_eq!(d.source, DetectSource::None);
        assert_eq!(d.mam, MamInfo::default());
    }

    // ---- issue #152: the no-medium pre-check ----

    /// Real LTO-6 `mt_gstat` shapes carry other bits (BOT, ONLINE, ...)
    /// alongside DR_OPEN; the test data mirrors that rather than testing
    /// the bit in isolation.
    #[test]
    fn gstat_reports_no_medium_detects_the_dr_open_bit() {
        // GMT_DR_OPEN alone.
        assert!(gstat_reports_no_medium(0x0004_0000));
        // GMT_DR_OPEN alongside GMT_ONLINE (0x0100_0000) — an empty drive
        // that is otherwise online and ready still reports DR_OPEN.
        assert!(gstat_reports_no_medium(0x0104_0000));
    }

    #[test]
    fn gstat_reports_no_medium_is_false_when_the_bit_is_clear() {
        // A loaded, rewound, online tape: GMT_BOT | GMT_ONLINE, no DR_OPEN.
        assert!(!gstat_reports_no_medium(0x4100_0000));
        assert!(!gstat_reports_no_medium(0));
    }

    #[test]
    fn gstat_reports_no_medium_does_not_confuse_a_neighboring_bit() {
        // GMT_IM_REP_EN (0x0001_0000) is adjacent to DR_OPEN
        // (0x0004_0000) — must not be mistaken for it.
        assert!(!gstat_reports_no_medium(0x0001_0000));
    }

    /// The probe must never look like "no medium" (`true`) when it simply
    /// couldn't read the device at all — a nonexistent path is answered by
    /// `open()` failing outright (ENOENT), instantly, never by blocking; this
    /// pins that `probe_no_medium` treats that as "couldn't tell" (`false`),
    /// not as a positive refusal.
    #[test]
    fn probe_no_medium_on_a_nonexistent_device_is_false_not_a_refusal() {
        assert!(!probe_no_medium(
            "/nonexistent/tapectl-media-detect-probe-device"
        ));
    }

    /// The other way a device can fail to answer: it opens fine (`/dev/null`
    /// takes `O_NONBLOCK` happily) but is not a tape node, so `MTIOCGET`
    /// itself fails (ENOTTY). Same requirement as the nonexistent-path case:
    /// a non-tape device is "couldn't tell", never a positive refusal.
    #[test]
    fn probe_no_medium_on_a_non_tape_device_is_false_not_a_refusal() {
        assert!(!probe_no_medium("/dev/null"));
    }

    fn detected(generation: Generation, code: u8) -> Detected {
        Detected {
            generation: Some(generation),
            code: Some(code),
            source: DetectSource::MamMedium,
            mam: MamInfo::default(),
            capture: MamCapture::default(),
        }
    }

    fn undetected() -> Detected {
        Detected {
            generation: None,
            code: None,
            source: DetectSource::None,
            mam: MamInfo::default(),
            capture: MamCapture::default(),
        }
    }

    // ---- resolve_media: detection wins (ADR-0010 decision 2) ----

    #[test]
    fn a_detected_generation_wins_over_the_drives_own() {
        // Issue #141 in one line: an LTO-5 cartridge in an LTO-6 drive.
        let (gen, src) = resolve_media(
            &detected(Generation::Lto5, 0x58),
            None,
            None,
            Generation::Lto6,
        )
        .unwrap();
        assert_eq!(gen, Generation::Lto5);
        assert_eq!(src, MediaSource::Detected(DetectSource::MamMedium));
        assert!(src.is_detected());
    }

    #[test]
    fn a_media_declaration_that_agrees_with_detection_is_accepted() {
        let (gen, src) = resolve_media(
            &detected(Generation::Lto6, 0x5a),
            Some(Generation::Lto6),
            None,
            Generation::Lto6,
        )
        .unwrap();
        assert_eq!(gen, Generation::Lto6);
        assert!(src.is_detected());
    }

    #[test]
    fn a_media_declaration_that_contradicts_detection_is_an_error() {
        let err = resolve_media(
            &detected(Generation::Lto5, 0x58),
            Some(Generation::Lto6),
            None,
            Generation::Lto6,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("loaded medium is LTO-5"), "{err}");
        assert!(err.contains("density 0x58"), "{err}");
        assert!(err.contains("--generation says LTO-6"), "{err}");
    }

    #[test]
    fn a_cartridge_row_that_contradicts_detection_is_an_error_naming_both() {
        let err = resolve_media(
            &detected(Generation::Lto5, 0x58),
            None,
            Some((Generation::Lto6, "BC001")),
            Generation::Lto6,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("cartridge BC001 is registered as LTO-6"),
            "{err}"
        );
        assert!(err.contains("the loaded medium is LTO-5"), "{err}");
        // Issue #167: the escape hatch names the repair command with the
        // RESOLVED (winning) generation, not the row's stale one.
        assert!(
            err.contains("cartridge edit BC001 --generation LTO-5"),
            "{err}"
        );
    }

    #[test]
    fn a_cartridge_row_that_agrees_with_detection_is_accepted() {
        let (gen, src) = resolve_media(
            &detected(Generation::Lto6, 0x5a),
            None,
            Some((Generation::Lto6, "BC001")),
            Generation::Lto6,
        )
        .unwrap();
        assert_eq!(gen, Generation::Lto6);
        assert!(src.is_detected());
    }

    // ---- resolve_media: the declaration ladder, only when nothing is detected ----

    /// `--generation` outranks a matched cartridge row. With both present they
    /// must AGREE (see `undetected_media_contradicting_a_registered_row_...`
    /// below), so the priority shows in the reported SOURCE rather than in
    /// the generation: the warning must say "--generation", not "cartridge
    /// BC001", because that is what the operator will go and check.
    #[test]
    fn undetected_falls_back_to_media_first() {
        let (gen, src) = resolve_media(
            &undetected(),
            Some(Generation::Lto6),
            Some((Generation::Lto6, "BC001")),
            Generation::Lto7,
        )
        .unwrap();
        assert_eq!(gen, Generation::Lto6);
        assert_eq!(src, MediaSource::Declared);
        assert!(!src.is_detected());
        assert_eq!(src.describe(), "--generation");
    }

    #[test]
    fn undetected_falls_back_to_the_cartridge_row_next() {
        let (gen, src) = resolve_media(
            &undetected(),
            None,
            Some((Generation::Lto6, "BC001")),
            Generation::Lto7,
        )
        .unwrap();
        assert_eq!(gen, Generation::Lto6);
        assert_eq!(src, MediaSource::CartridgeRow("BC001".into()));
        assert_eq!(src.describe(), "cartridge BC001");
    }

    #[test]
    fn undetected_falls_back_to_the_drive_generation_last() {
        let (gen, src) = resolve_media(&undetected(), None, None, Generation::Lto7).unwrap();
        assert_eq!(gen, Generation::Lto7);
        assert_eq!(src, MediaSource::DriveGeneration);
        assert_eq!(src.describe(), "the drive's generation");
    }

    /// Even with nothing detected, `--generation` and a matched cartridge row are
    /// two claims by the same operator, and tapectl CAN see them contradict
    /// each other. The row check therefore runs against the RESOLVED
    /// generation, not only a detected one.
    #[test]
    fn undetected_media_contradicting_a_registered_row_is_an_error() {
        let err = resolve_media(
            &undetected(),
            Some(Generation::Lto8),
            Some((Generation::Lto6, "BC001")),
            Generation::Lto8,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("cartridge BC001 is registered as LTO-6"),
            "{err}"
        );
        assert!(err.contains("--generation says LTO-8"), "{err}");
        // Issue #167: the escape hatch names the repair command with the
        // RESOLVED (winning) generation, not the row's stale one.
        assert!(
            err.contains("cartridge edit BC001 --generation LTO-8"),
            "{err}"
        );
    }

    /// ...and the row winning the ladder can never contradict itself.
    #[test]
    fn a_row_that_wins_the_ladder_is_never_self_contradictory() {
        let (gen, src) = resolve_media(
            &undetected(),
            None,
            Some((Generation::Lto6, "BC001")),
            Generation::Lto8,
        )
        .unwrap();
        assert_eq!(gen, Generation::Lto6);
        assert_eq!(src, MediaSource::CartridgeRow("BC001".into()));
    }

    /// A driver-sourced detection is still a detection: the medium answered.
    #[test]
    fn a_driver_sourced_detection_is_still_detected() {
        let det = Detected {
            generation: Some(Generation::Lto6),
            code: Some(0x5a),
            source: DetectSource::Driver,
            mam: MamInfo::default(),
            capture: MamCapture::default(),
        };
        let (_, src) = resolve_media(&det, None, None, Generation::Lto8).unwrap();
        assert_eq!(src, MediaSource::Detected(DetectSource::Driver));
        assert!(src.is_detected());
    }

    // ---- check_drive_can_write / check_drive_can_read (issue #166) ----

    fn test_backend(name: &str, device_tape: &str, generation: &str) -> LtoBackendConfig {
        LtoBackendConfig {
            name: name.to_string(),
            device_tape: device_tape.to_string(),
            device_sg: "/dev/sg9".to_string(),
            generation: generation.to_string(),
            capacity_override: None,
            fill_ceiling: 0.92,
            enospc_buffer: "50M".to_string(),
            post_warning_bytes: None,
        }
    }

    /// Issue #178: the drive/medium refusal must name the config key, not only
    /// the physics. Moved here (issue #166) with `cannot_write_message`
    /// itself — same test, same assertions, new home.
    ///
    /// Both halves matter. The physics sentence alone sends an operator hunting
    /// for the wrong cartridge when the cartridge is fine and
    /// `[[backends.lto]].generation` is wrong — which is precisely what
    /// `first-run.sh` used to produce by defaulting the DRIVE's generation from
    /// whatever tape happened to be loaded during setup. There is no
    /// `backend edit`, so the message has to say which block, and the
    /// `config set` that corrects it (issue #467).
    #[test]
    fn cannot_write_message_names_the_backend_block_and_keeps_the_physics() {
        let backend = test_backend("lto6", "/dev/tape/by-id/scsi-EXAMPLE-nst", "LTO-5");
        let msg = cannot_write_message(Generation::Lto5, Generation::Lto6, &backend);

        // The physics half survives unchanged — this is ADR-0008 Tier 3 and
        // `--force` must still be documented as not applying.
        assert!(msg.contains("physical"), "{msg}");
        assert!(msg.contains("--force does not override it"), "{msg}");

        // The recoverable half: which block, which drive it claims to be,
        // which device, and what to run afterwards.
        assert!(msg.contains("[[backends.lto]]"), "{msg}");
        assert!(msg.contains("generation"), "{msg}");
        assert!(msg.contains("\"lto6\""), "{msg}");
        assert!(msg.contains("/dev/tape/by-id/scsi-EXAMPLE-nst"), "{msg}");
        assert!(msg.contains("config check"), "{msg}");

        // Issue #467: the repair is the command that does it — not "edit
        // config.toml by hand ... there is no `backend edit`".
        assert!(
            msg.contains("`tapectl config set 'backends.lto[lto6].generation' LTO-N`"),
            "{msg}"
        );
        assert!(!msg.contains("backend edit"), "{msg}");
        assert!(!msg.contains("edit config.toml"), "{msg}");
        // Issue #357: no tracker numbers in a runtime message.
        assert!(
            !msg.contains('#'),
            "no issue numbers in a runtime message: {msg}"
        );
    }

    /// The read-side twin carries the same config half: the same #357 rule
    /// (no issue number) and the same #467 repair (the `config set`).
    #[test]
    fn cannot_read_message_names_the_config_set_and_carries_no_issue_number() {
        let backend = test_backend("lto5", "/dev/tape/by-id/scsi-EXAMPLE-nst", "LTO-5");
        let msg = cannot_read_message(Generation::Lto5, Generation::Lto7, &backend);
        assert!(msg.contains("cannot read LTO-7 media"), "{msg}");
        assert!(
            msg.contains("`tapectl config set 'backends.lto[lto5].generation' LTO-N`"),
            "{msg}"
        );
        assert!(!msg.contains("backend edit"), "{msg}");
        assert!(
            !msg.contains('#'),
            "no issue numbers in a runtime message: {msg}"
        );
    }

    #[test]
    fn an_lto7_drive_cannot_write_lto5_media() {
        let backend = test_backend("lto7", "/dev/tape/by-id/scsi-EXAMPLE-nst", "LTO-7");
        let err = check_drive_can_write(&backend, Generation::Lto5)
            .unwrap_err()
            .to_string();
        assert!(err.contains("LTO-7"), "{err}");
        assert!(err.contains("LTO-5"), "{err}");
        assert!(err.contains("[[backends.lto]]"), "{err}");
    }

    #[test]
    fn an_lto6_drive_writes_lto5_media() {
        let backend = test_backend("lto6", "/dev/tape/by-id/scsi-EXAMPLE-nst", "LTO-6");
        check_drive_can_write(&backend, Generation::Lto5).unwrap();
    }

    /// The table distinction only the read half shows: an LTO-6 drive reads
    /// two generations back (LTO-4) but writes only one (LTO-5).
    #[test]
    fn an_lto6_drive_reads_lto4_media_but_cannot_write_it() {
        let backend = test_backend("lto6", "/dev/tape/by-id/scsi-EXAMPLE-nst", "LTO-6");
        check_drive_can_read(&backend, Generation::Lto4).unwrap();
        let err = check_drive_can_write(&backend, Generation::Lto4).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("cannot write"), "{msg}");
    }

    #[test]
    fn an_lto9_drive_cannot_read_lto7_media() {
        let backend = test_backend("lto9", "/dev/tape/by-id/scsi-EXAMPLE-nst", "LTO-9");
        let err = check_drive_can_read(&backend, Generation::Lto7)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot read"), "{err}");
        assert!(err.contains("LTO-9"), "{err}");
        assert!(err.contains("LTO-7"), "{err}");
        assert!(err.contains("[[backends.lto]]"), "{err}");
    }

    // ---- check_read_contact: the DR-path leniency (ADR-0010/ADR-0005) ----

    /// No backend resolved for this device at all — the rebuilt machine with
    /// keys and no `drive add` yet. `check_read_contact` must return `Ok`
    /// without ever calling `detect` on a real generation mismatch: proven
    /// here by a `Config` with an empty backend list, so a device path that
    /// is not even a real path cannot spuriously "pass" for any other
    /// reason.
    #[test]
    fn no_backend_means_no_read_check() {
        let config = Config::default();
        let (capture, verdict) =
            check_read_contact(&config, "/nonexistent/tapectl-check-read-contact-device");
        verdict.unwrap();
        // No backend, so no sg node, so no MAM read — and no capture to
        // journal (issue #297): absence of a read, not a failed one.
        assert!(capture.is_none());
    }

    // ---- issue #355: every read path refuses an empty drive at once ----

    /// A backend whose device nodes cannot exist, so any MAM read or density
    /// read it reaches fails immediately rather than touching hardware.
    fn config_with_backend(device_tape: &str) -> Config {
        let mut config = Config::default();
        config.backends.lto.push(LtoBackendConfig {
            name: "lto0".into(),
            device_tape: device_tape.into(),
            device_sg: "/nonexistent/tapectl-no-medium-sg".into(),
            generation: "LTO-6".into(),
            capacity_override: None,
            fill_ceiling: 1.0,
            enospc_buffer: "0".into(),
            post_warning_bytes: None,
        });
        config
    }

    const EMPTY_DRIVE: &str = "/nonexistent/tapectl-no-medium-nst";

    /// The refusal itself, with the text `volume init` has printed since
    /// #152 — the one every command now shares.
    #[test]
    fn ensure_medium_loaded_names_the_device_when_the_probe_says_empty() {
        let err = ensure_medium_loaded_with(EMPTY_DRIVE, |_| true).unwrap_err();
        assert!(
            matches!(&err, TapectlError::NoCartridgeLoaded { device } if device == EMPTY_DRIVE),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!("no cartridge loaded in {EMPTY_DRIVE}")
        );
        // Positive control: a probe that answers "loaded" (or "couldn't
        // tell") lets the command proceed.
        ensure_medium_loaded_with(EMPTY_DRIVE, |_| false).unwrap();
    }

    /// The probe is asked about the device the command was given — not the
    /// backend's `device_tape`, which a by-id `--device` does not
    /// string-match.
    #[test]
    fn the_probe_is_asked_about_the_commands_own_device() {
        let config = config_with_backend("/nonexistent/some-other-spelling");
        let mut asked = None;
        let _ = check_read_contact_with(&config, EMPTY_DRIVE, |d| {
            asked = Some(d.to_string());
            false
        });
        assert_eq!(asked.as_deref(), Some(EMPTY_DRIVE));
    }

    /// A configured drive, empty: refused with the named error, and BEFORE
    /// the MAM read — no capture comes back, so nothing is journalled for a
    /// read that never happened.
    #[test]
    fn a_read_path_refuses_an_empty_drive_before_its_mam_read() {
        let config = config_with_backend(EMPTY_DRIVE);
        let (capture, verdict) = check_read_contact_with(&config, EMPTY_DRIVE, |_| true);
        let err = verdict.expect_err("an empty drive must be refused");
        assert!(
            matches!(err, TapectlError::NoCartridgeLoaded { .. }),
            "{err:?}"
        );
        assert!(
            capture.is_none(),
            "the refusal precedes the MAM read: {capture:?}"
        );

        // Positive control: the same drive answering "loaded" DOES take the
        // MAM read (a failed one, on these paths) — so `None` above is the
        // refusal's doing, not a fixture that never reads.
        let (capture, verdict) = check_read_contact_with(&config, EMPTY_DRIVE, |_| false);
        verdict.expect("nothing detected, so nothing to refuse");
        assert!(capture.is_some(), "a loaded drive's MAM read is captured");
    }

    /// The DR machine — keys, no `drive add` (ADR-0005) — used to leave
    /// this function before any check at all, and its first drive contact
    /// was the store's blocking open. The empty-drive refusal must not be
    /// skipped by that early return.
    #[test]
    fn the_no_backend_dr_path_refuses_an_empty_drive_too() {
        let config = Config::default();
        let (capture, verdict) = check_read_contact_with(&config, EMPTY_DRIVE, |_| true);
        assert!(
            matches!(verdict, Err(TapectlError::NoCartridgeLoaded { .. })),
            "{verdict:?}"
        );
        assert!(capture.is_none());
        // ...while a loaded drive keeps the DR leniency exactly as it was.
        let (capture, verdict) = check_read_contact_with(&config, EMPTY_DRIVE, |_| false);
        verdict.unwrap();
        assert!(capture.is_none());
    }

    /// The production entry point is the injected one with the real probe —
    /// pinned by source, because the real probe cannot answer "empty" with
    /// no drive attached.
    #[test]
    fn check_read_contact_is_the_probed_variant() {
        const SRC: &str = include_str!("media_detect.rs");
        let prod = crate::source_walk::production_text(SRC);
        assert!(
            prod.len() < SRC.len(),
            "positive control: split found tests"
        );
        let f = "pub fn check_read_contact(";
        let start = prod.find(f).unwrap_or_else(|| panic!("no {f}"));
        let end = prod[start..].find("\n}\n").unwrap() + start;
        assert!(
            prod[start..end].contains("check_read_contact_with(config, device, probe_no_medium)"),
            "check_read_contact must run the real no-medium probe"
        );
        let f = "pub fn check_read_contact_with(";
        let start = prod.find(f).unwrap_or_else(|| panic!("no {f}"));
        let body = &prod[start..prod[start..].find("\n}\n").unwrap() + start];
        let probe = body
            .find("ensure_medium_loaded_with(device, no_medium)")
            .expect("check_read_contact_with must run the probe");
        let resolve = body.find("resolve_device(").expect("resolves a backend");
        assert!(
            probe < resolve,
            "the probe must precede backend resolution, or the no-backend path skips it"
        );
    }

    /// The write paths reach the drive through their own `detect`, not
    /// through `check_read_contact`, so each carries the probe itself —
    /// `volume init` (issue #152), and since issue #355 `volume write` (and
    /// with it compact-write, `volume compact`'s step 2, `collection run`
    /// and `quick-archive`, which all go through it) and `volume resume`.
    ///
    /// Pinned by source: the real probe cannot answer "empty" with no drive
    /// attached, and every one of these functions needs a fully staged
    /// catalog to get as far as the drive at all. The same shape as
    /// `the_host_preflight_sits_between_the_fact_checks_and_the_drive`.
    #[test]
    fn every_write_path_probes_for_an_empty_drive_before_detect() {
        const SRC: &str = include_str!("../volume/write.rs");
        let prod = crate::source_walk::production_text(SRC);
        assert!(
            prod.len() < SRC.len(),
            "positive control: split found tests"
        );
        let probe = "crate::tape::media_detect::ensure_medium_loaded(device)?;";
        let drive = "crate::tape::media_detect::detect(device";
        for f in [
            // ADR-0012 item 219: init's body, which `volume_init` delegates to.
            "fn volume_init_contacted_barcoded<'c>(",
            "fn volume_write_contacted<'c>(",
            "fn volume_resume_contacted<'c>(",
            // ADR-0012, 2026-09-29 later: resume's lost-write adoption.
            "fn volume_resume_adopt_lost_contacted<'c>(",
        ] {
            let start = prod.find(f).unwrap_or_else(|| panic!("no {f}"));
            let end = prod[start..].find("\n}\n").unwrap() + start;
            let body = &prod[start..end];
            assert_eq!(body.matches(probe).count(), 1, "{f}: probes exactly once");
            assert_eq!(body.matches(drive).count(), 1, "{f}: one detect");
            assert!(
                body.find(probe) < body.find(drive),
                "{f}: the probe must precede the first blocking open (detect)"
            );
        }
        // `volume write` asks the quiet-host question before the drive; an
        // empty drive is refused for its own reason before that question.
        let f = "fn volume_write_contacted<'c>(";
        let start = prod.find(f).unwrap();
        let body = &prod[start..prod[start..].find("\n}\n").unwrap() + start];
        let preflight = body.find("crate::host_check::preflight(").unwrap();
        assert!(
            body.find(probe).unwrap() < preflight,
            "an empty drive is refused before the host pre-flight asks anything"
        );
        // One refusal text: no production caller builds its own from the
        // bare probe any more.
        assert!(
            !prod.contains("probe_no_medium("),
            "write.rs must use ensure_medium_loaded, not the bare probe"
        );
        // volume/verify.rs, moved out of write.rs (A5), the same.
        const VERIFY: &str = include_str!("../volume/verify.rs");
        let verify_prod = crate::source_walk::production_text(VERIFY);
        assert!(
            verify_prod.len() < VERIFY.len(),
            "positive control: split found verify.rs's tests"
        );
        assert!(
            !verify_prod.contains("probe_no_medium("),
            "verify.rs must use ensure_medium_loaded, not the bare probe"
        );
        // volume/recovery.rs, moved out of write.rs (A5), the same.
        const RECOVERY: &str = include_str!("../volume/recovery.rs");
        let recovery_prod = crate::source_walk::production_text(RECOVERY);
        assert!(
            recovery_prod.len() < RECOVERY.len(),
            "positive control: split found recovery.rs's tests"
        );
        assert!(
            !recovery_prod.contains("probe_no_medium("),
            "recovery.rs must use ensure_medium_loaded, not the bare probe"
        );
        // volume/quarantine.rs and volume/recorded.rs, moved out of write.rs
        // (A5), the same.
        for (name, text) in [
            ("quarantine.rs", include_str!("../volume/quarantine.rs")),
            ("recorded.rs", include_str!("../volume/recorded.rs")),
        ] {
            let moved_prod = crate::source_walk::production_text(text);
            assert!(
                moved_prod.len() < text.len(),
                "positive control: split found {name}'s tests"
            );
            assert!(
                !moved_prod.contains("probe_no_medium("),
                "{name} must use ensure_medium_loaded, not the bare probe"
            );
        }
    }

    // ---- issue #482: the article, and the medium line's pure wording ----

    /// "an LTO-N", always: every generation's name starts with a vowel
    /// sound. `cannot_write_message` said "Load a LTO-7-writable
    /// cartridge" until #482 -- the one message that put a generation after
    /// a bare "a" -- so this pins the sentence for every generation, and the
    /// absence of the wrong article in the whole message.
    #[test]
    fn the_refusals_say_an_lto_n_for_every_generation() {
        let backend = test_backend("lto7", "/dev/tape/by-id/scsi-EXAMPLE-nst", "LTO-7");
        for g in [
            Generation::Lto1,
            Generation::Lto2,
            Generation::Lto3,
            Generation::Lto4,
            Generation::Lto5,
            Generation::Lto6,
            Generation::Lto7,
            Generation::Lto7M8,
            Generation::Lto8,
            Generation::Lto9,
            Generation::Lto10,
        ] {
            for msg in [
                cannot_write_message(g, Generation::Lto5, &backend),
                cannot_read_message(g, Generation::Lto5, &backend),
            ] {
                assert!(msg.starts_with(&format!("an {g} drive")), "{msg}");
                assert!(!msg.contains(&format!(" a {g}")), "{msg}");
                assert!(!msg.contains("a LTO"), "{msg}");
            }
            let msg = cannot_write_message(g, Generation::Lto5, &backend);
            assert!(
                msg.contains(&format!("Load an {g}-writable cartridge")),
                "{msg}"
            );
        }
    }

    fn decision(
        source: MediaSource,
        code: Option<u8>,
        capacity: u64,
        capacity_source: CapacitySource,
    ) -> MediumDecision {
        MediumDecision {
            generation: Generation::Lto5,
            generation_source: source,
            density_code: code,
            capacity_bytes: capacity,
            capacity_source,
        }
    }

    /// The line's two halves are independent: the generation's decider
    /// always, the capacity's only when it was not the generation table.
    #[test]
    fn the_medium_line_names_the_capacity_decider_only_when_it_is_not_the_table() {
        let table = decision(
            MediaSource::Detected(DetectSource::MamMedium),
            Some(0x58),
            1_500_000_000_000,
            CapacitySource::GenerationTable,
        );
        assert_eq!(
            table.operator_line(),
            "medium: LTO-5, 1.50 TB (the cartridge chip's medium density code 0x58)"
        );
        let row = decision(
            MediaSource::Detected(DetectSource::MamMedium),
            Some(0x58),
            1_200_000_000_000,
            CapacitySource::CartridgeRow,
        );
        assert!(
            row.operator_line()
                .ends_with("; capacity from the cartridge's registered capacity)"),
            "{}",
            row.operator_line()
        );
        let over = decision(
            MediaSource::Detected(DetectSource::Driver),
            Some(0x58),
            2_400_000_000,
            CapacitySource::DriveOverride,
        );
        assert_eq!(
            over.operator_line(),
            "medium: LTO-5, 2.4 GB (the st driver's density register 0x58; \
             capacity from the drive's capacity_override)"
        );
    }

    /// `--json` carries stable keys, not prose: every source has its own,
    /// and no two coincide within a field.
    #[test]
    fn json_source_keys_are_distinct_and_stable() {
        let gen_keys: Vec<&str> = [
            MediaSource::Detected(DetectSource::MamMedium),
            MediaSource::Detected(DetectSource::MamFormat),
            MediaSource::Detected(DetectSource::Driver),
            MediaSource::Declared,
            MediaSource::CartridgeRow("A001L5".into()),
            MediaSource::DriveGeneration,
        ]
        .iter()
        .map(MediaSource::key)
        .collect();
        assert_eq!(
            gen_keys,
            [
                "mam_medium_density",
                "mam_format_density",
                "driver_density_register",
                "generation_flag",
                "cartridge_row",
                "drive_generation",
            ]
        );
        let cap_keys: Vec<&str> = [
            CapacitySource::DriveOverride,
            CapacitySource::CartridgeRow,
            CapacitySource::GenerationTable,
        ]
        .into_iter()
        .map(CapacitySource::key)
        .collect();
        assert_eq!(
            cap_keys,
            [
                "drive_capacity_override",
                "cartridge_row",
                "generation_table"
            ]
        );
    }
}
