//! Step 9 of 13, `kit`: Heir Kit.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: `key escrow-kit` into `/var/cache/tapectl/heir-kit` as the service
//! > user, readable by `tapectl-ops`; the kit carries the running static
//! > program; prints what to print and seal
//! >
//! > Done when: a kit of this version exists
//! >
//! > Was: 9
//!
//! The kit is looked for in the folder the answers name (`Resolved::kit_out`),
//! by `setup-service probe-kit DIR`: `ArchiveState::heir_kit` knows the
//! default folder alone.
//!
//! Setup never changes the owner of a kit's folder, and refuses one the
//! service user cannot write (the guarantees ledger's G21). `key escrow-kit`
//! makes the folder 0700 and its catalogue 0600, so the operators' read is an
//! ACL entry added afterwards. The folder's owner adds it, not root: root
//! would follow a link the service user put there.

use super::super::places::{OPS_GROUP, SERVICE_USER};
use super::super::service::{kit_from_json, DirProbe};
use super::super::state::HeirKitFacts;
use super::super::values::CheckedPath;
use super::super::{ServiceSide, SetupError};
use super::locations::{catalog, catalog_now, probe_dir};
use super::{Cx, Step, StepError, StepState};
use crate::crypto::heir_age::KIT_AGE_FILES;
use crate::unit::shell_word;

/// Step 9, `kit`.
pub struct Kit;

/// Why step 9 stopped.
#[derive(Debug, thiserror::Error)]
pub enum KitRefusal {
    /// The folder is, holds or lies in one of tapectl's own.
    #[error(
        "the Heir Kit cannot go in {dir}, which overlaps {what}, {other}: making a kit closes \
         its folder to others. Give --kit-out a folder of its own"
    )]
    FolderNotItsOwn {
        /// The kit's folder.
        dir: String,
        /// Whose folder it overlaps.
        what: String,
        /// That folder.
        other: String,
    },

    /// The folder is not there and the service user cannot make it.
    #[error(
        "the service user cannot make the kit's folder {dir} ({why}), and setup changes no \
         folder's owner. Make it with `{make}` and run this again, or leave --kit-out out"
    )]
    CannotMakeFolder {
        /// The kit's folder.
        dir: String,
        /// What stops it.
        why: String,
        /// The line that makes it.
        make: String,
    },

    /// The folder is there and the service user cannot write in it.
    #[error(
        "the service user cannot write in the kit's folder {dir}, and setup changes no \
         folder's owner. Make a folder in it for the kit with `{make}` and give that one to \
         --kit-out, or leave --kit-out out"
    )]
    FolderNotWritable {
        /// The kit's folder.
        dir: String,
        /// The line that makes a fit one inside it.
        make: String,
    },

    /// Something above the folder keeps the service user out.
    #[error(
        "the service user cannot enter {ancestor}, so it cannot reach the kit's folder {dir}. \
         Let it through with `sudo setfacl -m u:{SERVICE_USER}:x {}` and run this again, or \
         leave --kit-out out",
        shell_word(ancestor)
    )]
    FolderOutOfReach {
        /// The kit's folder.
        dir: String,
        /// The folder that keeps it out.
        ancestor: String,
    },

    /// It, or something above it, is a file.
    #[error("{what} is not a folder, so no Heir Kit can go in {dir}: correct --kit-out")]
    NotAFolder {
        /// The kit's folder.
        dir: String,
        /// The part that is not one.
        what: String,
    },

    /// The folder holds something, and no kit.
    #[error(
        "{dir} holds other files and no Heir Kit, and making a kit there closes the folder to \
         everyone but the service user. Give --kit-out an empty folder, or empty this one"
    )]
    HoldsOtherFiles {
        /// The folder.
        dir: String,
    },

    /// `key escrow-kit` failed.
    #[error(
        "the Heir Kit in {dir} was not finished (the reason is above). Put that right and make \
         it with `{command}`; do not print a sheet from this folder before that succeeds"
    )]
    NotMade {
        /// The folder.
        dir: String,
        /// The line that makes it.
        command: String,
    },
}

/// What the step would do.
#[derive(Debug)]
enum Plan {
    /// Nothing, and why.
    Done(String),
    /// Make the kit, then open it to the operators. The version of the one
    /// it takes the place of, when there is one.
    Make { replaces: Option<String> },
    /// The kit is this version's, and closed to the operators.
    Share,
}

/// The line that makes a folder the service user can put a kit in.
fn make_line(dir: &str) -> String {
    format!(
        "sudo install -d -m 2750 -o {SERVICE_USER} -g {OPS_GROUP} {}",
        shell_word(dir)
    )
}

fn kit_args<'a>(dir: &'a str, age_dir: &'a str) -> [&'a str; 5] {
    ["key", "escrow-kit", dir, "--age-dir", age_dir]
}

/// The operators' read on everything in the kit, given by its owner.
fn share_argv<'a>(dir: &'a str, entry: &'a str) -> [&'a str; 9] {
    [
        "runuser",
        "-u",
        SERVICE_USER,
        "--",
        "setfacl",
        "-R",
        "-m",
        entry,
        dir,
    ]
}

fn ops_entry() -> String {
    format!("g:{OPS_GROUP}:rX")
}

fn age_dir(cx: &Cx) -> String {
    cx.places.lib_dir().to_string_lossy().into_owned()
}

/// Whether `key escrow-kit` writes a file of this name. One that stopped
/// leaves some of them and no program, so no kit is found in the folder: it
/// is made again there.
fn is_kit_file(name: &str) -> bool {
    // A copy it was killed in the middle of.
    let name = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".partial"))
        .unwrap_or(name);
    [
        "COVER.txt",
        "escrow-kit.html",
        "catalog.db.age",
        "RESTORE.sh",
    ]
    .contains(&name)
        || KIT_AGE_FILES.contains(&name)
        || name.starts_with("tapectl-")
}

/// The kit's folder must be no part of another of tapectl's folders, nor
/// hold one: `key escrow-kit` sets its mode. The default lies in the cache
/// folder, which is its place.
fn refuse_overlap(cx: &Cx, dir: &CheckedPath) -> Result<(), StepError> {
    let answers = &cx.answers;
    let config = CheckedPath::new("config", &cx.places.config_dir().to_string_lossy())?;
    let cache = CheckedPath::new("cache", &cx.places.cache_dir().to_string_lossy())?;
    let own = [
        (&answers.state.value, "the state folder"),
        (&answers.logs.value, "the logs folder"),
        (&answers.staging.value, "the staging folder"),
        (&answers.backup_dir.value, "the backup folder"),
        (&answers.rehearse_work.value, "the rehearsal's work folder"),
        (&config, "the config's folder"),
    ];
    let overlaps = own
        .into_iter()
        .find(|(other, _)| dir.is_inside(other) || other.is_inside(dir))
        .or_else(|| cache.is_inside(dir).then_some((&cache, "the cache folder")));
    match overlaps {
        None => Ok(()),
        Some((other, what)) => Err(StepError::refused(KitRefusal::FolderNotItsOwn {
            dir: dir.to_string(),
            what: what.to_string(),
            other: other.to_string(),
        })),
    }
}

/// Refuse a folder the service user cannot make a kit in, before it tries.
/// Nothing is made.
fn refuse_folder(
    cx: &mut Cx,
    dir: &CheckedPath,
    probe: &DirProbe,
    has_kit: bool,
) -> Result<(), StepError> {
    refuse_overlap(cx, dir)?;
    let text = dir.to_string();
    let make = make_line(dir.as_str());
    let refusal = match probe {
        DirProbe::Writable(_) if has_kit => return Ok(()),
        DirProbe::Writable(_) => {
            let argv = ["ls", "-A", "--", dir.as_str()];
            let out = cx
                .host
                .root_look(&argv, "does the kit's folder hold anything")?;
            if out.success() && out.stdout.lines().all(is_kit_file) {
                return Ok(());
            }
            KitRefusal::HoldsOtherFiles { dir: text }
        }
        DirProbe::ReadOnly(_) => KitRefusal::FolderNotWritable {
            // A new folder: the same line on this one would take it over.
            make: make_line(dir.child("--kit-out", "heir-kit")?.as_str()),
            dir: text,
        },
        DirProbe::NotTraversable { ancestor } => KitRefusal::FolderOutOfReach {
            dir: text,
            ancestor: ancestor.display().to_string(),
        },
        DirProbe::NotAFolder { what } => KitRefusal::NotAFolder {
            dir: text,
            what: what.display().to_string(),
        },
        DirProbe::Missing { first_missing } if first_missing != dir.as_path() => {
            KitRefusal::CannotMakeFolder {
                dir: text,
                why: format!(
                    "{} is not there; is its filesystem mounted?",
                    first_missing.display()
                ),
                make,
            }
        }
        DirProbe::Missing { .. } => {
            let parent = dir
                .as_path()
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default();
            if matches!(probe_dir(cx, &parent)?, DirProbe::Writable(_)) {
                return Ok(());
            }
            KitRefusal::CannotMakeFolder {
                dir: text,
                why: format!("it cannot write in {parent}"),
                make,
            }
        }
    };
    Err(StepError::refused(refusal))
}

/// The kit in `dir`, by the program it carries.
fn kit_in(cx: &mut Cx, dir: &CheckedPath) -> Result<Option<HeirKitFacts>, StepError> {
    let out = cx.service_ok(&["setup-service", "probe-kit", dir.as_str()])?;
    kit_from_json(&out).map_err(|e| StepError::from(SetupError::from(e)))
}

/// Whether the kit has its sheet. `key escrow-kit` takes an earlier kit's away
/// before it changes anything else and puts its own in place last, whole, so
/// a kit that was not finished has none.
fn has_sheet(cx: &mut Cx, dir: &CheckedPath) -> Result<bool, StepError> {
    let sheet = dir.child("--kit-out", "COVER.txt")?;
    // `probe-dir` answers for a file too: it is there, and is no folder.
    Ok(matches!(
        probe_dir(cx, sheet.as_str())?,
        DirProbe::NotAFolder { what } if what == sheet.as_path()
    ))
}

/// What is to be done, looked up as the service user.
fn plan(cx: &mut Cx) -> Result<Plan, StepError> {
    let archive = catalog(cx)?;
    // A kit in the folder that this archive's catalog knows nothing of was
    // made for another: one set aside, whose escrow key is not this one's.
    let ours = archive.is_some_and(|facts| facts.heir_kit_made_at.is_some());
    if archive.is_some_and(|facts| !facts.escrow_key) {
        return Ok(Plan::Done(
            "no Heir Kit: this archive has no escrow key, so there is no one to seal a kit to. \
             `tapectl-op key generate --escrow` makes the key; run this again after it"
                .to_string(),
        ));
    }
    let dir = cx.answers.kit_out.value.clone();
    let probe = probe_dir(cx, dir.as_str())?;
    let kit = kit_in(cx, &dir)?;
    if let Some(kit) = &kit {
        if ours && kit.version == cx.version && has_sheet(cx, &dir)? {
            // With an ACL the group's bits are its mask: `key escrow-kit`
            // leaves none, and the operators' entry sets both.
            let open = probe
                .facts()
                .is_some_and(|facts| facts.mode & 0o050 == 0o050);
            return Ok(match open {
                true => Plan::Done(format!("the kit of {} is in {dir}", kit.version)),
                false => Plan::Share,
            });
        }
    }
    refuse_folder(cx, &dir, &probe, kit.is_some())?;
    Ok(Plan::Make {
        replaces: kit.map(|kit| match ours {
            true => format!("the kit of {}", kit.version),
            false => format!("a kit of {} that this archive did not make", kit.version),
        }),
    })
}

/// Open the kit to the operators, after a yes. Neither a no nor a filesystem
/// without ACLs stops the run: the kit is made, and root can copy it.
fn share(cx: &mut Cx, dir: &CheckedPath) -> Result<(), StepError> {
    let entry = ops_entry();
    let argv = share_argv(dir.as_str(), &entry);
    let line = cx.host.root_line(&argv);
    let by_hand = format!("`sudo cp -r {dir} FOLDER` copies it as root");
    let question = format!("Let the group {OPS_GROUP} read the kit, to print and copy it?");
    if !cx.consent(std::slice::from_ref(&line), &question)? {
        cx.say(&format!(
            "  The kit stays closed to all but the service user; {by_hand}."
        ));
        return Ok(());
    }
    let done = cx.host.root(
        &argv,
        "the operators print the kit and copy it off this host",
    )?;
    if !done.success() {
        cx.say(&format!(
            "  warning: `{line}` failed (the reason is above), so the group {OPS_GROUP} may \
             not read all of the kit; {by_hand}."
        ));
    }
    Ok(())
}

impl Step for Kit {
    fn name(&self) -> &'static str {
        "kit"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        let dir = cx.answers.kit_out.value.clone();
        let age = age_dir(cx);
        let make = cx.host.service_line(&kit_args(dir.as_str(), &age));
        let entry = ops_entry();
        let open = cx.host.root_line(&share_argv(dir.as_str(), &entry));
        let unknown = if cx.service_side != ServiceSide::Ready {
            Some("which is not known until step 1 has run")
        } else if catalog(cx)?.is_none() {
            Some("once step 5 has made the archive")
        } else {
            None
        };
        if let Some(when) = unknown {
            return Ok(StepState::Todo(vec![
                format!("make the Heir Kit unless {dir} holds one of this version, {when}"),
                make,
                open,
            ]));
        }
        Ok(match plan(cx)? {
            Plan::Done(note) => StepState::Done(note),
            Plan::Share => StepState::Todo(vec![open]),
            Plan::Make { replaces } => {
                let mut lines = Vec::new();
                if let Some(old) = replaces {
                    lines.push(format!("replace {old} in {dir}"));
                }
                lines.extend([make, open]);
                StepState::Todo(lines)
            }
        })
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        catalog_now(cx)?;
        let dir = cx.answers.kit_out.value.clone();
        let replaces = match plan(cx)? {
            Plan::Done(note) => {
                cx.say(&format!("  {note}"));
                return Ok(());
            }
            Plan::Share => return share(cx, &dir),
            Plan::Make { replaces } => replaces,
        };
        let age = age_dir(cx);
        let args = kit_args(dir.as_str(), &age);
        let out = cx.host.service(&args)?;
        if !out.success() {
            return Err(StepError::refused(KitRefusal::NotMade {
                dir: dir.to_string(),
                command: format!("tapectl-op {}", args.map(shell_word).join(" ")),
            }));
        }
        // The command's own list: what is in the kit, what to print, the
        // secret to write in by hand, and the seal.
        for line in out.stdout.lines() {
            cx.say(&format!("  {line}"));
        }
        share(cx, &dir)?;
        cx.say(&format!(
            "  Copy {dir} off this host too, to a USB stick kept with each printed sheet: a kit \
             that is only here is lost with the host."
        ));
        if let Some(old) = replaces {
            cx.say(&format!(
                "  It takes the place of {old}: replace the sheets and the sticks made from \
                 that one, but keep those of an archive that still has tapes."
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::host::Output;
    use super::super::super::service::DirFacts;
    use super::super::super::state::CatalogState;
    use super::super::host_values::testing::{World, SERVICE_UID};
    use super::*;
    use crate::setup::Mode;

    const DIR: &str = "/var/cache/tapectl/heir-kit";
    const MAKE: &str = "key escrow-kit /var/cache/tapectl/heir-kit --age-dir /usr/lib/tapectl";
    const OPEN: &str = "root runuser -u tapectl -- setfacl -R -m g:tapectl-ops:rX \
                        /var/cache/tapectl/heir-kit";

    fn facts(mode: u32) -> DirFacts {
        DirFacts {
            uid: SERVICE_UID,
            gid: SERVICE_UID,
            mode,
            readable: true,
        }
    }

    fn probe(world: &mut World, path: &str, answer: DirProbe) {
        world.host.script_service(
            &["setup-service", "probe-dir", path],
            Output::ok(answer.to_json()),
        );
    }

    fn missing(path: &str) -> DirProbe {
        DirProbe::Missing {
            first_missing: path.into(),
        }
    }

    /// `dir` holds a kit of `version`; with its sheet, or without.
    fn kit(world: &mut World, dir: &str, version: Option<&str>, sheet: bool) {
        let kit = version.map(|version| HeirKitFacts {
            dir: dir.into(),
            version: version.into(),
        });
        world.host.script_service(
            &["setup-service", "probe-kit", dir],
            Output::ok(serde_json::to_string(&kit).unwrap()),
        );
        let file = format!("{dir}/COVER.txt");
        let answer = match sheet {
            true => DirProbe::NotAFolder {
                what: file.clone().into(),
            },
            false => missing(&file),
        };
        probe(world, &file, answer);
    }

    fn script_make(world: &mut World, dir: &str) {
        world.host.script_service(
            &["key", "escrow-kit", dir, "--age-dir", "/usr/lib/tapectl"],
            Output::ok("heir kit written\n  1. print COVER.txt\n"),
        );
        world.root_ok(&share_argv(dir, "g:tapectl-ops:rX"));
    }

    /// No kit yet, in a cache folder the service user can write.
    fn fresh_in(world: &mut World) {
        probe(world, DIR, missing(DIR));
        let cache = DirProbe::Writable(facts(0o2750));
        probe(world, "/var/cache/tapectl", cache);
        kit(world, DIR, None, false);
        script_make(world, DIR);
    }

    fn fresh() -> World {
        let mut world = World::made();
        fresh_in(&mut world);
        world
    }

    #[test]
    fn a_fresh_host_gets_a_kit_the_operators_can_read() {
        for (mode, input) in [(Mode::Ask, "y\n"), (Mode::Yes, "")] {
            let mut world = fresh();
            world.mode = mode;
            world.input = input.into();
            world.run(&Kit).unwrap();
            assert_eq!(world.changes(), [MAKE, OPEN]);
            world.every_command_parses();
            let said = world.said();
            assert!(said.contains("print COVER.txt"), "{said}");
            assert!(said.contains("off this host"), "{said}");
        }
    }

    #[test]
    fn a_kit_of_this_version_is_left_as_it_is() {
        for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
            let mut world = World::made();
            world.mode = mode;
            probe(&mut world, DIR, DirProbe::Writable(facts(0o750)));
            kit(&mut world, DIR, Some("2.6.0"), true);
            assert_eq!(world.done(&Kit), format!("the kit of 2.6.0 is in {DIR}"));
            assert!(world.changes().is_empty());
        }
    }

    /// The archive was set aside as step 5 says and another made: the kit in
    /// the folder is sealed to the first one's escrow key.
    #[test]
    fn a_kit_another_archive_made_is_made_again() {
        let mut world = World::made();
        world.catalog().heir_kit_made_at = None;
        probe(&mut world, DIR, DirProbe::Writable(facts(0o750)));
        kit(&mut world, DIR, Some("2.6.0"), true);
        script_make(&mut world, DIR);
        world.run(&Kit).unwrap();
        assert_eq!(world.changes(), [MAKE, OPEN]);
        let said = world.said();
        assert!(said.contains("that this archive did not make"), "{said}");
    }

    #[test]
    fn a_kit_that_is_made_and_still_closed_is_only_opened() {
        let mut world = World::made();
        probe(&mut world, DIR, DirProbe::Writable(facts(0o700)));
        kit(&mut world, DIR, Some("2.6.0"), true);
        script_make(&mut world, DIR);
        world.run(&Kit).unwrap();
        assert_eq!(world.changes(), [OPEN]);
    }

    #[test]
    fn a_kit_without_its_sheet_was_not_finished_and_is_made_again() {
        let mut world = World::made();
        probe(&mut world, DIR, DirProbe::Writable(facts(0o700)));
        kit(&mut world, DIR, Some("2.6.0"), false);
        script_make(&mut world, DIR);
        world.run(&Kit).unwrap();
        assert_eq!(world.changes(), [MAKE, OPEN]);
    }

    #[test]
    fn an_older_kit_is_replaced_and_its_sheets_are_named() {
        let mut world = World::made();
        probe(&mut world, DIR, DirProbe::Writable(facts(0o750)));
        kit(&mut world, DIR, Some("2.5.0"), true);
        script_make(&mut world, DIR);
        world.run(&Kit).unwrap();
        assert_eq!(world.changes(), [MAKE, OPEN]);
        assert!(world.said().contains("replace the sheets"));
    }

    #[test]
    fn a_no_leaves_the_kit_made_and_closed_and_says_how_to_copy_it() {
        let mut world = fresh();
        world.input = "n\n".into();
        world.run(&Kit).unwrap();
        assert_eq!(world.changes(), [MAKE]);
        assert!(world.said().contains("sudo cp -r"));
    }

    #[test]
    fn a_dry_run_says_the_lines_and_makes_nothing() {
        let mut world = fresh();
        world.mode = Mode::DryRun;
        let lines = world.todo(&Kit);
        assert_eq!(
            world.short(&lines),
            [
                MAKE,
                "sudo runuser -u tapectl -- setfacl -R -m g:tapectl-ops:rX \
                 /var/cache/tapectl/heir-kit"
            ]
        );
        assert!(world.changes().is_empty());

        // Before step 5 has made the catalog there is no one to ask about.
        world.state.archive = None;
        world.state.catalog = CatalogState::Absent;
        let before = world.commands().len();
        assert!(world.todo(&Kit)[0].contains("once step 5"));
        assert_eq!(world.commands().len(), before);

        let mut world = World::not_ready();
        let lines = world.todo(&Kit);
        assert!(lines[0].contains("not known until step 1 has run"));
        assert!(world.commands().is_empty());
    }

    #[test]
    fn with_no_escrow_key_it_says_why_there_is_nothing_to_make() {
        let mut world = World::made();
        world.catalog().escrow_key = false;
        assert!(world.done(&Kit).contains("no escrow key"));
        assert!(world.commands().is_empty());
    }

    #[test]
    fn a_kit_that_fails_names_the_command_that_finishes_it() {
        let mut world = World::made();
        world.host.script_service(
            &["key", "escrow-kit", DIR, "--age-dir", "/usr/lib/tapectl"],
            Output::exited(2, ""),
        );
        fresh_in(&mut world);
        let err = world.run(&Kit).unwrap_err();
        assert!(
            matches!(
                err.refusal(),
                Some(KitRefusal::NotMade { command, .. })
                    if *command == format!("tapectl-op {MAKE}")
            ),
            "{err}"
        );
        assert_eq!(world.changes(), [MAKE]);
    }

    /// The guarantees ledger's G21: no owner is changed, and a folder the
    /// service user cannot write is refused before anything is made.
    #[test]
    fn a_kit_out_the_service_user_cannot_use_is_refused() {
        type Is = fn(&KitRefusal) -> bool;
        let cases: [(DirProbe, Is); 5] = [
            (DirProbe::ReadOnly(facts(0o755)), |r| {
                matches!(r, KitRefusal::FolderNotWritable { .. })
            }),
            (
                DirProbe::NotTraversable {
                    ancestor: "/srv/me".into(),
                },
                |r| matches!(r, KitRefusal::FolderOutOfReach { .. }),
            ),
            (
                DirProbe::NotAFolder {
                    what: "/srv/me/kit".into(),
                },
                |r| matches!(r, KitRefusal::NotAFolder { .. }),
            ),
            (missing("/srv/me"), |r| {
                matches!(r, KitRefusal::CannotMakeFolder { .. })
            }),
            (missing("/srv/me/kit"), |r| {
                matches!(r, KitRefusal::CannotMakeFolder { .. })
            }),
        ];
        for (answer, is) in cases {
            let mut world = World::made();
            world.flags.kit_out = Some("/srv/me/kit".into());
            probe(&mut world, "/srv/me/kit", answer.clone());
            probe(&mut world, "/srv/me", DirProbe::ReadOnly(facts(0o755)));
            kit(&mut world, "/srv/me/kit", None, false);
            let err = world.run(&Kit).unwrap_err();
            assert!(err.refusal().is_some_and(is), "{answer:?}: {err}");
            assert!(world.changes().is_empty());
            assert!(!err.to_string().contains("chown"), "{err}");
        }
    }

    #[test]
    fn a_folder_that_holds_something_else_is_refused() {
        let mut world = World::made();
        world.flags.kit_out = Some("/srv/kit".into());
        probe(&mut world, "/srv/kit", DirProbe::Writable(facts(0o755)));
        kit(&mut world, "/srv/kit", None, false);
        world
            .host
            .script_root_look(&["ls", "-A", "--", "/srv/kit"], Output::ok("photos\n"));
        let err = world.run(&Kit).unwrap_err();
        assert!(matches!(
            err.refusal(),
            Some(KitRefusal::HoldsOtherFiles { .. })
        ));
        assert!(world.changes().is_empty());
    }

    /// `key escrow-kit` writes the catalogue and RESTORE.sh before the program
    /// a kit is known by.
    #[test]
    fn a_kit_that_stopped_before_its_program_is_made_again_in_its_folder() {
        let mut world = World::made();
        probe(&mut world, DIR, DirProbe::Writable(facts(0o700)));
        kit(&mut world, DIR, None, false);
        world.host.script_root_look(
            &["ls", "-A", "--", DIR],
            Output::ok(".tapectl-2.6.0.partial\nRESTORE.sh\nage\ncatalog.db.age\n"),
        );
        script_make(&mut world, DIR);
        world.run(&Kit).unwrap();
        assert_eq!(world.changes(), [MAKE, OPEN]);
    }

    /// The line it prints makes a new folder; on the one that is there it
    /// would change the owner.
    #[test]
    fn the_way_out_of_an_unwritable_folder_takes_no_folder_over() {
        let mut world = World::made();
        world.flags.kit_out = Some("/srv/me".into());
        probe(&mut world, "/srv/me", DirProbe::ReadOnly(facts(0o755)));
        kit(&mut world, "/srv/me", None, false);
        let err = world.run(&Kit).unwrap_err().to_string();
        assert!(err.contains("-g tapectl-ops /srv/me/heir-kit`"), "{err}");
    }

    #[test]
    fn a_folder_of_tapectl_s_own_is_refused() {
        for dir in [
            "/var/lib/tapectl/kit",
            "/var/cache/tapectl",
            "/etc/tapectl",
            "/var",
        ] {
            let mut world = World::made();
            world.flags.kit_out = Some(dir.into());
            probe(&mut world, dir, DirProbe::Writable(facts(0o750)));
            kit(&mut world, dir, None, false);
            let err = world.run(&Kit).unwrap_err();
            assert!(
                matches!(err.refusal(), Some(KitRefusal::FolderNotItsOwn { .. })),
                "{dir}: {err}"
            );
        }
    }
}
