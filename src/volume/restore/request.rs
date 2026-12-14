//! What one restore command asks for, as the write family's
//! [`crate::volume::request`] has it (ADR-0012 item 343, candidate 4; the
//! restore half, finding A2 of item 347): `restore unit` and `restore file`
//! take one [`RestoreRequest`] through [`super::restore`], `restore volume`
//! one [`RestoreSetRequest`] through [`super::restore_units`], and both reach
//! the drive through one [`RestoreDrive`], whose two adapters are the drive
//! itself and a [`Store`] standing in for it (ADR-0006).
//!
//! `restore raw-volume` keeps its own entry, [`super::restore_raw_volume`]:
//! it names no unit and reads no catalog, and its CLI opens the store itself.
//!
//! A request is pure data. Building one reads no catalog row, touches no
//! device and prints nothing: every refusal and every message comes from the
//! entry point's body.

use rusqlite::Connection;

use crate::config::Config;
use crate::error::Result;
use crate::store::Store;
use crate::tape::contact::{self, ContactSite, Operation};

use super::supply::{Bay, DeviceBay, FixedBay};
use super::{unit_requests, units_on_volume, RestoreOptions, RestoreTarget, UnitRequest};

/// `restore unit <unit>` or `restore file <unit> <path>`: one unit, the whole
/// of it or one file out of it, through one drive path (issue #306).
#[derive(Debug, Clone)]
pub struct RestoreRequest<'r> {
    pub unit: &'r str,
    /// The whole unit, or one file of it, and the directory it goes to.
    pub target: RestoreTarget<'r>,
    /// `--from`: the volume named. `None`: the tape that is loaded names
    /// itself by its File 0 (issue #435); a dry run, which opens no drive,
    /// previews from the one volume this catalog has holding the unit
    /// ([`super::sole_holder`], ADR-0012 item 220).
    pub from: Option<&'r str>,
    /// `--version`; `None` is the newest on the volume.
    pub version: Option<i64>,
    pub options: RestoreOptions,
    /// Plan and check without the drive (`restore unit --dry-run`).
    pub dry_run: bool,
}

impl<'r> RestoreRequest<'r> {
    /// The whole of `unit` into `dest_dir`, from the loaded tape, its newest
    /// version, no option, for real.
    pub fn unit(unit: &'r str, dest_dir: &'r str) -> Self {
        Self::of(unit, RestoreTarget::Unit { dest_dir })
    }

    /// The one entry `file_path` of `unit` (in the escaped form of §1.5,
    /// ADR-0012 item 297), placed into `dest_dir`; otherwise as
    /// [`RestoreRequest::unit`].
    pub fn file(unit: &'r str, file_path: &'r str, dest_dir: &'r str) -> Self {
        Self::of(
            unit,
            RestoreTarget::File {
                file_path,
                dest_dir,
            },
        )
    }

    fn of(unit: &'r str, target: RestoreTarget<'r>) -> Self {
        RestoreRequest {
            unit,
            target,
            from: None,
            version: None,
            options: RestoreOptions::default(),
            dry_run: false,
        }
    }
}

/// `restore volume`: several units of one volume in one pass over the tape
/// (issue #398).
#[derive(Debug, Clone)]
pub struct RestoreSetRequest<'r> {
    pub units: UnitSet<'r>,
    /// The label. `None`: the tape that is loaded names itself (issue #435),
    /// and a dry run, which opens no drive, is refused.
    pub from: Option<&'r str>,
    pub options: RestoreOptions,
    /// `--fail-fast`: stop at the first unit that fails.
    pub fail_fast: bool,
    /// Plan and check the set without the drive (`--dry-run`).
    pub dry_run: bool,
}

impl<'r> RestoreSetRequest<'r> {
    /// `units` from the loaded tape, no option, every unit tried, for real.
    pub fn new(units: UnitSet<'r>) -> Self {
        RestoreSetRequest {
            units,
            from: None,
            options: RestoreOptions::default(),
            fail_fast: false,
            dry_run: false,
        }
    }
}

/// Which units a [`RestoreSetRequest`] restores.
#[derive(Debug, Clone, Copy)]
pub enum UnitSet<'r> {
    /// Every unit the volume holds, each into `<dest_root>/<name>`
    /// (`restore volume` with no `--unit`, #573): a unit that cannot be
    /// planned is listed as failed, with its reason, and the others are
    /// restored.
    Every { dest_root: &'r str },
    /// The units named (`--unit`), each into `<dest_root>/<name>`; one that
    /// cannot be planned refuses the set.
    Named {
        names: &'r [String],
        dest_root: &'r str,
    },
    /// These units, each with its own version and directory.
    Requests(&'r [UnitRequest]),
}

impl UnitSet<'_> {
    /// The set's [`UnitRequest`]s on the volume `volume_label`, and whether
    /// it is every unit (`plan_set`'s `every_unit`). A named volume builds
    /// them before its drive opens, the loaded tape once File 0 has named it.
    pub(super) fn requests(
        &self,
        conn: &Connection,
        volume_label: &str,
    ) -> Result<(Vec<UnitRequest>, bool)> {
        match *self {
            UnitSet::Every { dest_root } => {
                let names = units_on_volume(conn, volume_label)?;
                Ok((unit_requests(&names, dest_root)?, true))
            }
            UnitSet::Named { names, dest_root } => Ok((unit_requests(names, dest_root)?, false)),
            UnitSet::Requests(requests) => Ok((requests.to_vec(), false)),
        }
    }
}

/// The drive a restore reads, and its two adapters (ADR-0006): the device
/// itself ([`RestoreDrive::device`]), or a [`Store`] standing in for it
/// ([`RestoreDrive::over`]).
pub struct RestoreDrive<'s>(Reach<'s>);

enum Reach<'s> {
    Device {
        device: &'s str,
        block_size: usize,
    },
    Store {
        device: &'s str,
        store: &'s mut dyn Store,
    },
}

impl<'s> RestoreDrive<'s> {
    /// Production: the tape device at `device`, read in `block_size` blocks.
    /// A cartridge of a version held across several can be asked for and
    /// loaded in turn (issue #480).
    pub fn device(device: &'s str, block_size: usize) -> Self {
        RestoreDrive(Reach::Device { device, block_size })
    }

    /// `store` (a `MemStore`, or the files of a recorded tape) stands in for
    /// the drive and its one cartridge: no MAM is read, so the contact, named
    /// `device`, records no backend (`Medium::NoBackend`), and no other
    /// cartridge can be loaded. Everything else is the drive's path,
    /// the checks before the tape included.
    pub fn over(device: &'s str, store: &'s mut dyn Store) -> Self {
        RestoreDrive(Reach::Store { device, store })
    }

    /// Open the drive for `operation` and hand `body` the bay and the
    /// contact site. On the device, the same steps every read path takes, in
    /// the same order: the no-medium check, both MAM reads held for the
    /// contact (issue #297; the st driver refuses a second concurrent open,
    /// so they come first), then the read-only store at BOT (issue #166).
    /// LENIENT: no configured backend, or nothing detected, proceeds with no
    /// read, as on the DR machine with keys and no `drive add` yet
    /// (ADR-0005). One function, so `restore unit`, `restore file` and
    /// `restore volume`, with a label or without, cannot open the drive
    /// several ways.
    pub(super) fn reach<R>(
        self,
        conn: &Connection,
        config: &Config,
        operation: Operation,
        body: impl FnOnce(&mut dyn Bay, ContactSite<'_>) -> Result<R>,
    ) -> Result<R> {
        match self.0 {
            Reach::Device { device, block_size } => {
                let mut bay = DeviceBay {
                    device,
                    block_size,
                    operation,
                    store: None,
                };
                let arrival = bay.load(conn, config)?;
                arrival.with_site(config, operation, device, |site| body(&mut bay, *site))
            }
            Reach::Store { device, store } => body(
                &mut FixedBay(store),
                ContactSite::new(config, operation, device, contact::Medium::NoBackend),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    //! The dry-run rules for a restore that names no volume, which the CLI
    //! used to apply itself before it called in (finding A2): over the
    //! shared short tape (`alpha` whole on it), with a drive path nothing is
    //! at, so a step that reached the drive would be a different error.

    use tempfile::TempDir;

    use super::super::short_tape::{short_tape, LABEL};
    use super::super::{restore, restore_units};
    use super::*;

    const NO_DRIVE: &str = "/nonexistent/tapectl-a2-nst";

    fn contacts(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM cartridge_contacts", [], |r| r.get(0))
            .unwrap()
    }

    /// ADR-0012 item 220: `restore unit --dry-run` with no `--from` previews
    /// from the catalog's one holder of the unit, the same preview as naming
    /// it, and opens no drive.
    #[test]
    fn a_unit_dry_run_with_no_volume_named_previews_from_the_only_holder() {
        let t = short_tape();
        let config = Config::default();
        let dest = TempDir::new().unwrap();
        let dest = dest.path().join("alpha").to_string_lossy().into_owned();
        let dry = |from: Option<&str>| {
            restore(
                &t.conn,
                &t.paths,
                &config,
                &RestoreRequest {
                    from,
                    dry_run: true,
                    ..RestoreRequest::unit("alpha", &dest)
                },
                RestoreDrive::device(NO_DRIVE, 4096),
            )
            .unwrap()
        };
        let named = dry(Some(LABEL));
        let unnamed = dry(None);
        assert!(unnamed.dry_run);
        assert_eq!(unnamed.volume_label, LABEL);
        assert_eq!(
            (unnamed.version, unnamed.slices),
            (named.version, named.slices)
        );
        assert_eq!(contacts(&t.conn), 0, "a dry run opens no drive");
    }

    /// `restore volume --dry-run` with no label is refused, before the drive
    /// (issue #435); with the label it previews (positive control).
    #[test]
    fn a_set_dry_run_with_no_volume_named_is_refused_before_the_drive() {
        let t = short_tape();
        let config = Config::default();
        let dest = TempDir::new().unwrap();
        let dest = dest.path().to_string_lossy().into_owned();
        let dry = |from: Option<&str>| {
            restore_units(
                &t.conn,
                &t.paths,
                &config,
                &RestoreSetRequest {
                    from,
                    dry_run: true,
                    ..RestoreSetRequest::new(UnitSet::Every { dest_root: &dest })
                },
                RestoreDrive::device(NO_DRIVE, 4096),
            )
        };
        let err = dry(None).unwrap_err().to_string();
        assert!(
            err.starts_with(
                "--dry-run is not supported by `tapectl restore volume`: with no volume named"
            ),
            "{err}"
        );
        assert!(dry(Some(LABEL)).unwrap().dry_run);
        assert_eq!(contacts(&t.conn), 0, "a dry run opens no drive");
    }
}
