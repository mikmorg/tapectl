//! What one write-family command asks for (ADR-0012 item 343, candidate 4):
//! `volume init`, `volume write` and `volume resume` each take one request
//! value, the three share one [`WriteFlags`], and each reaches the drive
//! through one entry point ([`super::write::volume_init`],
//! [`super::write::volume_write`], [`super::write::volume_resume`]) whose
//! two adapters are the drive and a [`Store`] standing in for it (ADR-0006):
//! [`WriteDrive::device`] and [`WriteDrive::over`].
//!
//! A request is pure data. Building one reads no catalog row, touches no
//! device and prints nothing: every refusal and every message comes from the
//! entry point's body.

use std::cell::RefCell;
use std::path::Path;

use crate::store::Store;
use crate::tape::contact::ContactSlot;
use crate::tape::drive_identity::DriveIdentity;
use crate::tape::log_pages::LogSource;

use super::write::{ContactStore, ResumeAsk, StagedScope, WriteScope};

/// The switches the write family shares, built once from the command line.
/// Each command reads ONLY its column; a field it does not read is ignored,
/// exactly as before, when its signature had no parameter for it.
///
/// | field                  | init | write | resume |
/// |------------------------|------|-------|--------|
/// | `force` (`--force`)    | yes  | yes   | -      |
/// | `allow_missing_escrow` | -    | yes   | yes    |
/// | `prewrite_hash`        | -    | yes   | yes    |
/// | `full_confirm`         | -    | yes   | yes    |
/// | `assume_yes` (`--yes`) | -    | yes   | yes    |
///
/// `prewrite_hash` is `--prewrite-hash` (resume: `SliceCheck::from_prewrite_hash`).
/// `allow_missing_escrow` is `--allow-missing-escrow`: the one waiver every
/// validation of the write applies (W1, ADR-0012 item 347 Q15). A write
/// records it with its session, and a resume applies the recorded waiver
/// whatever its own flag says; `volume resume` has no such flag and passes
/// `false`, `volume rewrite` passes its own.
/// `full_confirm` is `--full-confirm` (resume: its one home; the
/// [`ResumeAsk`] derives from it). `assume_yes` answers
/// `host_check::preflight`'s question and nothing else (resume asks it too
/// since ADR-0012 item 346). `compact_write`
/// reads all but `force`, which it clears.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteFlags {
    pub force: bool,
    pub allow_missing_escrow: bool,
    pub prewrite_hash: bool,
    pub full_confirm: bool,
    pub assume_yes: bool,
}

/// `volume init`'s two cartridge flags, as one typed field. Named members,
/// so a call cannot swap them by position. Both may be given together:
/// `binding::plan_first_barcode` refuses a disagreement in its own words, so
/// this is a struct, not an either/or. Nothing here validates: every refusal
/// stays where it fires.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CartridgeNaming<'r> {
    /// `--cartridge`: a registered cartridge, by barcode or chip serial, to
    /// bind to when the chip's serial matches no row (or none is readable).
    pub cartridge: Option<&'r str>,
    /// `--barcode`: the sticker a cartridge being registered (or one wearing
    /// its chip serial as a placeholder) takes; `None` gives it the volume's
    /// label (ADR-0012 item 219).
    pub barcode: Option<&'r str>,
}

/// `volume init <label>`.
#[derive(Debug, Clone, Copy)]
pub struct InitRequest<'r> {
    pub label: &'r str,
    /// Init reads `force` only.
    pub flags: WriteFlags,
    /// `--generation <GEN>`: the operator's declaration of the loaded
    /// medium's generation. Only consulted when nothing could be detected;
    /// an error when it contradicts a detected density code.
    pub generation: Option<&'r str>,
    pub cartridge: CartridgeNaming<'r>,
}

impl<'r> InitRequest<'r> {
    /// No flag, no generation, no cartridge named.
    pub fn new(label: &'r str) -> Self {
        InitRequest {
            label,
            flags: WriteFlags::default(),
            generation: None,
            cartridge: CartridgeNaming::default(),
        }
    }
}

/// `volume write <label>`.
#[derive(Debug, Clone)]
pub struct WriteRequest<'r> {
    pub label: &'r str,
    /// Write reads all five.
    pub flags: WriteFlags,
    /// The staged sets the write takes, and where its tape goes after.
    pub scope: WriteScope,
}

impl<'r> WriteRequest<'r> {
    /// Every staged set, moved nowhere ([`StagedScope::Every`]).
    pub fn new(label: &'r str, flags: WriteFlags) -> Self {
        WriteRequest {
            label,
            flags,
            scope: StagedScope::Every.into(),
        }
    }

    /// This request, writing `scope` (a [`WriteScope`], a [`StagedScope`]
    /// or an `Option`, by their own conversions).
    pub fn scoped(self, scope: impl Into<WriteScope>) -> Self {
        WriteRequest {
            scope: scope.into(),
            ..self
        }
    }
}

/// `volume resume <label>`.
#[derive(Debug, Clone)]
pub struct ResumeRequest<'r> {
    pub label: &'r str,
    /// Resume reads `allow_missing_escrow`, `prewrite_hash`, `full_confirm`
    /// and `assume_yes` only.
    pub flags: WriteFlags,
    /// `--move-to`, as typed.
    pub move_to: Option<String>,
    /// `--keep-staging`.
    pub keep_staging: bool,
}

impl<'r> ResumeRequest<'r> {
    /// No `--move-to`, no `--keep-staging`.
    pub fn new(label: &'r str, flags: WriteFlags) -> Self {
        ResumeRequest {
            label,
            flags,
            move_to: None,
            keep_staging: false,
        }
    }

    /// What `volume resume` was told on its own command line.
    pub(crate) fn asked(&self) -> ResumeAsk {
        ResumeAsk {
            full_confirm: self.flags.full_confirm,
            move_to: self.move_to.clone(),
            keep_staging: self.keep_staging,
        }
    }
}

/// The drive a write-family command addresses, and its two adapters
/// (ADR-0006): the device itself ([`WriteDrive::device`]), or a [`Store`]
/// standing in for it ([`WriteDrive::over`]).
///
/// The store replaces only the tape device's open. The backend, the
/// empty-drive probe, the MAM read, the drive identity and the sweep still
/// address `device` under both adapters, unless a test seam is set. The
/// opened store is never held here: it stays inside the command's body, so
/// it closes before the contact's sweep.
pub struct WriteDrive<'c, 's> {
    device: &'s str,
    block_size: usize,
    store: ContactStore<'s>,
    /// Unopened: it carries the test seams only. The entry point's contact
    /// runner opens it at the MAM read.
    seams: ContactSlot<'c>,
}

impl<'c, 's> WriteDrive<'c, 's> {
    /// Production: the tape device at `device`, written in `block_size`
    /// blocks.
    pub fn device(device: &'s str, block_size: usize) -> Self {
        WriteDrive {
            device,
            block_size,
            store: ContactStore::Device,
            seams: ContactSlot::empty(),
        }
    }

    /// `store` (a `MemStore`, or a proof's wrapping store) stands in for the
    /// tape device's open; everything else still addresses `device`.
    pub fn over(device: &'s str, block_size: usize, store: &'s mut dyn Store) -> Self {
        WriteDrive {
            device,
            block_size,
            store: ContactStore::Injected(store),
            seams: ContactSlot::empty(),
        }
    }

    /// Test seam: see [`ContactSlot::with_drive_identity`]. Production never
    /// calls it.
    pub fn with_drive_identity(self, identity: DriveIdentity) -> Self {
        WriteDrive {
            seams: self.seams.with_drive_identity(identity),
            ..self
        }
    }

    /// Test seam: see [`ContactSlot::with_log_source`]. Production never
    /// calls it.
    pub fn with_log_source(self, source: &'c RefCell<dyn LogSource + 'c>) -> Self {
        WriteDrive {
            seams: self.seams.with_log_source(source),
            ..self
        }
    }

    /// Test seam: see [`ContactSlot::with_sysfs_root`]. Production never
    /// calls it.
    pub fn with_sysfs_root(self, root: &'c Path) -> Self {
        WriteDrive {
            seams: self.seams.with_sysfs_root(root),
            ..self
        }
    }

    /// The device, the block size, the store adapter and the unopened slot.
    pub(crate) fn into_parts(self) -> (&'s str, usize, ContactStore<'s>, ContactSlot<'c>) {
        (self.device, self.block_size, self.store, self.seams)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The old `volume_resume` mapping: told nothing but `--full-confirm`;
    /// and the CLI's, told all three.
    #[test]
    fn a_resume_request_asks_what_resume_was_asked() {
        for x in [false, true] {
            let req = ResumeRequest::new(
                "L",
                WriteFlags {
                    full_confirm: x,
                    ..WriteFlags::default()
                },
            );
            assert_eq!(
                req.asked(),
                ResumeAsk {
                    full_confirm: x,
                    ..ResumeAsk::default()
                }
            );
            let req = ResumeRequest {
                move_to: Some(" vault ".to_string()),
                keep_staging: true,
                ..req
            };
            assert_eq!(
                req.asked(),
                ResumeAsk {
                    full_confirm: x,
                    move_to: Some(" vault ".to_string()),
                    keep_staging: true,
                }
            );
        }
    }

    #[test]
    fn a_bare_write_request_takes_every_staged_set_and_moves_nothing() {
        let req = WriteRequest::new("L", WriteFlags::default());
        assert_eq!(req.scope, WriteScope::from(StagedScope::Every));
        let req = req.scoped(None::<&[i64]>);
        assert_eq!(req.scope, WriteScope::from(StagedScope::Every));
    }
}
