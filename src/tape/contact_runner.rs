//! The contact runner (ADR-0012 item 343, candidate 7): what every contact
//! between a drive and a cartridge does around its command's own work —
//! the open at the MAM read, the journal of that read, the one
//! post-command health sweep and its record, the phase timings. A read
//! path's drive opens here too ([`ReadCheck`]): the no-medium check, the
//! pre-store MAM read and the read-only store, in that order, and the site
//! its contact opens from.
//!
//! The health sweep itself is [`sweep`], moved here from `volume/write.rs`
//! to sit beside the contact it reads for ([`crate::tape::contact`]).
//!
//! **The one exception: `drive poll`** (issue #650 D9, ADR-0012 item 345).
//! Every other contact takes one post-command sweep through this runner;
//! an inert one (its row could not be written) still sweeps, with
//! `contact_id` NULL. Poll's sweep is not post-command, it IS the command
//! ([`OpenContact::end_with_the_sweep_as_work`]), and its inert contact
//! takes none: page 0x2E is read-to-clear, so a read with no contact row to
//! journal it against would destroy the alerts it exists to catch. This is
//! by design and is the runner's only contact that may end unswept.

mod sweep;

use rusqlite::Connection;

use crate::config::{Config, LtoBackendConfig};
use crate::db::busy::BusyPolicy;
use crate::db::phase_timings;
use crate::error::Result;
use crate::progress;
use crate::store::TapeStore;
use crate::tape::contact::{self, ContactGuard, ContactSite, ContactSlot, Medium, Operation};
use crate::tape::log_pages::LogSource;
use crate::tape::mam::MamInfo;
use crate::tape::mam_journal::MamReads;
use crate::tape::media_detect::Detected;

use sweep::{collect_health_best_effort, HealthProbe};
pub(crate) use sweep::{StrictSweep, Swept};

// ── The slot family: init, write, resume, adopt-lost, erase ───────────────

/// Where a slot contact opens: at its own MAM read (ADR-0012 item 343). The
/// command names itself — the runner names no operation of its own, so
/// `tape::contact`'s operation-vocabulary scan still finds each one at the
/// command that makes it.
pub(crate) struct AtRead<'o> {
    pub(crate) config: &'o Config,
    pub(crate) operation: Operation,
    pub(crate) device: &'o str,
    pub(crate) backend: &'o LtoBackendConfig,
    /// The contact ROW's volume at its open: `None` for `volume init` (no
    /// row exists yet; its body records the one it makes) and `cartridge
    /// erase` (whose body records the one it erases).
    pub(crate) volume_id: Option<i64>,
    /// What the contact does with its session's phases once it has ended
    /// (the read, the open and the journal are always its "contact-open"
    /// phase and the sweep its "health-sweep" phase, issue #650 D5):
    /// `volume write` and `volume resume` record theirs against their
    /// volume ([`Timings::VolumeOrDrain`]); `volume init` and `cartridge
    /// erase` drain only their own and record none ([`Timings::DrainOwn`]),
    /// since they also run inside another command's work.
    pub(crate) timings: Timings<'o>,
}

impl<'c> ContactSlot<'c> {
    /// Run a slot contact: the one MAM read, the contact opened from it and
    /// that read journalled, the command's `body` inside the contact, then
    /// the close and the one post-command sweep — on every outcome the body
    /// had, since each of its `?`s returns here — then `after_sweep` and the
    /// timings.
    ///
    /// The order, each step exactly once:
    ///
    /// 1. the "contact-open" phase begins;
    /// 2. `read()`: nothing before it is a contact (a refusal above this
    ///    call leaves no row, no journal and no sweep);
    /// 3. the slot's test seams are taken BEFORE the open (issue #339);
    /// 4. the contact opens on that read, and the read is journalled under
    ///    the operation's own hook ([`Operation::own_read_hook`]);
    /// 5. the phase ends; `body` runs;
    /// 6. the contact closes, worded by [`Ending::of`] (the rule
    ///    [`ContactSlot::finish_result`] has), so its st close counters and
    ///    `closed_at` measure the command, not the sweep (issue #650 D1,
    ///    ADR-0012 item 345: every contact closes, then sweeps);
    /// 7. the "health-sweep" phase around ONE sweep of kind
    ///    [`Operation::reading`], the trigger the operation, naming this
    ///    contact and its volume as the body left it
    ///    ([`ContactGuard::record_volume`]; issue #650 D4: the row and the
    ///    reading never disagree);
    /// 8. `after_sweep(&r, contact id)`;
    /// 9. the phase timings, as `at.timings` says, against that volume.
    ///
    /// The entry point has nothing left to close. Nothing here can fail the
    /// command: only `body`'s result is returned, unchanged. A body that
    /// panics leaves its contact open and unswept (ADR-0013: a command that
    /// is killed takes no sweep).
    pub(crate) fn run<T>(
        &mut self,
        conn: &'c Connection,
        at: AtRead<'_>,
        read: impl FnOnce() -> Detected,
        body: impl FnOnce(&ContactGuard<'c>, &Detected) -> Result<T>,
        after_sweep: impl FnOnce(&Result<T>, Option<i64>),
    ) -> Result<T> {
        let mark = progress::finished_mark();
        let phase = progress::phase("contact-open", None);
        let det = read();
        let injected_identity = self.injected_drive_identity();
        let probe = HealthProbe {
            log_source: self.injected_log_source(),
            identity: injected_identity.as_ref(),
        };
        let guard = self.open(
            conn,
            at.config,
            at.operation,
            at.device,
            at.volume_id,
            Medium::Observed {
                backend: at.backend,
                mam: &det.mam,
            },
        );
        guard.journal_mam(
            at.operation,
            at.operation
                .own_read_hook()
                .expect("a slot contact's operation has its own read hook"),
            &det.capture,
        );
        phase.done();

        let r = body(guard, &det);
        let contact_id = guard.id();
        let volume = guard.volume();
        if let Some(guard) = self.take_opened() {
            let ending = Ending::of(&r);
            guard.finish(ending.outcome, ending.detail.as_deref());
        }

        let phase = progress::phase("health-sweep", None);
        collect_health_best_effort(
            conn,
            at.config,
            at.device,
            volume,
            contact_id,
            None,
            at.operation.reading(),
            at.operation,
            probe,
        );
        phase.done();
        after_sweep(&r, contact_id);
        at.timings.end(conn, volume, mark);
        r
    }
}

// ── Both families ─────────────────────────────────────────────────────────

/// How a contact's close is worded (`cartridge_contacts.outcome` and
/// `detail`).
pub(crate) struct Ending {
    pub(crate) outcome: &'static str,
    pub(crate) detail: Option<String>,
}

impl Ending {
    /// [`ContactGuard::finish_result`]'s rule: `Ok` closes `ok` with no
    /// detail, `Err(e)` closes `failed` with the error's text.
    pub(crate) fn of<T>(r: &Result<T>) -> Ending {
        match r {
            Ok(_) => Ending {
                outcome: contact::OUTCOME_OK,
                detail: None,
            },
            Err(e) => Ending {
                outcome: contact::OUTCOME_FAILED,
                detail: Some(e.to_string()),
            },
        }
    }
}

// ── The site family: every read path, eject, poll ─────────────────────────

/// What a site contact does with its session's phases once it has ended
/// (issue #386). The label is the caller's: a restore records its own as
/// `restore <kind>`, and the one function behind `volume compact-read`,
/// `volume compact` and `volume rewrite` records each under the command its
/// contact is (issue #650 D2).
#[derive(Clone, Copy)]
pub(crate) enum Timings<'w> {
    /// Records nothing and drains nothing: the phases are an enclosing
    /// command's to record (a cartridge swapped in mid-restore).
    None,
    /// Recorded under the label against the contact's volume, or drained
    /// (left in the session log only) when the contact has none — never
    /// left for a later command to record under its own label (issue #650
    /// D3).
    VolumeOrDrain(&'w str),
    /// Always drained: a contact that names no catalog volume.
    Drain,
    /// Only the phases this contact took, from its open on, drained (left
    /// in the session log only); every phase an enclosing command ended
    /// before it is left for that command to record (issue #650 D5).
    /// `volume init` and `cartridge erase` record no phase timings, as
    /// before they took phases: `volume info` heads a volume's latest
    /// session with its first row's operation, so an init's rows would
    /// head the write that follows it (`volume write --init`, `collection
    /// run`, `volume rewrite`). Draining everything there would take that
    /// command's own ended phases with them.
    DrainOwn,
}

impl Timings<'_> {
    /// Do what this says with the session's ended phases, for a contact
    /// whose volume is `volume` and which opened at `mark`
    /// ([`progress::finished_mark`]). Best-effort, like every timing.
    fn end(self, conn: &Connection, volume: Option<i64>, mark: usize) {
        match (self, volume) {
            (Timings::VolumeOrDrain(label), Some(volume_id)) => {
                phase_timings::record_drained(
                    conn,
                    label,
                    phase_timings::Subject::Volume(volume_id),
                );
            }
            (Timings::VolumeOrDrain(_) | Timings::Drain, _) => {
                let _ = progress::drain();
            }
            (Timings::DrainOwn, _) => {
                let _ = progress::drain_from(mark);
            }
            (Timings::None, _) => {}
        }
    }
}

/// A command's part of a site contact besides its body: how the close is
/// worded, what the reading names, and what runs between the close and the
/// sweep and after the sweep. Every method has the default most sites want.
pub(crate) trait Follow<T> {
    /// How the contact closes. Default: [`Ending::of`].
    fn ending(&self, r: &Result<T>) -> Ending {
        Ending::of(r)
    }
    /// `(volume, session)` the `health_logs` row names. Default: the
    /// contact's volume, and no session.
    fn names(&self, _r: &Result<T>, contact_volume: Option<i64>) -> (Option<i64>, Option<i64>) {
        (contact_volume, None)
    }
    /// Runs after the close and before the sweep.
    fn after_close(&mut self, _contact_id: Option<i64>, _r: &mut Result<T>) {}
    /// Runs after the sweep and before the timings.
    fn after_sweep(&mut self, _contact_id: Option<i64>, _swept: Swept, _r: &mut Result<T>) {}
}

/// The site contact with nothing of its own besides its body.
pub(crate) struct Plain;

impl<T> Follow<T> for Plain {}

/// An open site contact. [`OpenContact::end`] consumes it, so a contact is
/// closed once and swept once.
pub(crate) struct OpenContact<'c> {
    guard: ContactGuard<'c>,
    /// Where the session's ended phases stood at the open, for
    /// [`Timings::DrainOwn`].
    mark: usize,
}

impl ContactSite<'_> {
    /// Open the contact this site describes, in the "contact-open" phase
    /// every contact takes (issue #650 D5).
    pub(crate) fn open_contact<'c>(
        &self,
        conn: &'c Connection,
        volume_id: Option<i64>,
    ) -> OpenContact<'c> {
        let mark = progress::finished_mark();
        let phase = progress::phase("contact-open", None);
        let guard = self.open(conn, volume_id);
        phase.done();
        OpenContact { guard, mark }
    }

    /// The one-contact shape: [`open_contact`](ContactSite::open_contact),
    /// `body` inside it, then [`OpenContact::end`]. Returns the body's
    /// result as `follow` left it.
    pub(crate) fn run<'c, T>(
        &self,
        conn: &'c Connection,
        volume_id: Option<i64>,
        timings: Timings<'_>,
        body: impl FnOnce(&ContactGuard<'c>) -> Result<T>,
        follow: &mut dyn Follow<T>,
    ) -> Result<T> {
        let open = self.open_contact(conn, volume_id);
        let mut r = body(open.guard());
        open.end(conn, self, &mut r, follow, timings);
        r
    }
}

impl<'c> OpenContact<'c> {
    pub(crate) fn guard(&self) -> &ContactGuard<'c> {
        &self.guard
    }

    /// The contact's row, `None` for an inert guard.
    pub(crate) fn id(&self) -> Option<i64> {
        self.guard.id()
    }

    /// [`ContactGuard::record_volume`] — the same one UPDATE — which the
    /// guard remembers for the reading and the timings.
    pub(crate) fn record_volume(&self, volume_id: i64) {
        self.guard.record_volume(volume_id);
    }

    /// End the contact, on whatever outcome `r` is. The order, each step
    /// once: the close, worded by `follow.ending`; `follow.after_close`;
    /// \[the "health-sweep" phase around\] ONE sweep of kind
    /// [`Operation::reading`] of the site's operation, the trigger that
    /// operation, naming what `follow.names` says and this contact;
    /// `follow.after_sweep`; the timings. Every contact takes its
    /// "contact-open" and "health-sweep" phases (issue #650 D5). A site contact closes BEFORE its
    /// sweep (the read paths' order since issue #320), as a slot's does
    /// since issue #650 D1.
    ///
    /// `site` must be the site the contact was opened with: its seams
    /// answer the sweep. Nothing here can fail the command.
    pub(crate) fn end<T>(
        self,
        conn: &Connection,
        site: &ContactSite<'_>,
        r: &mut Result<T>,
        follow: &mut dyn Follow<T>,
        timings: Timings<'_>,
    ) {
        let log_source = site.injected_log_source();
        self.end_sweeping(conn, site, r, follow, timings, log_source);
    }

    /// [`end`](OpenContact::end) with the sweep's log pages read from
    /// `log_source` instead of the site's. `drive eject` alone: its test
    /// seam comes from its caller (`EjectProbe::log_source`), and a
    /// `ContactSite` cannot carry it beside the eject's own borrows (the
    /// `RefCell` holding it is invariant in its lifetime). `None` reads the
    /// pages from the drive, as the site's `None` does.
    pub(crate) fn end_with_log_source<'l, T>(
        self,
        conn: &Connection,
        site: &ContactSite<'_>,
        r: &mut Result<T>,
        follow: &mut dyn Follow<T>,
        timings: Timings<'_>,
        log_source: Option<&'l std::cell::RefCell<dyn LogSource + 'l>>,
    ) {
        self.end_sweeping(conn, site, r, follow, timings, log_source);
    }

    fn end_sweeping<'l, T>(
        self,
        conn: &Connection,
        site: &ContactSite<'_>,
        r: &mut Result<T>,
        follow: &mut dyn Follow<T>,
        timings: Timings<'_>,
        log_source: Option<&'l std::cell::RefCell<dyn LogSource + 'l>>,
    ) {
        let contact_id = self.guard.id();
        let volume = self.guard.volume();
        let ending = follow.ending(r);
        self.guard.finish(ending.outcome, ending.detail.as_deref());
        follow.after_close(contact_id, r);
        let (reading_volume, session_id) = follow.names(r, volume);
        let phase = progress::phase("health-sweep", None);
        let swept = collect_health_best_effort(
            conn,
            site.config(),
            site.device(),
            reading_volume,
            contact_id,
            session_id,
            site.operation().reading(),
            site.operation(),
            HealthProbe {
                log_source,
                identity: site.injected_drive_identity(),
            },
        );
        phase.done();
        follow.after_sweep(contact_id, swept, r);
        timings.end(conn, volume, self.mark);
    }
}

// ── A read path's drive: the check, the MAM read, the store, the site ─────

/// A read path's drive, checked: the no-medium check (issue #166, and its
/// probe first, issue #355) taken and its MAM capture held for the contact
/// (issue #297). The ONE way a read path reaches the drive: a store comes
/// only from [`ReadCheck::open`], so no read path can take its MAM read or
/// open its store before the check, or hand its contact a site without its
/// reads ([`ReadDrive::parts`] builds the site; its two ways around,
/// [`ReadDrive::into_store`] and [`ReadCheck::into_reads`], and the bare
/// [`read_site`], are the restore supply's alone, held by
/// `only_the_read_check_opens_a_read_paths_drive`). A refusal here, or
/// anything that ends the command before the contact opens, journals the
/// held reads with no contact, on drop.
///
/// The write family (init, write, resume, erase) reaches the drive through
/// its own probe and `detect` ([`ContactSlot::run`]), not through this.
pub struct ReadCheck<'c, 'a> {
    reads: MamReads<'c>,
    config: &'a Config,
    operation: Operation,
    device: String,
}

impl<'c, 'a> ReadCheck<'c, 'a> {
    /// The drive this check was taken on, the one [`ReadCheck::open`] opens.
    pub(crate) fn device(&self) -> &str {
        &self.device
    }

    /// Refuse a drive that cannot read the loaded medium, or holds none.
    /// LENIENT (ADR-0010's read-path leniency, the DR path of ADR-0005): no
    /// configured backend, or nothing detected, proceeds.
    pub(crate) fn check(
        conn: &'c Connection,
        config: &'a Config,
        operation: Operation,
        device: &str,
    ) -> Result<Self> {
        // Review 17 U1: no node at the device path is a drive that is off,
        // said in one line before the probe, the MAM read and the open. A
        // read path's first touch of the drive is here and nowhere else.
        crate::tape::drive_identity::ensure_drive_answers(device)?;
        let reads = MamReads::new(conn, operation);
        reads.check_read_contact(config, device)?;
        Ok(ReadCheck {
            reads,
            config,
            operation,
            device: device.to_string(),
        })
    }

    /// The pre-store MAM read, then the read-only store (issue #407: a
    /// sealed tape is rightly shelved write-protected). The MAM read comes
    /// first because it opens the device read-only and drops the fd, and the
    /// st driver refuses a second concurrent open. LENIENT: no configured
    /// backend yields no reading, recorded as none (`Medium::NoBackend`).
    ///
    /// The store's open is the "drive-open" phase (issue #386) on every read
    /// path (ADR-0012 item 351, Q49): it waits on the drive's load and
    /// rewind, which is where a slow read path spends its first minute.
    pub(crate) fn open(&self, block_size: usize) -> Result<ReadDrive<'_, 'a>> {
        let observed =
            crate::volume::binding::loaded_medium(self.config, &self.device, &self.reads);
        let phase = progress::phase("drive-open", None);
        let store = TapeStore::open_read(&self.device, block_size)?;
        phase.done();
        Ok(ReadDrive {
            store,
            observed,
            check: self,
        })
    }

    /// The held reads, for a holder that builds its site later itself
    /// through [`read_site`] (the restore supply's `Arrival`, which outlives
    /// this borrow across cartridge swaps).
    pub(crate) fn into_reads(self) -> MamReads<'c> {
        self.reads
    }
}

/// A read path's open drive: the store, the reading the MAM gave before it,
/// and the check whose reads its contact journals.
pub(crate) struct ReadDrive<'r, 'a> {
    store: TapeStore,
    observed: Option<(&'a LtoBackendConfig, MamInfo)>,
    check: &'r ReadCheck<'r, 'r>,
}

impl<'a> ReadDrive<'_, 'a> {
    /// What the pre-store MAM read said, `None` when no backend resolved.
    pub(crate) fn observed(&self) -> Option<&(&'a LtoBackendConfig, MamInfo)> {
        self.observed.as_ref()
    }

    /// The store, and the site its contact opens from: the check's
    /// operation, device and reads, and the MAM read's medium.
    pub(crate) fn parts(&mut self) -> (&mut TapeStore, ContactSite<'_>) {
        let site = read_site(
            self.check.config,
            self.check.operation,
            &self.check.device,
            self.observed.as_ref(),
            Some(&self.check.reads),
        );
        (&mut self.store, site)
    }

    /// The store and the reading, for a holder that keeps the store apart
    /// (the restore supply's `DeviceBay`).
    pub(crate) fn into_store(self) -> (TapeStore, Option<(&'a LtoBackendConfig, MamInfo)>) {
        (self.store, self.observed)
    }
}

/// The site a read path's contact opens from: the medium its pre-store MAM
/// read observed ([`Medium::from_read`]) and the MAM reads it holds, which
/// the contact journals when it opens. `reads` is `None` only for a test's
/// cartridge nothing was read from.
pub(crate) fn read_site<'s>(
    config: &'s Config,
    operation: Operation,
    device: &'s str,
    observed: Option<&'s (&'s LtoBackendConfig, MamInfo)>,
    reads: Option<&'s MamReads<'s>>,
) -> ContactSite<'s> {
    let site = ContactSite::new(
        config,
        operation,
        device,
        Medium::from_read(observed.map(|(b, m)| (*b, m))),
    );
    match reads {
        Some(reads) => site.with_mam_reads(reads),
        None => site,
    }
}

// ── The contact whose sweep is its work: drive poll ───────────────────────

/// A contact whose row could not be written ([`ContactGuard::id`] is
/// `None`): closed, and nothing read.
pub(crate) struct Inert;

impl<'c> OpenContact<'c> {
    /// End a contact whose work IS its sweep (`drive poll`, issue #296), in
    /// this order: refuse, reading nothing, when the contact row was not
    /// written (`Err(Inert)`, the guard closed `failed`); `before`, with the
    /// contact open (the MAM journal); ONE strict sweep of the drive —
    /// `log_source`, or the backend's sg node and its INQUIRY — with the
    /// site's injected identity or the drive's own, every row written under
    /// `policy` and a failure returned, not warned ([`StrictSweep`]); then
    /// `judge`, which words the close from what was recorded; then the
    /// close. There is no second sweep. The sweep is the contact's
    /// "health-sweep" phase, as every contact's is (issue #650 D5), and a
    /// poll names no volume, so its phases are drained at its end, inert
    /// or not ([`Timings::Drain`]).
    ///
    /// The inert refusal is the runner's one documented exception (issue
    /// #650 D9, ADR-0012 item 345; the module doc): every other inert
    /// contact still takes its sweep, but a poll that reads 0x2E with no
    /// row to journal it against clears the alerts and records nothing.
    ///
    /// `log_source` is the caller's, as for
    /// [`end_with_log_source`](OpenContact::end_with_log_source).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn end_with_the_sweep_as_work<'l, R>(
        self,
        conn: &Connection,
        site: &ContactSite<'_>,
        backend: &LtoBackendConfig,
        policy: BusyPolicy,
        log_source: Option<&'l std::cell::RefCell<dyn LogSource + 'l>>,
        before: impl FnOnce(&ContactGuard<'c>),
        judge: impl FnOnce(StrictSweep, &Connection) -> (Ending, R),
    ) -> std::result::Result<R, Inert> {
        let Some(contact_id) = self.guard.id() else {
            self.guard.finish(contact::OUTCOME_FAILED, None);
            Timings::Drain.end(conn, None, self.mark);
            return Err(Inert);
        };
        before(&self.guard);
        let phase = progress::phase("health-sweep", None);
        let strict = sweep::strict_sweep(
            conn,
            policy,
            contact_id,
            site.operation(),
            backend,
            log_source,
            site.injected_drive_identity().cloned(),
        );
        phase.done();
        let (ending, judged) = judge(strict, conn);
        self.guard.finish(ending.outcome, ending.detail.as_deref());
        Timings::Drain.end(conn, None, self.mark);
        Ok(judged)
    }
}

#[cfg(test)]
mod tests {
    use super::sweep::*;
    use crate::config::Config;
    use crate::tape::contact::{self, ContactSite, Medium, Operation};
    use crate::tape::drive_identity;
    use crate::tape::health;
    use crate::tape::mam::MamInfo;
    use rusqlite::{params, Connection};

    /// A device path for tests, as `volume::write`'s tests have it: NOT
    /// `/dev/null` and not `/dev/nstN` — no ungated test may open a device
    /// node, and nothing here opens it.
    const TEST_DEVICE: &str = "/nonexistent/tapectl-contact-test-nst";

    /// Copied from `volume::write`'s tests (ADR-0012 item 343): the site a
    /// `MemStore` test has, with no configured backend.
    fn site(operation: Operation) -> ContactSite<'static> {
        static CFG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
        ContactSite::new(
            CFG.get_or_init(Config::default),
            operation,
            TEST_DEVICE,
            Medium::NoBackend,
        )
    }

    /// Copied from `volume::write`'s tests (ADR-0012 item 343): a site
    /// whose drive DID report a medium serial.
    fn site_observed(operation: Operation, mam: &MamInfo) -> ContactSite<'_> {
        static CFG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
        static BK: std::sync::OnceLock<crate::config::LtoBackendConfig> =
            std::sync::OnceLock::new();
        ContactSite::new(
            CFG.get_or_init(Config::default),
            operation,
            TEST_DEVICE,
            Medium::Observed {
                backend: BK.get_or_init(|| crate::config::LtoBackendConfig {
                    name: "lto0".to_string(),
                    device_tape: TEST_DEVICE.to_string(),
                    device_sg: "/nonexistent/tapectl-contact-test-sg".to_string(),
                    generation: "LTO-6".to_string(),
                    capacity_override: None,
                    fill_ceiling: 0.95,
                    enospc_buffer: "1GiB".to_string(),
                    post_warning_bytes: None,
                }),
                mam,
            },
        )
    }

    /// Copied from `volume::write`'s tests (ADR-0012 item 343).
    fn identity_with_serial(serial: Option<&str>) -> drive_identity::DriveIdentity {
        drive_identity::DriveIdentity {
            serial: serial.map(str::to_string),
            vendor: Some("HP".to_string()),
            model: Some("Ultrium 6-SCSI".to_string()),
            firmware_rev: Some("35GD".to_string()),
        }
    }

    /// A contact on `conn` for the health-recorder tests below, plus a volume
    /// to hang the reading on.
    fn contact_and_volume(conn: &Connection, label: &str) -> (i64, i64) {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
            params![label],
        )
        .unwrap();
        let vid = conn.last_insert_rowid();
        let guard = site(Operation::VolumeWrite).open(conn, Some(vid));
        let cid = guard
            .id()
            .expect("positive control: the contact row exists");
        guard.finish(contact::OUTCOME_OK, None);
        (vid, cid)
    }

    fn drive_of_contact(conn: &Connection, contact_id: i64) -> Option<i64> {
        conn.query_row(
            "SELECT drive_id FROM cartridge_contacts WHERE id = ?1",
            params![contact_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// THE attribution issue #296 exists for, by value: a health reading
    /// names the contact it was taken in, and that contact names the drive
    /// the reading identified. Before this, `record_drive` had no production
    /// caller and `cartridge_contacts.drive_id` was NULL on every real row
    /// (20 of 20 in the pass-1 mhvtl gate).
    ///
    /// Two contacts and two drives, with the reading attributed to the
    /// SECOND of each — so "some contact got some drive" cannot pass for
    /// "this contact got this drive". `collect_health_best_effort` only
    /// WARNS on a failed insert, so the rows are asserted to EXIST, not
    /// inferred from the absence of an error.
    /// Issue #314: a contact now names its drive when it OPENS; the health
    /// path then attaches a drive again, by id. That second write must be
    /// harmless: the same serial upserts to the same `drives` row, so the
    /// contact's `drive_id` is unchanged and no second drive appears. And a
    /// health reading that could NOT identify the drive must not erase the
    /// attribution the open made — `record_health_and_drive` only ever
    /// writes an id, never NULL.
    #[test]
    fn the_health_paths_second_drive_attachment_agrees_with_the_one_at_open() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('HR-OPEN', 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
            [],
        )
        .unwrap();
        let vid = conn.last_insert_rowid();
        let mam = MamInfo::default();
        let at_open = identity_with_serial(Some("HUJ808A5L4"));
        let guard = site_observed(Operation::VolumeWrite, &mam)
            .with_drive_identity(&at_open)
            .open(&conn, Some(vid));
        let cid = guard.id().expect("a live contact");
        guard.finish(contact::OUTCOME_OK, None);
        let opened_with = drive_of_contact(&conn, cid).expect("attributed at open");

        let counters = health::HealthCounters::default();
        let again = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Some((&counters, "raw")),
            identity_with_serial(Some("HUJ808A5L4")),
            "/dev/nst-test",
        );
        assert_eq!(again, Some(opened_with), "same serial, same drives row");
        assert_eq!(drive_of_contact(&conn, cid), Some(opened_with));

        let unidentified = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Some((&counters, "raw")),
            identity_with_serial(None),
            "/dev/nst-test",
        );
        assert_eq!(unidentified, None);
        assert_eq!(
            drive_of_contact(&conn, cid),
            Some(opened_with),
            "a later reading that could not identify the drive leaves the open's attribution"
        );
        let drives: i64 = conn
            .query_row("SELECT COUNT(*) FROM drives", [], |r| r.get(0))
            .unwrap();
        assert_eq!(drives, 1);
    }

    #[test]
    fn a_health_reading_names_its_contact_and_the_contact_names_its_drive() {
        let conn = crate::db::open_memory().unwrap();
        let (_, other_cid) = contact_and_volume(&conn, "HR-OTHER");
        let other_drive =
            drive_identity::upsert(&conn, &identity_with_serial(Some("OTHER_SERIAL")))
                .unwrap()
                .unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HR-THIS");
        assert_ne!(cid, other_cid, "positive control: two distinct contacts");

        let counters = health::HealthCounters {
            total_uncorrected: Some(2),
            tape_alerts: Some(0),
            ..Default::default()
        };
        let drive_id = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Some((&counters, "=== page 0x02 ===\nraw")),
            identity_with_serial(Some("HUJ808A5L4")),
            "/dev/nst-test",
        )
        .expect("an identity with a serial must produce a drive");

        let expected_drive: i64 = conn
            .query_row(
                "SELECT id FROM drives WHERE serial = 'HUJ808A5L4'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(
            expected_drive, other_drive,
            "positive control: two distinct drives"
        );
        assert_eq!(drive_id, expected_drive);
        assert_eq!(
            drive_of_contact(&conn, cid),
            Some(expected_drive),
            "the contact must name the drive this reading identified"
        );
        assert_eq!(
            drive_of_contact(&conn, other_cid),
            None,
            "an unrelated contact must not be touched"
        );

        /// `(volume_id, contact_id, operation, total_uncorrected)`.
        type HealthRow = (Option<i64>, Option<i64>, String, Option<i64>);
        let rows: Vec<HealthRow> = conn
            .prepare("SELECT volume_id, contact_id, operation, total_uncorrected FROM health_logs")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![(Some(vid), Some(cid), "write".to_string(), Some(2))],
            "exactly one health row, naming THIS contact"
        );
    }

    /// `sg_logs` failed: there is no reading, so no health row — but the
    /// drive was still the one contacted, and its identity is read by a
    /// different route, so the contact still gets its drive.
    #[test]
    fn a_failed_collection_still_attaches_the_drive_to_the_contact() {
        let conn = crate::db::open_memory().unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HR-NOLOG");
        let drive_id = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Verify,
            None,
            identity_with_serial(Some("XYZZY_A1")),
            "/dev/nst-test",
        )
        .expect("the identity has a serial");
        assert_eq!(drive_of_contact(&conn, cid), Some(drive_id));
        let health_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            health_rows, 0,
            "no sg_logs output means no reading to record"
        );
    }

    /// A drive that publishes no serial gets no `drives` row (migration
    /// 019's rule) and the contact's `drive_id` stays NULL — unknown by
    /// absence, never guessed. The reading is still recorded and still
    /// names its contact: identity is an addition to the record, never a
    /// precondition for it.
    #[test]
    fn a_drive_with_no_serial_leaves_the_contact_without_a_drive() {
        let conn = crate::db::open_memory().unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HR-NOSERIAL");
        let drive = record_health_and_drive(
            &conn,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Some((&health::HealthCounters::default(), "raw")),
            identity_with_serial(None),
            "/dev/nst-test",
        );
        assert_eq!(drive, None);
        assert_eq!(drive_of_contact(&conn, cid), None);
        let drives: i64 = conn
            .query_row("SELECT COUNT(*) FROM drives", [], |r| r.get(0))
            .unwrap();
        assert_eq!(drives, 0);
        let named: Option<i64> = conn
            .query_row("SELECT contact_id FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(named, Some(cid));
    }

    /// Issue #298, end to end with no hardware: the fixture drive's sweep
    /// through [`record_sweep_and_health`] — the production writer — leaves
    /// one `log_page_journal` row per page, ALL naming this contact and the
    /// command; ONE health row naming the contact, whose `raw_log` still
    /// carries the INQUIRY identity header; and the drive attached. Rows
    /// asserted to EXIST, by value — every write here only warns on failure.
    #[test]
    fn a_health_sweep_journals_every_page_against_its_contact() {
        use crate::tape::log_pages::{self, tests::FixtureSource, tests::LISTED};
        let conn = crate::db::open_memory().unwrap();
        let (_, other_cid) = contact_and_volume(&conn, "HS-OTHER");
        let (vid, cid) = contact_and_volume(&conn, "HS-THIS");
        assert_ne!(cid, other_cid, "positive control: two distinct contacts");
        let header = "    IBM       ULT3580-TD8       2160";

        let drive = record_sweep_and_health(
            &conn,
            HealthSite {
                volume_id: Some(vid),
                contact_id: Some(cid),
                session_id: None,
                reading: health::Reading::Write,
                trigger: Operation::VolumeWrite,
                device_tape: "/dev/nst-fixture",
            },
            &log_pages::sweep(&mut FixtureSource::default()),
            Some(header),
            identity_with_serial(Some("XYZZY_A1")),
        )
        .expect("the identity has a serial");

        let journal: Vec<(u8, Option<i64>, String, i64)> = conn
            .prepare("SELECT page_code, contact_id, trigger, ok FROM log_page_journal ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            journal,
            LISTED
                .iter()
                .map(|p| (*p, Some(cid), "volume write".to_string(), 1))
                .collect::<Vec<_>>(),
            "every listed page, once, against THIS contact, trigger = the command"
        );

        let (contact, operation, raw_log): (Option<i64>, String, String) = conn
            .query_row(
                "SELECT contact_id, operation, raw_log FROM health_logs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(contact, Some(cid));
        assert_eq!(operation, "write", "health_logs keeps the READING kind");
        assert!(raw_log.starts_with(&format!("{header}\n=== page 0x02 ===\n")));
        let id = drive_identity::parse_sg_logs_identity_header(&raw_log)
            .expect("the #295 header route still resolves from raw_log");
        assert_eq!(id.model.as_deref(), Some("ULT3580-TD8"));
        assert_eq!(drive_of_contact(&conn, cid), Some(drive));
        assert_eq!(drive_of_contact(&conn, other_cid), None);
    }

    /// A listed page that fails does not fail the reading: the journal has
    /// its `ok = 0` row, the health row is still written, the drive still
    /// attaches. Positive control: the same page from a working source is
    /// `ok = 1` in the first sweep.
    #[test]
    fn a_failed_listed_page_leaves_an_ok_zero_row_and_the_reading_stands() {
        use crate::tape::log_pages::{self, tests::FixtureSource};
        let conn = crate::db::open_memory().unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HS-FAIL");
        let site = |c| HealthSite {
            volume_id: Some(vid),
            contact_id: Some(c),
            session_id: None,
            reading: health::Reading::Verify,
            trigger: Operation::VolumeVerify,
            device_tape: "/dev/nst-fixture",
        };
        let (_, good_cid) = contact_and_volume(&conn, "HS-GOOD");
        record_sweep_and_health(
            &conn,
            site(good_cid),
            &log_pages::sweep(&mut FixtureSource::default()),
            None,
            identity_with_serial(Some("XYZZY_A1")),
        );
        let mut failing = FixtureSource::default();
        failing.fail.insert(0x17);
        let drive = record_sweep_and_health(
            &conn,
            site(cid),
            &log_pages::sweep(&mut failing),
            None,
            identity_with_serial(Some("XYZZY_A1")),
        );
        let ok_of = |c: i64| -> i64 {
            conn.query_row(
                "SELECT ok FROM log_page_journal WHERE contact_id = ?1 AND page_code = 23",
                params![c],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(ok_of(good_cid), 1, "positive control");
        assert_eq!(ok_of(cid), 0);
        let health_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM health_logs WHERE contact_id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(health_rows, 1, "the reading stands");
        assert_eq!(drive_of_contact(&conn, cid), drive);
        assert!(drive.is_some());
    }

    /// A config with ONE backend whose `device_tape` is `tape` — a real
    /// file, so `config::device_matches` has something to canonicalize.
    fn health_backend_config(tape: &std::path::Path) -> Config {
        let mut config = Config::default();
        config.backends.lto.push(crate::config::LtoBackendConfig {
            name: "by-id-drive".to_string(),
            device_tape: tape.display().to_string(),
            device_sg: "/nonexistent/tapectl-health-backend-sg".to_string(),
            generation: "LTO-6".to_string(),
            capacity_override: None,
            fill_ceiling: 0.95,
            enospc_buffer: "1GiB".to_string(),
            post_warning_bytes: None,
        });
        config
    }

    /// ADR-0012 item 220: a drive that matched no configured
    /// `[[backends.lto]]` entry is a warning only where a write needs the
    /// drive's config, and a debug line on the read and heir paths, which
    /// run without one by design. Spelled out kind by kind, and pinned on
    /// the two sites that report it, so neither goes back to `warn!` alone.
    #[test]
    fn an_unattributed_drive_warns_only_where_a_write_needs_its_config() {
        use crate::tape::health::Reading;
        for (reading, debug) in [
            (Reading::Write, false),
            (Reading::Resume, false),
            (Reading::Init, false),
            (Reading::Erase, false),
            (Reading::Eject, false),
            (Reading::Restore, true),
            (Reading::Verify, true),
        ] {
            assert_eq!(unattributed_is_debug(reading), debug, "{reading:?}");
        }
        // ADR-0012 item 343: the sweep moved to `contact_runner/sweep.rs`
        // and verify sweeps through the runner, so its own site is gone.
        // The whole production tree is read (review round 2's A3), not a
        // list of the files split out of write.rs: `note_unattributed` is
        // `pub(super)` in the sweep, so only the runner can reach it, and the
        // warn! checks below hold of any file.
        let corpus = production_corpus();
        for read in [
            "tape/contact_runner/sweep.rs",
            "tape/contact_runner.rs",
            "volume/write.rs",
            "volume/verify.rs",
        ] {
            assert!(
                corpus.iter().any(|(p, _)| p == read),
                "positive control: {read} was read"
            );
        }
        let prod: String = corpus.iter().map(|(_, code)| format!("{code}\n")).collect();
        assert!(
            prod.contains("fn collect_health_best_effort(")
                && !prod.contains("warn!(\"{unattributed}\");\n            if let Ok(report)")
                && !prod.contains("Err(unattributed) => warn!("),
            "a site reports the unattributed drive with warn! whatever the path"
        );
        assert_eq!(
            prod.matches("note_unattributed(").count(),
            2,
            "the definition and its one site, collect_health_best_effort, which every \
             contact's sweep goes through (verify's included, by the contact runner)"
        );
    }

    /// Issue #313: `--device` spelled BY-ID — the form `CLAUDE.md` tells the
    /// operator to use — must find the backend configured as `/dev/nstN`.
    /// Before the fix the lookup was a raw string compare, so the by-id
    /// spelling silently skipped the whole health block: no sweep, no health
    /// row, no drive. Asserted on the resolved backend's NAME, not merely on
    /// the absence of an error.
    #[test]
    fn a_by_id_device_spelling_finds_its_health_backend() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nst = tmp.path().join("nst-fixture1");
        std::fs::File::create(&nst).unwrap();
        let by_id = tmp.path().join("scsi-XYZZY_A1-nst");
        std::os::unix::fs::symlink(&nst, &by_id).unwrap();
        let config = health_backend_config(&nst);

        // Positive control: the configured spelling itself resolves.
        assert_eq!(
            health_backend(&config, &nst.display().to_string())
                .unwrap()
                .name,
            "by-id-drive"
        );
        let found = health_backend(&config, &by_id.display().to_string())
            .expect("a by-id symlink to the configured node must resolve to its backend");
        assert_eq!(found.name, "by-id-drive");
    }

    /// Issue #431: a backend that declares no `device_sg` and whose node the
    /// kernel cannot name has an EMPTY one, and this lookup (which never
    /// goes through `resolve_device`'s sg check) must say so rather than
    /// hand `sg_logs` an empty device.
    #[test]
    fn a_backend_with_no_sg_node_is_not_swept_and_says_why() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nst = tmp.path().join("nst-fixture1");
        std::fs::File::create(&nst).unwrap();
        let mut config = health_backend_config(&nst);
        let device = nst.display().to_string();
        // Positive control: with an sg node it resolves.
        assert!(health_backend(&config, &device).is_ok());

        config.backends.lto[0].device_sg = String::new();
        let msg = health_backend(&config, &device)
            .expect_err("an empty device_sg must not resolve for a sweep");
        assert!(msg.contains("by-id-drive"), "names the backend: {msg}");
        assert!(msg.contains("device_sg"), "names the field: {msg}");
        assert!(
            msg.contains("not attributed to a drive"),
            "says what was lost: {msg}"
        );
    }

    /// Review 15 #48 (B5a-2): a backend whose `device_sg` is PROVEN to be
    /// another drive (#329's pairing check) is not swept, as
    /// `resolve_device` already promises ("this read records no cartridge
    /// chip, log pages or drive"): the sweep would read another device's
    /// log pages, page 0x2E's read-to-clear TapeAlerts included. A fake
    /// sysfs tree binds the tape node to /dev/sg7; the config names another.
    #[test]
    fn a_mispaired_backend_is_not_swept_and_says_why() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nst = tmp.path().join("nst1");
        std::fs::File::create(&nst).unwrap();
        let config = health_backend_config(&nst);
        let device = nst.display().to_string();
        let root = tmp.path().join("sysfs");
        // Positive control: a tree that proves nothing finds the backend.
        assert!(health_backend_under(&config, &device, &root).is_ok());

        std::fs::create_dir_all(root.join("nst1/device/scsi_generic/sg7")).unwrap();
        let msg = health_backend_under(&config, &device, &root)
            .expect_err("a proven mispairing must not be swept");
        assert!(msg.contains("/dev/sg7"), "names the bound node: {msg}");
        assert!(msg.contains("by-id-drive"), "names the backend: {msg}");
        assert!(
            msg.contains("not attributed to a drive"),
            "says what was lost: {msg}"
        );
    }

    /// The paired negative for #313: a device no backend claims is LOOKED
    /// UP and reported — an `Err` naming the device, which the caller warns
    /// with — distinguishable by construction from a lookup that never ran.
    /// And `collect_health_best_effort` on it records nothing and fails
    /// nothing.
    #[test]
    fn a_device_matching_no_backend_says_so_rather_than_falling_silent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let nst = tmp.path().join("nst1");
        std::fs::File::create(&nst).unwrap();
        let other = tmp.path().join("nst7");
        std::fs::File::create(&other).unwrap();
        let config = health_backend_config(&nst);
        let device = other.display().to_string();

        let msg = health_backend(&config, &device)
            .expect_err("a device naming a different node must not resolve");
        assert!(msg.contains(&device), "the warning names the device: {msg}");
        assert!(
            msg.contains("not attributed to a drive"),
            "the warning says what was lost: {msg}"
        );

        let conn = crate::db::open_memory().unwrap();
        let (vid, cid) = contact_and_volume(&conn, "HB-NONE");
        let swept = collect_health_best_effort(
            &conn,
            &config,
            &device,
            Some(vid),
            Some(cid),
            None,
            health::Reading::Write,
            Operation::VolumeWrite,
            HealthProbe::default(),
        );
        assert_eq!(swept, Swept::Unattributed, "it says it took no sweep");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "no backend, so no reading was taken");
    }

    /// ADR-0012 item 343: the health events moved here from
    /// `volume/write.rs` print the target they always printed. `main`'s
    /// stderr layer and the session-log tee both print an event's target
    /// (no `with_target(false)`), so a target that followed the move would
    /// change every one of these lines. Each event is driven for real, under
    /// a subscriber built as `main`'s is; the positive control is an event
    /// with no target, which shows this module's own.
    #[test]
    fn the_moved_health_events_keep_their_write_rs_target() {
        let conn = crate::db::open_memory().unwrap();
        // A catalog whose two tables are gone: the health row's INSERT and
        // the drive's upsert each fail, and each warns.
        let broken = crate::db::open_memory().unwrap();
        broken
            .execute_batch(
                "ALTER TABLE health_logs RENAME TO health_logs_gone;
                 ALTER TABLE drives RENAME TO drives_gone;",
            )
            .unwrap();
        let counters = health::HealthCounters::default();
        // Through the shared capture (review round 2's A1): a plain
        // `with_default` can hear nothing when another test's thread reaches
        // one of these callsites first.
        let ((), text) = crate::progress::heard::events_during(
            tracing_subscriber::filter::LevelFilter::DEBUG,
            || {
                note_unattributed(health::Reading::Write, "R16-unattributed-warn");
                note_unattributed(health::Reading::Restore, "R16-unattributed-debug");
                record_health_and_drive(
                    &conn,
                    None,
                    None,
                    None,
                    health::Reading::Write,
                    None,
                    identity_with_serial(None),
                    "R16-no-serial-device",
                );
                record_health_and_drive(
                    &broken,
                    None,
                    None,
                    None,
                    health::Reading::Write,
                    Some((&counters, "raw")),
                    identity_with_serial(Some("R16-SERIAL")),
                    "R16-broken-device",
                );
                tracing::warn!("R16-control");
            },
        );
        let line_of = |needle: &str| -> String {
            text.lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no event says {needle:?}:\n{text}"))
                .to_string()
        };
        for needle in [
            "R16-unattributed-warn",
            "R16-unattributed-debug",
            "device=R16-no-serial-device",
            "health_logs insert failed",
            "drives upsert failed",
        ] {
            let line = line_of(needle);
            assert!(
                line.contains(" tapectl::volume::write: "),
                "{needle}: printed under another target: {line}"
            );
        }
        let control = line_of("R16-control");
        assert!(
            control.contains(" tapectl::tape::contact_runner::tests: "),
            "positive control: an event with no target prints its module: {control}"
        );
    }

    // ── The runner's own tests (ADR-0012 item 343) ───────────────────────

    use super::AtRead;
    use crate::error::{Result, TapectlError};
    use crate::tape::contact::ContactSlot;
    use crate::tape::log_pages::tests::{assert_each_page_read_once, FixtureSource, LISTED};
    use crate::tape::log_pages::LogSource;
    use crate::tape::media_detect::Detected;

    /// The device the runner's contacts are made on: nonexistent, so no
    /// test here can open a device node, and spelled exactly as the one
    /// configured backend's `device_tape`, so the sweep resolves it.
    const RUN_DEVICE: &str = "/nonexistent/tapectl-runner-nst";

    /// A config with one backend claiming [`RUN_DEVICE`].
    fn runner_config() -> Config {
        let mut config = Config::default();
        config.backends.lto.push(crate::config::LtoBackendConfig {
            name: "runner-drive".to_string(),
            device_tape: RUN_DEVICE.to_string(),
            device_sg: "/nonexistent/tapectl-runner-sg".to_string(),
            generation: "LTO-8".to_string(),
            capacity_override: None,
            fill_ceiling: 0.95,
            enospc_buffer: "1GiB".to_string(),
            post_warning_bytes: None,
        });
        config
    }

    /// A chip reading carrying a serial and a load count, as `detect` hands
    /// a slot contact its one read.
    fn chip(load_count: i64) -> Detected {
        Detected {
            generation: Some(crate::media::Generation::Lto8),
            code: Some(0x5e),
            source: crate::tape::media_detect::DetectSource::MamMedium,
            mam: MamInfo {
                serial: Some("RUNNER0001".into()),
                load_count: Some(load_count),
                ..MamInfo::default()
            },
            capture: crate::tape::mam::MamCapture::default(),
        }
    }

    /// A volume row, for a contact (and its timings) to name.
    fn volume(conn: &Connection, label: &str) -> i64 {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES (?1, 'lto', 'runner-drive', 'LTO-8', 12000000000000, 'active')",
            params![label],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// The one new adapter: a fixture drive that, at its FIRST page read —
    /// the moment the sweep begins — notes whether the latest contact was
    /// still open, and whether a marker row an after-close step writes was
    /// already there. That is how the order of the close, the after-close
    /// step and the sweep is asserted on behaviour, not on source text.
    struct ObservingSource<'a> {
        inner: FixtureSource,
        conn: &'a Connection,
        /// `(contact open, marker rows)` at the first page read.
        seen: Option<(bool, i64)>,
    }

    impl<'a> ObservingSource<'a> {
        fn new(conn: &'a Connection) -> Self {
            conn.execute_batch("CREATE TABLE IF NOT EXISTS runner_marker (x INTEGER)")
                .unwrap();
            ObservingSource {
                inner: FixtureSource::default(),
                conn,
                seen: None,
            }
        }
    }

    impl LogSource for ObservingSource<'_> {
        fn device_sg(&self) -> &str {
            self.inner.device_sg()
        }
        fn read_page(&mut self, page: u8) -> (Vec<String>, std::io::Result<std::process::Output>) {
            if self.seen.is_none() {
                let open: bool = self
                    .conn
                    .query_row(
                        "SELECT closed_at IS NULL FROM cartridge_contacts ORDER BY id DESC LIMIT 1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let marked = count(self.conn, "SELECT COUNT(*) FROM runner_marker");
                self.seen = Some((open, marked));
            }
            self.inner.read_page(page)
        }
        fn decode(&mut self, raw: &[u8]) -> std::result::Result<String, String> {
            self.inner.decode(raw)
        }
        fn tool_version(&mut self) -> Option<String> {
            self.inner.tool_version()
        }
    }

    /// The four operations a slot contact is made for.
    const SLOT_OPERATIONS: [Operation; 4] = [
        Operation::VolumeInit,
        Operation::VolumeWrite,
        Operation::VolumeResume,
        Operation::CartridgeErase,
    ];

    fn at<'o>(config: &'o Config, operation: Operation, volume_id: Option<i64>) -> AtRead<'o> {
        AtRead {
            config,
            operation,
            device: RUN_DEVICE,
            backend: &config.backends.lto[0],
            volume_id,
            timings: super::Timings::None,
        }
    }

    /// R1. A slot the command never ran — every refusal above the MAM read
    /// — is no contact: no row, no journal, no sweep, and its closing
    /// hands the refusal back unchanged.
    #[test]
    fn a_slot_never_run_records_no_contact_and_takes_no_sweep() {
        let conn = crate::db::open_memory().unwrap();
        let src = std::cell::RefCell::new(FixtureSource::default());
        let slot = ContactSlot::empty().with_log_source(&src);
        let r: Result<()> = slot.finish_result(Err(TapectlError::Other("refused".into())));
        assert_eq!(r.unwrap_err().to_string(), "refused");
        for table in [
            "cartridge_contacts",
            "mam_journal",
            "log_page_journal",
            "health_logs",
        ] {
            assert_eq!(
                count(&conn, &format!("SELECT COUNT(*) FROM {table}")),
                0,
                "{table}"
            );
        }
        assert!(src.borrow().reads.is_empty(), "the drive was never asked");
    }

    /// R2. For each slot operation: the MAM is read ONCE, and nothing is a
    /// contact before it (no row exists while it runs); the contact opens
    /// on that reading (its `chip_load_count` is the read's); and the read
    /// is journalled once, against that contact, under the command and its
    /// own hook.
    #[test]
    fn a_slot_reads_the_mam_once_and_opens_and_journals_on_that_reading() {
        for op in SLOT_OPERATIONS {
            let conn = crate::db::open_memory().unwrap();
            let config = runner_config();
            let reads = std::cell::Cell::new(0);
            let mut slot = ContactSlot::empty();
            let r = slot.run(
                &conn,
                at(&config, op, None),
                || {
                    reads.set(reads.get() + 1);
                    assert_eq!(
                        count(&conn, "SELECT COUNT(*) FROM cartridge_contacts"),
                        0,
                        "{op:?}: a contact row exists before the MAM read"
                    );
                    chip(41)
                },
                |guard, det| {
                    assert_eq!(det.mam.load_count, Some(41), "the body has the one read");
                    Ok(guard.id())
                },
                |_, _| {},
            );
            let cid = slot.finish_result(r).unwrap().expect("a live contact");
            assert_eq!(reads.get(), 1, "{op:?}: one MAM read");
            let (operation, load): (String, Option<i64>) = conn
                .query_row(
                    "SELECT operation, chip_load_count FROM cartridge_contacts WHERE id = ?1",
                    params![cid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((operation.as_str(), load), (op.as_str(), Some(41)));
            let journal: Vec<(Option<i64>, String, String)> = conn
                .prepare("SELECT contact_id, trigger, hook FROM mam_journal")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(
                journal,
                vec![(
                    Some(cid),
                    op.as_str().to_string(),
                    op.own_read_hook().unwrap().as_str().to_string()
                )],
                "{op:?}: one read, one row, on this contact"
            );
        }
    }

    /// R3. A slot contact is CLOSED and then swept, ONCE, on Ok and on Err
    /// alike (issue #650 D1, ADR-0012 item 345: one order for every
    /// contact, so its st close counters and `closed_at` measure the
    /// command, not the sweep's LOG SENSE commands): at the sweep's first
    /// page read the contact already has its `closed_at`; the runner closed
    /// it, worded by [`Ending::of`] (`finish_result`'s rule), so the entry
    /// point's `finish_result` has nothing left to close and hands the
    /// result back unchanged; each page is read once, and the reading names
    /// the contact.
    #[test]
    fn a_slot_contact_is_closed_then_swept_once_on_ok_and_on_err() {
        for ok in [true, false] {
            let conn = crate::db::open_memory().unwrap();
            let config = runner_config();
            let vid = volume(&conn, "RUN-SWEPT");
            let src = std::cell::RefCell::new(ObservingSource::new(&conn));
            let mut slot = ContactSlot::empty().with_log_source(&src);
            let r = slot.run(
                &conn,
                at(&config, Operation::VolumeWrite, Some(vid)),
                || chip(1),
                |guard, _| {
                    if ok {
                        Ok(guard.id())
                    } else {
                        Err(TapectlError::Other("refused inside the contact".into()))
                    }
                },
                |_, _| {},
            );
            assert_eq!(
                src.borrow().seen.map(|(open, _)| open),
                Some(false),
                "ok={ok}: closed before the sweep"
            );
            assert_each_page_read_once(&src.borrow().inner.reads);
            let (cid, closed, outcome, detail): (i64, bool, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT id, closed_at IS NOT NULL, outcome, detail FROM cartridge_contacts",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert!(closed, "ok={ok}: the runner closed it");
            if ok {
                assert_eq!((outcome.as_deref(), detail), (Some("ok"), None));
            } else {
                assert_eq!(
                    (outcome.as_deref(), detail.as_deref()),
                    (Some("failed"), Some("refused inside the contact"))
                );
            }
            let r = slot.finish_result(r);
            assert_eq!(r.is_ok(), ok, "the result comes back unchanged");
            assert_eq!(
                count(&conn, "SELECT COUNT(*) FROM log_page_journal") as usize,
                LISTED.len(),
                "ok={ok}: one sweep"
            );
            let health: (Option<i64>, Option<i64>, String) = conn
                .query_row(
                    "SELECT contact_id, volume_id, operation FROM health_logs",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(health, (Some(cid), Some(vid), "write".to_string()));
        }
    }

    /// R10 (the slot's half). The slot's injected identity answers both the
    /// open's attribution and the sweep's second attachment: one `drives`
    /// row, the contact naming it before the sweep and after.
    #[test]
    fn the_seams_answer_both_the_open_and_the_sweep() {
        let conn = crate::db::open_memory().unwrap();
        let config = runner_config();
        let src = std::cell::RefCell::new(FixtureSource::default());
        let mut slot = ContactSlot::empty()
            .with_drive_identity(identity_with_serial(Some("RUN-DRIVE-1")))
            .with_log_source(&src);
        let at_open = std::cell::Cell::new(None);
        let r = slot.run(
            &conn,
            at(&config, Operation::VolumeInit, None),
            || chip(1),
            |guard, _| {
                let cid = guard.id().unwrap();
                at_open.set(drive_of_contact(&conn, cid));
                Ok(cid)
            },
            |_, _| {},
        );
        let cid = slot.finish_result(r).unwrap();
        let drive: i64 = conn
            .query_row(
                "SELECT id FROM drives WHERE serial = 'RUN-DRIVE-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at_open.get(), Some(drive), "the open attributed the drive");
        assert_eq!(
            drive_of_contact(&conn, cid),
            Some(drive),
            "the sweep agreed"
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM drives"), 1);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM health_logs") as usize,
            1,
            "positive control: the sweep ran"
        );

        // The site's half: its injected identity (borrowed for the whole
        // contact) answers the open and the sweep alike.
        let conn = crate::db::open_memory().unwrap();
        let identity = identity_with_serial(Some("RUN-DRIVE-2"));
        let mam = MamInfo::default();
        let src = std::cell::RefCell::new(FixtureSource::default());
        let site = ContactSite::new(
            &config,
            Operation::RestoreUnit,
            RUN_DEVICE,
            Medium::Observed {
                backend: &config.backends.lto[0],
                mam: &mam,
            },
        )
        .with_drive_identity(&identity)
        .with_log_source(&src);
        let at_open = std::cell::Cell::new(None);
        let cid = site
            .run(
                &conn,
                None,
                super::Timings::None,
                |guard| {
                    let cid = guard.id().unwrap();
                    at_open.set(drive_of_contact(&conn, cid));
                    Ok(cid)
                },
                &mut super::Plain,
            )
            .unwrap();
        let drive: i64 = conn
            .query_row(
                "SELECT id FROM drives WHERE serial = 'RUN-DRIVE-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at_open.get(), Some(drive), "the open attributed the drive");
        assert_eq!(
            drive_of_contact(&conn, cid),
            Some(drive),
            "the sweep agreed"
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM drives"), 1);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM health_logs"),
            1,
            "positive control: the sweep ran"
        );
    }

    /// R11 (the slot's half). A body that panics leaves its contact open
    /// (`closed_at` NULL) and unswept: a command that is killed takes no
    /// sweep (ADR-0013), and the runner adds no Drop logic of its own.
    #[test]
    fn a_body_that_panics_leaves_its_contact_open_and_unswept() {
        let conn = crate::db::open_memory().unwrap();
        let config = runner_config();
        let src = std::cell::RefCell::new(FixtureSource::default());
        let mut slot = ContactSlot::empty().with_log_source(&src);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            slot.run(
                &conn,
                at(&config, Operation::VolumeWrite, None),
                || chip(1),
                |_, _| -> Result<()> { panic!("killed inside the contact") },
                |_, _| {},
            )
        }));
        assert!(unwound.is_err(), "positive control: the body panicked");
        drop(slot);
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM cartridge_contacts WHERE closed_at IS NULL"
            ),
            1,
            "the contact was opened and never closed"
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM log_page_journal"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM health_logs"), 0);
        assert!(src.borrow().reads.is_empty(), "the drive was never swept");
    }

    /// R17. A slot's after-sweep step (the write's feed ratio) runs after
    /// its contact's close and sweep — this contact's journal rows are there
    /// and it is closed (issue #650 D1) — and before its timings, which are
    /// then recorded under the command's label: the open phase, then the
    /// sweep.
    #[test]
    fn a_slot_runs_its_after_sweep_after_its_close_and_sweep_and_before_its_timings() {
        let conn = crate::db::open_memory().unwrap();
        let config = runner_config();
        let vid = volume(&conn, "RUN-TIMED");
        let _capture = crate::progress::start_capture();
        let src = std::cell::RefCell::new(FixtureSource::default());
        let mut slot = ContactSlot::empty().with_log_source(&src);
        let after = std::cell::Cell::new(false);
        let r = slot.run(
            &conn,
            AtRead {
                timings: super::Timings::VolumeOrDrain("volume write"),
                ..at(&config, Operation::VolumeWrite, Some(vid))
            },
            || chip(1),
            |guard, _| Ok(guard.id()),
            |r, contact_id| {
                assert_eq!(r.as_ref().unwrap(), &contact_id);
                let cid = contact_id.unwrap();
                let journalled: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM log_page_journal WHERE contact_id = ?1",
                        params![cid],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(journalled as usize, LISTED.len(), "after the sweep");
                assert_eq!(
                    count(
                        &conn,
                        "SELECT COUNT(*) FROM cartridge_contacts WHERE closed_at IS NOT NULL"
                    ),
                    1,
                    "after the close"
                );
                assert_eq!(
                    count(&conn, "SELECT COUNT(*) FROM phase_timings"),
                    0,
                    "before the timings"
                );
                after.set(true);
            },
        );
        slot.finish_result(r).unwrap();
        assert!(after.get(), "positive control: the after-sweep step ran");
        let phases: Vec<(String, String)> = crate::db::phase_timings::latest_for_volume(&conn, vid)
            .unwrap()
            .into_iter()
            .map(|p| (p.operation, p.phase))
            .collect();
        assert_eq!(
            phases,
            vec![
                ("volume write".to_string(), "contact-open".to_string()),
                ("volume write".to_string(), "health-sweep".to_string()),
            ]
        );
    }

    use super::{Follow, Plain, Timings};

    /// A read-path site on [`runner_config`], its sweep answered by `src`.
    fn read_site<'a>(
        config: &'a Config,
        operation: Operation,
        src: &'a std::cell::RefCell<dyn LogSource + 'a>,
    ) -> ContactSite<'a> {
        ContactSite::new(config, operation, RUN_DEVICE, Medium::NoBackend).with_log_source(src)
    }

    /// R4. A site contact is CLOSED first and then swept, once, on Ok and on
    /// Err alike (the read paths' order since issue #320): at the sweep's
    /// first page read the contact already has its `closed_at`; each page is
    /// read once; the reading names the contact and its volume, under the
    /// site's operation's kind.
    #[test]
    fn a_site_contact_is_closed_then_swept_once_on_ok_and_on_err() {
        for ok in [true, false] {
            let conn = crate::db::open_memory().unwrap();
            let config = runner_config();
            let vid = volume(&conn, "RUN-SITE");
            let src = std::cell::RefCell::new(ObservingSource::new(&conn));
            let site = read_site(&config, Operation::RestoreUnit, &src);
            let r = site.run(
                &conn,
                Some(vid),
                Timings::None,
                |guard| {
                    if ok {
                        Ok(guard.id())
                    } else {
                        Err(TapectlError::Other("refused in the read".into()))
                    }
                },
                &mut Plain,
            );
            assert_eq!(r.is_ok(), ok);
            assert_eq!(
                src.borrow().seen.map(|(open, _)| open),
                Some(false),
                "ok={ok}: closed before the sweep"
            );
            assert_each_page_read_once(&src.borrow().inner.reads);
            let (cid, outcome, detail): (i64, String, Option<String>) = conn
                .query_row(
                    "SELECT id, outcome, detail FROM cartridge_contacts",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            if ok {
                assert_eq!((outcome.as_str(), detail), ("ok", None));
            } else {
                assert_eq!(
                    (outcome.as_str(), detail.as_deref()),
                    ("failed", Some("refused in the read"))
                );
            }
            let health: (Option<i64>, Option<i64>, String) = conn
                .query_row(
                    "SELECT contact_id, volume_id, operation FROM health_logs",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(health, (Some(cid), Some(vid), "restore".to_string()));
        }
    }

    /// Review 17 IO-1. A TapeAlert flag or an uncorrected error that a
    /// command's own sweep read was journalled and the command said nothing:
    /// a write ended as a clean write on a drive that had just said it was
    /// failing, and on a drive that clears page 0x2E when it is read the
    /// next `drive poll` saw nothing either. The sweep now says what it
    /// found, in ONE line, on stderr and in the session log, for a slot
    /// contact and a site contact alike: the flags by number and name, the
    /// count, and the command that shows the reading. The command's result
    /// is untouched, and a sweep that found neither says nothing.
    #[test]
    fn a_sweep_that_finds_a_drive_alert_says_so_in_one_line() {
        use crate::tape::log_pages::tests::{fixture_bytes_0x2e_raising, fixture_pages};

        let alerting = || {
            let mut source = FixtureSource::default();
            source
                .bytes
                .insert(0x2e, fixture_bytes_0x2e_raising(&[4, 30]));
            let p03 = fixture_pages()
                .into_iter()
                .find(|(p, _, _)| *p == 0x03)
                .unwrap()
                .2
                .replace(
                    "Total uncorrected errors = 0",
                    "Total uncorrected errors = 2",
                );
            assert!(p03.contains("errors = 2"), "fixture edit took");
            source.text.insert(0x03, p03);
            source
        };
        // Each returns what the operator heard, the contact's result having
        // come back `Ok` and its one reading recorded.
        let slot = |source: FixtureSource| {
            let conn = crate::db::open_memory().unwrap();
            let config = runner_config();
            let vid = volume(&conn, "RUN-ALERT");
            let src = std::cell::RefCell::new(source);
            let mut slot = ContactSlot::empty().with_log_source(&src);
            let (r, heard) = crate::progress::heard::during(|| {
                slot.run(
                    &conn,
                    at(&config, Operation::VolumeWrite, Some(vid)),
                    || chip(1),
                    |_, _| Ok(()),
                    |_, _| {},
                )
            });
            slot.finish_result(r).expect("the result is the body's");
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM health_logs"), 1);
            heard
        };
        let site = |source: FixtureSource| {
            let conn = crate::db::open_memory().unwrap();
            let config = runner_config();
            let vid = volume(&conn, "RUN-ALERT");
            let src = std::cell::RefCell::new(source);
            let site = read_site(&config, Operation::RestoreUnit, &src);
            let (r, heard) = crate::progress::heard::during(|| {
                site.run(&conn, Some(vid), Timings::None, |_| Ok(()), &mut Plain)
            });
            r.expect("the result is the body's");
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM health_logs"), 1);
            heard
        };

        for (what, command, heard) in [
            ("slot", "volume write", slot(alerting())),
            ("site", "restore unit", site(alerting())),
        ] {
            let said: Vec<&String> = heard
                .stderr
                .iter()
                .filter(|l| l.contains("TapeAlert") || l.contains("uncorrected"))
                .collect();
            assert_eq!(said.len(), 1, "{what}: one line: {:?}", heard.stderr);
            let line = said[0];
            assert!(line.starts_with("warning: "), "{what}: {line}");
            assert!(
                line.contains("TapeAlert raised: 4 Media, 30 Hardware A"),
                "{what}: the flags by number and name: {line}"
            );
            assert!(
                line.contains("2 uncorrected errors"),
                "{what}: the count: {line}"
            );
            assert!(
                line.contains(command),
                "{what}: the command it ended: {line}"
            );
            assert_eq!(
                heard.count("`tapectl report health`"),
                (1, 1),
                "{what}: the command that shows it, once on stderr and once in the session \
                 log: {:?} / {:?}",
                heard.stderr,
                heard.log
            );
        }

        // Control: the same contacts on a drive that reports nothing.
        for (what, heard) in [
            ("slot", slot(FixtureSource::default())),
            ("site", site(FixtureSource::default())),
        ] {
            assert_eq!(
                (heard.count("TapeAlert"), heard.count("uncorrected")),
                ((0, 0), (0, 0)),
                "{what}: nothing found, nothing said: {:?}",
                heard.stderr
            );
        }

        // One of the two alone is still one line, and names only itself.
        let mut flags_only = FixtureSource::default();
        flags_only
            .bytes
            .insert(0x2e, fixture_bytes_0x2e_raising(&[20]));
        let heard = slot(flags_only);
        assert_eq!(heard.count("TapeAlert raised: 20 "), (1, 1));
        assert_eq!(heard.count("uncorrected"), (0, 0), "{:?}", heard.stderr);
    }

    /// What a site's follow-up saw, for R5 and R9.
    struct Watching<'a> {
        conn: &'a Connection,
        after_close: Option<Option<i64>>,
        after_sweep: Option<(Swept, i64)>,
    }

    impl<'a> Watching<'a> {
        fn new(conn: &'a Connection) -> Self {
            Watching {
                conn,
                after_close: None,
                after_sweep: None,
            }
        }
    }

    impl Follow<()> for Watching<'_> {
        fn after_close(&mut self, contact_id: Option<i64>, _r: &mut Result<()>) {
            assert!(self.after_sweep.is_none(), "after_close runs first");
            self.conn
                .execute("INSERT INTO runner_marker (x) VALUES (1)", [])
                .unwrap();
            self.after_close = Some(contact_id);
        }
        fn after_sweep(&mut self, contact_id: Option<i64>, swept: Swept, _r: &mut Result<()>) {
            let journalled: i64 = self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM log_page_journal WHERE contact_id IS ?1",
                    params![contact_id],
                    |r| r.get(0),
                )
                .unwrap();
            self.after_sweep = Some((swept, journalled));
        }
    }

    /// R5. A site contact's after-close step runs between the close and the
    /// sweep (raw's `restores` row and eject's event carry the close's
    /// time, not one a long sweep later), and its after-sweep step after
    /// the sweep, which it sees.
    #[test]
    fn after_close_runs_between_the_close_and_the_sweep_and_after_sweep_after_it() {
        let conn = crate::db::open_memory().unwrap();
        let config = runner_config();
        let src = std::cell::RefCell::new(ObservingSource::new(&conn));
        let site = read_site(&config, Operation::RestoreRawVolume, &src);
        let mut follow = Watching::new(&conn);
        site.run(&conn, None, Timings::None, |_| Ok(()), &mut follow)
            .unwrap();
        let cid: i64 = conn
            .query_row("SELECT id FROM cartridge_contacts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(follow.after_close, Some(Some(cid)), "after_close named it");
        assert_eq!(
            src.borrow().seen,
            Some((false, 1)),
            "at the sweep: the contact closed and the after-close row written"
        );
        assert_eq!(
            follow.after_sweep,
            Some((Swept::Taken, LISTED.len() as i64)),
            "after_sweep sees this contact's sweep"
        );
    }

    /// R7. The reading names the contact's volume, as opened or as learned
    /// (issue #650 D4: the row and the reading never disagree): a slot's,
    /// as `volume init` records the volume it made and `cartridge erase`
    /// the volume it erases; a site's, as opened or as learned through
    /// `OpenContact::record_volume`; and a follow-up may name a session
    /// (`volume verify`'s).
    #[test]
    fn the_reading_names_the_contacts_volume_as_opened_or_as_learned() {
        let health = |conn: &Connection| -> (Option<i64>, Option<i64>) {
            conn.query_row("SELECT volume_id, session_id FROM health_logs", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
        };
        let contact_volume = |conn: &Connection| -> Option<i64> {
            conn.query_row("SELECT volume_id FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap()
        };
        let config = runner_config();

        // Init: the volume it made, recorded on the contact by its body,
        // is named by the reading too.
        let conn = crate::db::open_memory().unwrap();
        let made = volume(&conn, "RUN-MADE");
        let src = std::cell::RefCell::new(FixtureSource::default());
        let mut slot = ContactSlot::empty().with_log_source(&src);
        let r = slot.run(
            &conn,
            at(&config, Operation::VolumeInit, None),
            || chip(1),
            |guard, _| {
                guard.record_volume(made);
                Ok(made)
            },
            |_, _| {},
        );
        slot.finish_result(r).unwrap();
        assert_eq!(
            (contact_volume(&conn), health(&conn)),
            (Some(made), (Some(made), None))
        );

        // Erase: the volume it stamps on the contact, named by the reading
        // too.
        let conn = crate::db::open_memory().unwrap();
        let erased = volume(&conn, "RUN-ERASED");
        let src = std::cell::RefCell::new(FixtureSource::default());
        let mut slot = ContactSlot::empty().with_log_source(&src);
        let r = slot.run(
            &conn,
            at(&config, Operation::CartridgeErase, None),
            || chip(1),
            |guard, _| guard.record_volume_required(erased),
            |_, _| {},
        );
        slot.finish_result(r).unwrap();
        assert_eq!(
            (contact_volume(&conn), health(&conn)),
            (Some(erased), (Some(erased), None))
        );

        // A site: the volume it opened with.
        let conn = crate::db::open_memory().unwrap();
        let named = volume(&conn, "RUN-NAMED");
        let src = std::cell::RefCell::new(FixtureSource::default());
        read_site(&config, Operation::RestoreUnit, &src)
            .run(&conn, Some(named), Timings::None, |_| Ok(()), &mut Plain)
            .unwrap();
        assert_eq!(
            (contact_volume(&conn), health(&conn)),
            (Some(named), (Some(named), None))
        );

        // A site that learns its volume after it opened.
        let conn = crate::db::open_memory().unwrap();
        let learned = volume(&conn, "RUN-LEARNED");
        let src = std::cell::RefCell::new(FixtureSource::default());
        let site = read_site(&config, Operation::RestoreVolume, &src);
        let open = site.open_contact(&conn, None);
        open.record_volume(learned);
        open.end(&conn, &site, &mut Ok(()), &mut Plain, Timings::None);
        assert_eq!(
            (contact_volume(&conn), health(&conn)),
            (Some(learned), (Some(learned), None))
        );

        // A follow-up that names a session.
        struct Session(i64);
        impl Follow<()> for Session {
            fn names(&self, _r: &Result<()>, volume: Option<i64>) -> (Option<i64>, Option<i64>) {
                (volume, Some(self.0))
            }
        }
        let conn = crate::db::open_memory().unwrap();
        let verified = volume(&conn, "RUN-VERIFIED");
        conn.execute(
            "INSERT INTO verification_sessions (volume_id) VALUES (?1)",
            params![verified],
        )
        .unwrap();
        let session = conn.last_insert_rowid();
        let src = std::cell::RefCell::new(FixtureSource::default());
        read_site(&config, Operation::VolumeVerify, &src)
            .run(
                &conn,
                Some(verified),
                Timings::None,
                |_| Ok(()),
                &mut Session(session),
            )
            .unwrap();
        assert_eq!(health(&conn), (Some(verified), Some(session)));
    }

    /// R8. Every site contact takes its "contact-open" and "health-sweep"
    /// phases (issue #650 D5: no shape leaves either out), and its timings
    /// go where they say: recorded under the caller's label against the
    /// contact's volume, drained, left alone for an enclosing command, or
    /// (`DrainOwn`) only the contact's own drained, the phase an enclosing
    /// command ended before it left where it was. (Issue #650 D3
    /// took out the shape that left a volume-less contact's phases on the
    /// thread, read-slices' and compact-read's.)
    #[test]
    fn every_site_contact_takes_both_phases_and_its_timings_decide_where_they_go() {
        let config = runner_config();
        let all = ["outer", "contact-open", "health-sweep"];
        /// (timings, has a volume, rows recorded, phases left after).
        type Case<'w> = (Timings<'w>, bool, &'w [&'w str], &'w [&'w str]);
        let cases: [Case<'_>; 6] = [
            (Timings::VolumeOrDrain("L"), true, &all, &[]),
            (Timings::VolumeOrDrain("L"), false, &[], &[]),
            (Timings::Drain, true, &[], &[]),
            (Timings::None, true, &[], &all),
            (Timings::DrainOwn, true, &[], &["outer"]),
            (Timings::DrainOwn, false, &[], &["outer"]),
        ];
        for (i, (timings, has_volume, recorded, left)) in cases.into_iter().enumerate() {
            let conn = crate::db::open_memory().unwrap();
            let _capture = crate::progress::start_capture();
            let vid = volume(&conn, "RUN-PHASES");
            // A phase an enclosing command ended before this contact.
            crate::progress::phase("outer", None).done();
            let src = std::cell::RefCell::new(FixtureSource::default());
            read_site(&config, Operation::VolumeReadSlices, &src)
                .run(
                    &conn,
                    has_volume.then_some(vid),
                    timings,
                    |_| Ok(()),
                    &mut Plain,
                )
                .unwrap();
            let rows: Vec<(String, String)> =
                crate::db::phase_timings::latest_for_volume(&conn, vid)
                    .unwrap()
                    .into_iter()
                    .map(|p| (p.operation, p.phase))
                    .collect();
            assert_eq!(
                rows,
                recorded
                    .iter()
                    .map(|p| ("L".to_string(), p.to_string()))
                    .collect::<Vec<_>>(),
                "case {i}: recorded"
            );
            let still: Vec<String> = crate::progress::drain()
                .into_iter()
                .map(|p| p.phase)
                .collect();
            assert_eq!(still, left.to_vec(), "case {i}: left undrained");
        }
    }

    /// R9. A device no configured backend claims takes no sweep and records
    /// no reading, and the follow-up is told so (`volume verify` says it on
    /// its report); the same contact on a configured device is `Taken`.
    #[test]
    fn an_unattributed_contact_reaches_after_sweep_as_unattributed_and_records_no_reading() {
        for (config, swept, readings) in [
            (Config::default(), Swept::Unattributed, 0),
            (runner_config(), Swept::Taken, 1),
        ] {
            let conn = crate::db::open_memory().unwrap();
            let src = std::cell::RefCell::new(ObservingSource::new(&conn));
            let mut follow = Watching::new(&conn);
            read_site(&config, Operation::VolumeVerify, &src)
                .run(&conn, None, Timings::None, |_| Ok(()), &mut follow)
                .unwrap();
            assert_eq!(follow.after_sweep.map(|(s, _)| s), Some(swept));
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM health_logs"), readings);
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM cartridge_contacts WHERE closed_at IS NOT NULL"
                ),
                1,
                "the contact closed either way"
            );
        }
    }

    /// R6. Every operation's contact is swept under its own trigger (the
    /// operation, `log_page_journal.trigger`) and its own kind of reading
    /// ([`Operation::reading`], `health_logs.operation`), whichever family
    /// runs it: the four slot operations through `ContactSlot::run`, every
    /// other through a site. `drive poll` takes its sweep as its work
    /// (issue #296), not through this, and is left out.
    #[test]
    fn every_operation_sweeps_under_its_own_reading_and_trigger() {
        let config = runner_config();
        let mut swept = 0;
        for &op in Operation::ALL {
            if op == Operation::DrivePoll {
                continue;
            }
            let conn = crate::db::open_memory().unwrap();
            let src = std::cell::RefCell::new(FixtureSource::default());
            if op.own_read_hook().is_some() {
                let mut slot = ContactSlot::empty().with_log_source(&src);
                let r = slot.run(
                    &conn,
                    at(&config, op, None),
                    || chip(1),
                    |_, _| Ok(()),
                    |_, _| {},
                );
                slot.finish_result(r).unwrap();
            } else {
                read_site(&config, op, &src)
                    .run(&conn, None, Timings::None, |_| Ok(()), &mut Plain)
                    .unwrap();
            }
            let triggers: Vec<String> = {
                let mut stmt = conn
                    .prepare("SELECT DISTINCT trigger FROM log_page_journal")
                    .unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            };
            assert_eq!(triggers, vec![op.as_str().to_string()], "{op:?}");
            let reading: String = conn
                .query_row("SELECT operation FROM health_logs", [], |r| r.get(0))
                .unwrap_or_else(|e| panic!("{op:?}: one reading: {e}"));
            assert_eq!(reading, op.reading().as_str(), "{op:?}");
            swept += 1;
        }
        assert_eq!(
            swept,
            Operation::ALL.len() - 1,
            "positive control: every operation but drive poll was swept"
        );
    }

    /// R12. A poll contact whose row could not be written is refused at
    /// once (`Inert`): nothing is read from the drive, nothing journalled
    /// or recorded, and neither the MAM journal step nor the judgement runs
    /// — 0x2E may not survive its read, and a read now would land on no
    /// contact. Positive control: the same contact on a catalog that takes
    /// it reads every page once and is closed as judged.
    #[test]
    fn an_inert_poll_contact_is_closed_failed_and_reads_nothing() {
        let config = runner_config();
        let backend = &config.backends.lto[0];
        let policy = crate::db::busy::BusyPolicy::DEFAULT;
        for refuse in [true, false] {
            let conn = crate::db::open_memory().unwrap();
            if refuse {
                conn.execute_batch(
                    "CREATE TRIGGER runner_refuses BEFORE INSERT ON cartridge_contacts
                     BEGIN SELECT RAISE(ABORT, 'the catalog refuses the contact'); END;",
                )
                .unwrap();
            }
            let src = std::cell::RefCell::new(FixtureSource::default());
            let identity = identity_with_serial(Some("RUN-POLL"));
            let site =
                ContactSite::new(&config, Operation::DrivePoll, RUN_DEVICE, Medium::NoBackend)
                    .with_drive_identity(&identity);
            let open = site.open_contact(&conn, None);
            let (before, judged) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let r = open.end_with_the_sweep_as_work(
                &conn,
                &site,
                backend,
                policy,
                Some(&src),
                |_| before.set(before.get() + 1),
                |strict, _| {
                    judged.set(judged.get() + 1);
                    assert!(strict.unrecorded.is_empty(), "{:?}", strict.unrecorded);
                    (
                        super::Ending {
                            outcome: contact::OUTCOME_OK,
                            detail: Some("judged".to_string()),
                        },
                        strict.contact_id,
                    )
                },
            );
            let pages: usize = src.borrow().reads.values().sum();
            if refuse {
                assert!(matches!(r, Err(super::Inert)));
                assert_eq!((before.get(), judged.get(), pages), (0, 0, 0));
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridge_contacts"), 0);
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM log_page_journal"), 0);
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM health_logs"), 0);
            } else {
                let cid = r.ok().expect("a recorded contact is swept");
                assert_eq!((before.get(), judged.get()), (1, 1));
                assert_each_page_read_once(&src.borrow().reads);
                let (outcome, detail): (String, String) = conn
                    .query_row(
                        "SELECT outcome, detail FROM cartridge_contacts WHERE id = ?1",
                        [cid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!((outcome.as_str(), detail.as_str()), ("ok", "judged"));
                let (trigger, reading): (String, String) = conn
                    .query_row(
                        "SELECT (SELECT DISTINCT trigger FROM log_page_journal),
                                (SELECT operation FROM health_logs WHERE contact_id = ?1)",
                        [cid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!((trigger.as_str(), reading.as_str()), ("drive poll", "poll"));
            }
        }
    }

    /// The production half of a source file for the scans below: every
    /// `#[cfg(test)]` module dropped, whatever its name or visibility and
    /// wherever it stands (issue #654, the shared cut), comment lines
    /// dropped (a doc may name what it describes).
    fn production_half(src: &str) -> String {
        crate::source_walk::production_text(src)
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The calls only the contact runner may make: the sweep and the health
    /// record, the site's open and the slot's open.
    const RUNNER_ONLY: &[&str] = &[
        "log_pages::sweep(",
        "log_pages::record_sweep(",
        "health::record(",
        "health::record_with_policy(",
        "site.open(",
        "ContactSite::open(",
        ".open(conn",
        "ContactSlot::open(",
        "slot.open(",
        "contact.open(",
    ];

    /// A guard's raw open and its close: only the runner and the guard's
    /// definer, `tape/contact.rs` (whose `ContactSite::open` and
    /// `ContactSlot::open` open the guard, and whose `finish_result`s close
    /// it), may spell these. Since issue #650 D1 the slot family's close is
    /// the runner's too (`ContactSlot::run` closes, then sweeps), so no
    /// entry point spells `finish_result(` either.
    const GUARD_ONLY: &[&str] = &[
        "ContactGuard::open",
        "open_with_identity(",
        "open_full(",
        ".finish(contact::OUTCOME",
        ".finish(crate::tape::contact::OUTCOME",
        ".finish(OUTCOME_",
        "finish_result(",
    ];

    /// `file: needle` for every runner-only call outside the runner's two
    /// files in `corpus` (`(path relative to src, production half)`), and
    /// every guard-only call outside those and `tape/contact.rs`.
    fn stray_callers(corpus: &[(String, String)]) -> Vec<String> {
        let mut stray = Vec::new();
        for (path, prod) in corpus {
            if path == "tape/contact_runner.rs" || path.starts_with("tape/contact_runner/") {
                continue;
            }
            for needle in RUNNER_ONLY {
                if prod.contains(needle) {
                    stray.push(format!("{path}: {needle}"));
                }
            }
            if path == "tape/contact.rs" {
                continue;
            }
            for needle in GUARD_ONLY {
                if prod.contains(needle) {
                    stray.push(format!("{path}: {needle}"));
                }
            }
        }
        stray
    }

    /// Every production `.rs` file under `src`, as `(path relative to src,
    /// production half)`: the shared walk's (issue #654), so the files only
    /// `#[cfg(test)]` reaches (whole test modules, declared from their
    /// parent) are skipped and a new file is read without a list edit
    /// (review round 2's A3), with comment lines dropped as
    /// [`production_half`] drops them.
    fn production_corpus() -> Vec<(String, String)> {
        crate::source_walk::production_sources()
            .into_iter()
            .map(|(path, prod)| {
                let code = prod
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .collect::<Vec<_>>()
                    .join("\n");
                (path, code)
            })
            .collect()
    }

    /// R13 (ADR-0012 item 343). Only the contact runner opens a contact,
    /// sweeps the drive and records its health: no production code outside
    /// `tape/contact_runner.rs` and `tape/contact_runner/` calls the
    /// log-page sweep, the health record, a site's open or a slot's open;
    /// and nothing outside those and the guard's definer, `tape/contact.rs`,
    /// opens a guard raw or closes one (`ContactSite::open`,
    /// `ContactSlot::open` and `ContactGuard::open` stay `pub` library API,
    /// which src tests call; this holds production). A command reaches a
    /// contact through `ContactSlot::run`, `ContactSite::open_contact`/`run`
    /// and `OpenContact::end`, which close it once and then sweep it once
    /// (issue #650 D1: the slot family too, whose entry points close
    /// nothing).
    #[test]
    fn only_the_contact_runner_opens_closes_and_sweeps() {
        // The cut, both spellings, each on a file that has it.
        for (file, src) in [
            ("tape/contact.rs", include_str!("contact.rs")),
            ("volume/write.rs", include_str!("../volume/write.rs")),
        ] {
            assert!(
                production_half(src).len() < src.len() / 2,
                "positive control: {file}'s test module was cut off"
            );
        }
        assert!(include_str!("contact.rs").contains("#[cfg(test)]\npub(crate) mod tests"));
        assert!(include_str!("../volume/write.rs").contains("#[cfg(test)]\nmod tests"));

        let corpus = production_corpus();
        // Positive control: it read every file, the runner's included, and
        // the needles are live there.
        let runner = |p: &str| {
            corpus
                .iter()
                .find(|(path, _)| path == p)
                .map(|(_, prod)| prod.as_str())
                .unwrap_or_else(|| panic!("positive control: {p} was read"))
        };
        assert!(
            corpus.len() > 100,
            "positive control: {} files",
            corpus.len()
        );
        for p in [
            "volume/write.rs",
            "volume/restore.rs",
            "cli/drive.rs",
            "tape/poll.rs",
        ] {
            runner(p);
        }
        let sweep = runner("tape/contact_runner/sweep.rs");
        for needle in [
            "log_pages::sweep(",
            "log_pages::record_sweep(",
            "health::record(",
            "health::record_with_policy(",
        ] {
            assert!(
                sweep.contains(needle),
                "positive control: the runner calls {needle}"
            );
        }
        let run = runner("tape/contact_runner.rs");
        assert!(
            run.contains("self.open(conn"),
            "positive control: the runner opens"
        );

        // Positive control: whole-file test modules exist and were skipped;
        // the guard's definer was read and holds what it is exempt for; each
        // named entry point's file was read.
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for f in [
            "volume/span_proofs.rs",
            "tape/fake.rs",
            "volume/restore/fixture.rs",
        ] {
            assert!(
                src_dir.join(f).is_file(),
                "positive control: the test-only file {f} exists"
            );
            assert!(
                !corpus.iter().any(|(p, _)| p == f),
                "positive control: the test-only file {f} was skipped"
            );
        }
        let definer = runner("tape/contact.rs");
        for needle in ["ContactGuard::open_full(", "finish_result("] {
            assert!(
                definer.contains(needle),
                "positive control: contact.rs, the definer, spells {needle}"
            );
        }
        runner("volume/erase.rs");

        let stray = stray_callers(&corpus);
        assert!(
            stray.is_empty(),
            "only the contact runner (`tape::contact_runner`) opens a contact or sweeps \
             the drive; reach it through ContactSlot::run, ContactSite::open_contact/run \
             and OpenContact::end:\n{}",
            stray.join("\n")
        );

        // The scan flags a stray caller, in code but not in a comment, and
        // only outside the runner.
        let synthetic = vec![
            (
                "volume/stray.rs".to_string(),
                production_half(
                    "fn f() {\n    // site.open(conn, None) in a comment\n    let g = site.open(conn, None);\n}\n#[cfg(test)]\nmod tests {\n    fn t() { log_pages::sweep(&mut s); }\n}\n",
                ),
            ),
            (
                "tape/contact_runner/sweep.rs".to_string(),
                "log_pages::sweep(&mut s);".to_string(),
            ),
        ];
        assert_eq!(
            stray_callers(&synthetic),
            vec![
                "volume/stray.rs: site.open(".to_string(),
                "volume/stray.rs: .open(conn".to_string()
            ]
        );
        // A raw guard open and its close are flagged outside the definer,
        // an entry point's `finish_result(` among them.
        let guard = |path: &str, prod: &str| (path.to_string(), production_half(prod));
        let synthetic = vec![
            guard(
                "volume/raw_guard.rs",
                "fn g() {\n    let g = ContactGuard::open_with_identity(conn, c, o, d, None, m, None);\n    g.finish(contact::OUTCOME_OK, None);\n    slot.finish_result(r)\n}\n",
            ),
            guard(
                "tape/contact.rs",
                "fn f() {\n    let g = ContactGuard::open_full(conn);\n    guard.finish_result(r);\n    self.finish(OUTCOME_OK, None);\n}\n",
            ),
            guard("volume/erase.rs", "fn e() {\n    contact.finish_result(r)\n}\n"),
            guard("volume/write.rs", "fn w() {\n    slot.finish_result(r)\n}\n"),
        ];
        assert_eq!(
            stray_callers(&synthetic),
            vec![
                "volume/raw_guard.rs: ContactGuard::open".to_string(),
                "volume/raw_guard.rs: open_with_identity(".to_string(),
                "volume/raw_guard.rs: .finish(contact::OUTCOME".to_string(),
                "volume/raw_guard.rs: finish_result(".to_string(),
                "volume/erase.rs: finish_result(".to_string(),
                "volume/write.rs: finish_result(".to_string(),
            ]
        );
    }

    use super::ReadCheck;

    /// The steps of a read path's drive opening, which only [`ReadCheck`]
    /// takes (ADR-0012 item 347, A1), and the one file each other spelling
    /// is the definer's or the write family's: the capture-holding check
    /// (`MamReads::check_read_contact` wraps the bare one), `cartridge
    /// erase`'s read-only stores (a WRITE-family path, behind its own probe;
    /// `erase.rs` pins that order), and the restore supply's ways around
    /// [`ReadDrive::parts`] (its `DeviceBay` keeps the store apart across
    /// cartridge swaps and its `Arrival` builds the site from the held reads
    /// itself). A path that took the check and then built its site without
    /// its reads would journal them with no contact (issue #297), which the
    /// old per-copy count of `with_mam_reads(` caught.
    const READ_OPENER_ONLY: &[(&str, Option<&str>)] = &[
        ("MamReads::new(", None),
        (".check_read_contact(", None),
        (
            "media_detect::check_read_contact(",
            Some("tape/mam_journal.rs"),
        ),
        ("loaded_medium(", None),
        ("TapeStore::open_read(", Some("volume/erase.rs")),
        ("Medium::from_read(", None),
        (".with_mam_reads(", None),
        (".into_store(", Some("volume/restore/supply.rs")),
        (".into_reads(", Some("volume/restore/supply.rs")),
        ("read_site(", Some("volume/restore/supply.rs")),
    ];

    /// `file: needle` for every read-opening step spelled outside the
    /// runner's files and that step's one exempt file.
    fn read_opener_strays(corpus: &[(String, String)]) -> Vec<String> {
        let mut stray = Vec::new();
        for (path, prod) in corpus {
            if path == "tape/contact_runner.rs" || path.starts_with("tape/contact_runner/") {
                continue;
            }
            for (needle, exempt) in READ_OPENER_ONLY {
                if *exempt != Some(path.as_str()) && prod.contains(needle) {
                    stray.push(format!("{path}: {needle}"));
                }
            }
        }
        stray
    }

    /// ADR-0012 item 347, A1: every read path reaches its drive through
    /// [`ReadCheck`] — the no-medium check, then the pre-store MAM read, then
    /// the read-only store, and the site carrying both reads — so no read
    /// path can touch the drive before the check (issue #355: the probe is
    /// the check's first act) or hand its contact a site without its reads
    /// (issue #297). The type holds the order; this holds that nothing else
    /// spells a step, nor a way around [`ReadDrive::parts`] outside the
    /// restore supply. It replaces write.rs's per-copy count and order scans.
    #[test]
    fn only_the_read_check_opens_a_read_paths_drive() {
        let corpus = production_corpus();
        let file = |p: &str| {
            corpus
                .iter()
                .find(|(path, _)| path == p)
                .map(|(_, prod)| prod.as_str())
                .unwrap_or_else(|| panic!("positive control: {p} was read"))
        };
        // Positive control: the owner spells every step, the exempt files
        // their one each, and the callers were read.
        let owner = file("tape/contact_runner.rs");
        for (needle, exempt) in READ_OPENER_ONLY {
            match exempt {
                Some(p) => assert!(file(p).contains(needle), "positive control: {p} {needle}"),
                None => assert!(owner.contains(needle), "positive control: owner {needle}"),
            }
        }
        for p in [
            "cli/volume.rs",
            "cli/restore.rs",
            "cli/catalog.rs",
            "volume/verify.rs",
            "volume/rebuild.rs",
            "volume/rewrite.rs",
            "volume/restore/supply.rs",
        ] {
            assert!(
                file(p).contains("ReadCheck::check(") || file(p).contains(".open(block_size"),
                "positive control: {p} opens its drive through the read check"
            );
        }
        // The owner's order: the check, then the MAM read, then the store.
        // And before the check, whether a drive answers at all (review 17
        // U1): a read path's first touch says "no drive answers" in one
        // line, with no probe warning, MAM read or open before it.
        let at = |needle: &str| owner.find(needle).unwrap();
        assert!(at("drive_identity::ensure_drive_answers(device)?;") < at("MamReads::new("));
        assert!(at("MamReads::new(") < at(".check_read_contact("));
        assert!(at(".check_read_contact(") < at("loaded_medium("));
        assert!(at("loaded_medium(") < at("TapeStore::open_read("));

        let stray = read_opener_strays(&corpus);
        assert!(
            stray.is_empty(),
            "a read path opens its drive through contact_runner::ReadCheck (check, then \
             open, then parts), never by hand:\n{}",
            stray.join("\n")
        );

        // The scan flags a step spelled outside the owner, in code and not in
        // a comment, and not the exempt file's own.
        let synthetic = vec![
            (
                "cli/volume.rs".to_string(),
                production_half(
                    "fn f() {\n    // TapeStore::open_read(d, b) in a comment\n    let s = TapeStore::open_read(&device, b)?;\n}\n",
                ),
            ),
            (
                "volume/erase.rs".to_string(),
                "let s = TapeStore::open_read(device, b)?;".to_string(),
            ),
            (
                "tape/contact_runner.rs".to_string(),
                "reads.check_read_contact(c, d)?;".to_string(),
            ),
            (
                "cli/restore.rs".to_string(),
                "let (s, o) = check.open(b)?.into_store();\n\
                 let site = read_site(config, op, &device, o.as_ref(), None);"
                    .to_string(),
            ),
            (
                "volume/restore/supply.rs".to_string(),
                "let (s, o) = check.open(b, t)?.into_store();\n\
                 Ok(Arrival::read(check.into_reads(), o))"
                    .to_string(),
            ),
        ];
        assert_eq!(
            read_opener_strays(&synthetic),
            vec![
                "cli/volume.rs: TapeStore::open_read(".to_string(),
                "cli/restore.rs: .into_store(".to_string(),
                "cli/restore.rs: read_site(".to_string(),
            ]
        );
    }

    /// `(file, count)` of the write family's store opens
    /// (`TapeStore::open(`, `TapeStore::open_as(`) in `corpus`.
    fn write_store_opens(corpus: &[(String, String)]) -> Vec<(String, usize)> {
        let mut found: Vec<(String, usize)> = corpus
            .iter()
            .map(|(path, prod)| {
                let n = prod.matches("TapeStore::open(").count()
                    + prod.matches("TapeStore::open_as(").count();
                (path.clone(), n)
            })
            .filter(|(_, n)| *n > 0)
            .collect();
        found.sort();
        found
    }

    /// The write side of the order scan [`ReadCheck`] replaced (ADR-0012
    /// item 347, A1): a store opened read-write, or by mode, is a WRITE
    /// path's, behind the write family's own empty-drive probe — `volume
    /// init`, `volume write`, `volume resume` and resume's lost-write
    /// adoption in write.rs (their probe pinned by media_detect's
    /// `every_write_path_probes_for_an_empty_drive_before_detect`), and
    /// `cartridge erase` (pinned in erase.rs). A store opened anywhere else
    /// has no probe in front of it.
    #[test]
    fn only_the_write_family_opens_a_write_store() {
        assert_eq!(
            write_store_opens(&production_corpus()),
            vec![
                ("volume/erase.rs".to_string(), 1),
                ("volume/write.rs".to_string(), 4)
            ],
            "init, write, resume, resume's lost-write adoption, and cartridge erase"
        );
        // The count flags a store opened elsewhere, in code and not in a
        // comment.
        let synthetic = vec![(
            "cli/volume.rs".to_string(),
            production_half(
                "fn f() {\n    // TapeStore::open(d, b, u) in a comment\n    let s = TapeStore::open_as(d, b, m, u)?;\n}\n",
            ),
        )];
        assert_eq!(
            write_store_opens(&synthetic),
            vec![("cli/volume.rs".to_string(), 1)]
        );
    }

    /// ADR-0012 item 351 (Q49): every read path's drive open is its
    /// "drive-open" phase, so a slow load or rewind shows in the session log
    /// and `phase_timings` whichever read command met it. The opener takes no
    /// choice any more; an open that fails still ends its phase, not ok.
    #[test]
    fn every_read_check_open_is_the_drive_open_phase() {
        let logs = tempfile::tempdir().unwrap();
        let config = runner_config();
        let conn = crate::db::open_memory().unwrap();
        let fake = crate::tape::fake::FakeTape::with_files(vec![vec![0u8; 4096]], 4096);
        let session = crate::progress::start_session(
            Some(logs.path()),
            "volume identify",
            crate::progress::Display::Off,
            false,
        );
        let mark = crate::progress::finished_mark();
        {
            let _drive = crate::store::injected::InjectedDrive::install(&fake);
            let check =
                ReadCheck::check(&conn, &config, Operation::VolumeIdentify, RUN_DEVICE).unwrap();
            let _drive = check.open(4096).unwrap();
        }
        let opened: Vec<(String, bool)> = crate::progress::drain_from(mark)
            .into_iter()
            .map(|p| (p.phase, p.ok))
            .collect();
        assert_eq!(opened, vec![("drive-open".to_string(), true)]);

        // The store open refused (no such device): the phase still ends.
        let mark = crate::progress::finished_mark();
        {
            let check =
                ReadCheck::check(&conn, &config, Operation::CatalogRebuild, RUN_DEVICE).unwrap();
            assert!(check.open(4096).is_err());
        }
        let refused: Vec<(String, bool)> = crate::progress::drain_from(mark)
            .into_iter()
            .map(|p| (p.phase, p.ok))
            .collect();
        assert_eq!(refused, vec![("drive-open".to_string(), false)]);
        drop(session);
    }

    /// The opener journals both its MAM reads, check first, against the one
    /// contact its site opens — or, with no contact, when the check drops.
    #[test]
    fn a_read_check_holds_both_reads_for_the_contact_its_drive_opens() {
        let journal = |conn: &Connection| -> Vec<(Option<i64>, String, String)> {
            let mut stmt = conn
                .prepare("SELECT contact_id, trigger, hook FROM mam_journal ORDER BY id")
                .unwrap();
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            rows
        };
        let config = runner_config();
        let hooks = ["check_read_contact", "loaded_medium_serial"];

        let conn = crate::db::open_memory().unwrap();
        let fake = crate::tape::fake::FakeTape::with_files(vec![vec![0u8; 4096]], 4096);
        {
            let _drive = crate::store::injected::InjectedDrive::install(&fake);
            let check = ReadCheck::check(&conn, &config, Operation::VolumeVerify, RUN_DEVICE)
                .expect("no drive answers the probe: proceeds");
            let mut drive = check.open(4096).unwrap();
            assert!(drive.observed().is_some(), "the backend resolved");
            let (_store, site) = drive.parts();
            assert_eq!(site.operation(), Operation::VolumeVerify);
            assert_eq!(site.device(), RUN_DEVICE);
            assert!(journal(&conn).is_empty(), "held until the contact opens");
            let open = site.open_contact(&conn, None);
            let id = open.id();
            assert!(id.is_some());
            assert_eq!(
                journal(&conn),
                hooks
                    .iter()
                    .map(|h| (id, "volume verify".to_string(), h.to_string()))
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(
            fake.opens(),
            vec![crate::store::OpenMode::ReadOnly],
            "one store, read-only (issue #407)"
        );

        // Ended before any contact (here the store open refused: no such
        // device): both reads still journalled, with no contact.
        let conn = crate::db::open_memory().unwrap();
        {
            let check =
                ReadCheck::check(&conn, &config, Operation::CatalogRebuild, RUN_DEVICE).unwrap();
            assert!(check.open(4096).is_err());
        }
        assert_eq!(
            journal(&conn),
            hooks
                .iter()
                .map(|h| (None, "catalog rebuild".to_string(), h.to_string()))
                .collect::<Vec<_>>()
        );
    }

    /// R14 (ADR-0012 item 343). The contact runner names no operation: the
    /// reading, the trigger and a slot's own read hook come from the site's
    /// or the slot's operation (`Operation::reading`, `own_read_hook` and
    /// `as_str`, contact.rs's exhaustive matches), never from a variant
    /// spelled in the runner. So contact.rs's operation-vocabulary scan
    /// stays the one place an operation is named for the record.
    #[test]
    fn the_runner_names_no_operation() {
        const RUNNER: &str = include_str!("contact_runner.rs");
        const SWEEP: &str = include_str!("contact_runner/sweep.rs");
        let runner = production_half(RUNNER);
        assert!(
            runner.len() < RUNNER.len() / 2,
            "positive control: contact_runner.rs's tests were cut off"
        );
        let sweep = production_half(SWEEP);
        let variant = |src: &str| -> Vec<String> {
            src.match_indices("Operation::")
                .filter(|(at, _)| {
                    src[at + "Operation::".len()..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase())
                })
                .map(|(at, _)| src[at..(at + 40).min(src.len())].to_string())
                .collect()
        };
        for (file, prod) in [
            ("contact_runner.rs", &runner),
            ("contact_runner/sweep.rs", &sweep),
        ] {
            assert!(
                prod.contains("Operation"),
                "positive control: {file} was read, and it does take an operation"
            );
            assert_eq!(
                variant(prod),
                Vec::<String>::new(),
                "{file} names an operation"
            );
        }
        // The check catches a spelled variant, and not a method on the type.
        assert_eq!(
            variant("let t = Operation::DrivePoll.as_str(); Operation::ALL;").len(),
            2
        );
        assert!(variant("op.reading(); Operation::reading(op)").is_empty());
    }
}
