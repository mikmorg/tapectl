//! Step 4 of 13, `drive`: drive.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: the by-id node (mhvtl nodes left out of the default, R1 step 6), the
//! > service user added to the node's group and proven able to open it, `drive
//! > add` with the generation from the model, `post_warning_bytes` when given
//! > (never replacing a value the drive has)
//! >
//! > Done when: config has a backend
//! >
//! > Was: 6, 8
//!
//! The drive is found by its by-id name, which a restart does not move, and
//! never by `/dev/nstN`. Nothing here opens it: its model is the kernel's to
//! tell, and whether the service user may open it is asked with `access(2)`.
//! It is put in `config.toml` by `setup-service add-drive`, since the public
//! `drive add` needs the archive that step 5 makes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::super::places::SERVICE_USER;
use super::super::service::DeviceProbe;
use super::super::state::{CatalogState, DriveFacts, NotTheDocument};
use super::super::values::{ArgumentPath, CheckedPath, Generation, Size, Word};
use super::super::{ServiceSide, SetupError};
use super::{Cx, Step, StepError, StepState};
use crate::cli::drive::drive_generation;
use crate::setup::{drive_name, list_drives, FoundDrive, Mode};
use crate::tape::drive_identity::{attached_identity, derive_sg_for};

/// Step 4, `drive`.
pub struct Drive;

/// What adds a drive once the archive is there.
const ADD_LATER: &str = "`tapectl-op drive add --name NAME --device-tape \
                         /dev/tape/by-id/<DRIVE>-nst`";

/// Why step 4 stops.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DriveRefusal {
    /// `--yes`, and more than one drive.
    #[error("this host has {} tape drives, and --yes does not choose one: pass --device with one of {}", drives.len(), drives.join(", "))]
    WhichDrive {
        /// Their by-id nodes.
        drives: Vec<String>,
    },

    /// `--yes`, and the drive that was named is not there.
    #[error(
        "there is no drive at {device}. Attach it (`ls /dev/tape/by-id` lists what is), or leave \
         --device and the answers file's `device` out and add the drive later: {ADD_LATER}"
    )]
    NotThere {
        /// The node.
        device: String,
    },

    /// What was named is no device.
    #[error("{device} is not a tape drive's node: name one of /dev/tape/by-id that ends in -nst with --device")]
    NotADevice {
        /// The path.
        device: String,
    },

    /// Joining the node's group would not help, or would give too much.
    #[error(
        "{SERVICE_USER} cannot open the drive {device}: it is {group}'s, mode {mode:04o}, and \
         setup puts {SERVICE_USER} in no such group. The system's own rule makes a tape node \
         root:tape 0660: `sudo udevadm trigger --subsystem-match=scsi_tape` applies it again. \
         Then run setup again"
    )]
    NoGroupToJoin {
        /// The node.
        device: String,
        /// Its group.
        group: String,
        /// Its permission bits.
        mode: u32,
    },

    /// In the group now, and still not let in.
    #[error(
        "{SERVICE_USER} is in the group {group} and still cannot open the drive {device}: `ls -lL \
         {device}` and `id {SERVICE_USER}` show why. Then run setup again"
    )]
    StillClosed {
        /// The node.
        device: String,
        /// The group.
        group: String,
    },

    /// The generation is not known, or is not the drive's.
    #[error("{why}")]
    Generation {
        /// `drive add`'s own words.
        why: String,
    },

    /// `post_warning_bytes` was given, and there is more than one drive.
    #[error("the config has the drives {}, and --post-warning-bytes is one drive's own measure: say which with --device", drives.join(", "))]
    WhichRoom {
        /// Their names.
        drives: Vec<String>,
    },

    /// The drive has another `post_warning_bytes` (ADR-0012 item 200).
    #[error(
        "the drive {drive} has post_warning_bytes = {has}, and {asked} was given: setup never \
         replaces it. Give {has} to keep it (`--post-warning-bytes {has}`){} \
         `tapectl-op config set 'backends.lto[{drive}].post_warning_bytes' {asked}`",
        if *archive {
            ", or, for the new one,"
        } else {
            " and go on: there is no archive yet, and the command that changes it needs one. Once \
             setup is done, before a tape is written:"
        }
    )]
    RoomIsSet {
        /// The drive's name.
        drive: String,
        /// What it has.
        has: String,
        /// What was given.
        asked: String,
        /// Whether the host has an archive: `config set` needs one.
        archive: bool,
    },

    /// The node that was named rewinds the tape, and the drive's other one
    /// is not listed.
    #[error(
        "{device} rewinds the tape each time it is closed, so tapectl does not use it: name the \
         same drive's node of /dev/tape/by-id that ends in -nst with --device"
    )]
    Rewinds {
        /// The node.
        device: String,
    },
}

/// Which drive this run is about.
#[derive(Debug, Clone)]
enum Which {
    /// Config has it.
    Configured(DriveFacts),
    /// Config has drives, and what this run named is none of them, or it
    /// named none of several.
    Others(Vec<String>),
    /// This one is to be added; whether it was named.
    Add { device: CheckedPath, named: bool },
    /// The person chooses.
    Choose(Vec<FoundDrive>),
    /// The one that was named is not there.
    Gone(CheckedPath),
    /// The host has none.
    None,
}

/// The host's drives but mhvtl's, which are for a rehearsal: a drive one of
/// whose by-id names is mhvtl's is left out under all of them.
fn real_drives(dir: &Path) -> Vec<FoundDrive> {
    let virtual_nodes: BTreeSet<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains("XYZZY"))
        .filter_map(|entry| std::fs::canonicalize(entry.path()).ok())
        .collect();
    list_drives(dir)
        .into_iter()
        .filter(|drive| {
            !drive.by_id.to_string_lossy().contains("XYZZY")
                && drive
                    .node
                    .as_ref()
                    .is_none_or(|n| !virtual_nodes.contains(n))
        })
        .collect()
}

fn same_node(a: &str, b: &str) -> bool {
    crate::config::device_matches(a, b)
}

/// The st driver's number when `node` is one of a drive's nodes that rewind
/// at each close: `/dev/st0`, and `st0l`, `st0m`, `st0a` beside it.
fn rewinding_number(node: &Path) -> Option<u32> {
    let name = node.file_name()?.to_str()?.strip_prefix("st")?;
    name.strip_suffix(['l', 'm', 'a'])
        .unwrap_or(name)
        .parse()
        .ok()
}

/// When the drive was named by a node that rewinds, take its other one.
fn leave_the_rewinding_node(cx: &mut Cx) -> Result<(), StepError> {
    let Some(named) = cx.answers.device.as_ref().map(|d| d.value.clone()) else {
        return Ok(());
    };
    let Some((node, number)) = std::fs::canonicalize(named.as_path())
        .ok()
        .and_then(|node| rewinding_number(&node).map(|number| (node, number)))
    else {
        return Ok(());
    };
    let other = node.with_file_name(format!("nst{number}"));
    let link = list_drives(&cx.facts.by_id_dir)
        .into_iter()
        .find(|d| d.node.as_ref() == Some(&other));
    let Some(link) = link else {
        return Err(StepError::refused(DriveRefusal::Rewinds {
            device: named.to_string(),
        }));
    };
    let device = node_of(&link)?;
    cx.say(&format!(
        "  note: {named} rewinds the tape each time it is closed; the same drive is taken by its \
         other node, {device}."
    ));
    known_as(cx, device.as_str())
}

fn which(cx: &mut Cx) -> Result<Which, StepError> {
    leave_the_rewinding_node(cx)?;
    let configured = cx
        .state
        .config
        .facts()
        .map(|c| c.drives.clone())
        .unwrap_or_default();
    let named = cx.answers.device.as_ref().map(|d| d.value.clone());
    if !configured.is_empty() {
        let mine = match &named {
            Some(device) => configured
                .iter()
                .find(|d| same_node(&d.device, device.as_str())),
            None => (configured.len() == 1).then(|| &configured[0]),
        };
        return Ok(match mine {
            Some(drive) => {
                known_as(cx, &drive.device)?;
                Which::Configured(drive.clone())
            }
            None => Which::Others(configured.into_iter().map(|d| d.name).collect()),
        });
    }
    if let Some(device) = named {
        // `/dev/nst0` is the by-id link of the drive that is there now.
        let link = list_drives(&cx.facts.by_id_dir)
            .into_iter()
            .find(|d| d.node.as_deref() == Some(device.as_path()));
        if let Some(link) = link {
            let device = node_of(&link)?;
            known_as(cx, device.as_str())?;
            return Ok(Which::Add {
                device,
                named: true,
            });
        }
        return Ok(match probe(cx, device.as_str())? {
            DeviceProbe::Missing => Which::Gone(device),
            _ => Which::Add {
                device,
                named: true,
            },
        });
    }
    let mut drives = real_drives(&cx.facts.by_id_dir);
    Ok(match drives.len() {
        0 => Which::None,
        1 => Which::Add {
            device: node_of(&drives.remove(0))?,
            named: false,
        },
        _ => Which::Choose(drives),
    })
}

/// The drive this run named goes by `device`, its name in the config, from
/// here on: step 6 looks it up there.
fn known_as(cx: &mut Cx, device: &str) -> Result<(), StepError> {
    if let Some(named) = &mut cx.answers.device {
        named.value = CheckedPath::new("the drive's node in config.toml", device)?;
    }
    Ok(())
}

fn node_of(drive: &FoundDrive) -> Result<CheckedPath, StepError> {
    Ok(CheckedPath::new(
        "the drive's node",
        &drive.by_id.to_string_lossy(),
    )?)
}

fn probe(cx: &mut Cx, device: &str) -> Result<DeviceProbe, StepError> {
    let device = ArgumentPath::new("the drive's node", device)?;
    let printed = cx.service_ok(&["setup-service", "probe-device", device.as_str()])?;
    serde_json::from_str(&printed)
        .map_err(|e| SetupError::NotTheDocument(NotTheDocument::from(e)).into())
}

/// What the service user needs before it can open a drive.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Access {
    /// Nothing.
    Open,
    /// To be in this group.
    Join(Word),
    /// The drive is not attached now.
    NotAttached,
}

/// Whether the service user may open `device`, and what would let it.
fn access(cx: &mut Cx, device: &str) -> Result<Access, StepError> {
    let (gid, mode) = match probe(cx, device)? {
        DeviceProbe::Usable => return Ok(Access::Open),
        DeviceProbe::Missing => return Ok(Access::NotAttached),
        DeviceProbe::NotADevice => {
            return Err(StepError::refused(DriveRefusal::NotADevice {
                device: device.to_string(),
            }))
        }
        DeviceProbe::NoAccess { gid, mode, .. } => (gid, mode),
    };
    let id = gid.to_string();
    let out = cx.host.look(&["getent", "group", &id])?;
    let name = out.stdout.split(':').next().unwrap_or_default().to_string();
    let no_group = |group: String| {
        StepError::refused(DriveRefusal::NoGroupToJoin {
            device: device.to_string(),
            group,
            mode,
        })
    };
    // Root's group is far more than a tape drive.
    if gid == 0 || mode & 0o060 != 0o060 {
        return Err(no_group(if name.is_empty() { id } else { name }));
    }
    match Word::new("the drive's group", &name) {
        Ok(group) => Ok(Access::Join(group)),
        Err(_) => Err(no_group(id)),
    }
}

fn usermod(group: &Word) -> [&str; 4] {
    ["usermod", "-aG", group.as_str(), SERVICE_USER]
}

/// Put the service user in the drive's group after a yes, and prove it.
fn join(cx: &mut Cx, device: &str, group: &Word) -> Result<(), StepError> {
    cx.say(&format!(
        "  {SERVICE_USER} cannot open {device}: it has to be in the drive's group, {group}."
    ));
    let line = cx.host.root_line(&usermod(group));
    if !cx.consent(&[line], "Put it in that group, as root?")? {
        return Err(StepError::Declined {
            what: format!(
                "{SERVICE_USER} cannot open the drive {device}, so no tape could be written"
            ),
        });
    }
    cx.root_ok(&usermod(group), "the service user opens the drive")?;
    // A new process has the new group: this asks one.
    match probe(cx, device)? {
        DeviceProbe::Usable => Ok(()),
        _ => Err(StepError::refused(DriveRefusal::StillClosed {
            device: device.to_string(),
            group: group.to_string(),
        })),
    }
}

/// The drive's other node, which its health readings go through. Not being
/// able to open it stops nothing, so it is a note.
fn note_the_sg_node(cx: &mut Cx, device: &str) -> Result<(), StepError> {
    let Some(sg) = derive_sg_for(device) else {
        return Ok(());
    };
    let sg = sg.display().to_string();
    if let DeviceProbe::NoAccess { gid, mode, .. } = probe(cx, &sg)? {
        cx.say(&format!(
            "  note: {SERVICE_USER} cannot open {sg} (group {gid}, mode {mode:04o}), the same \
             drive's other node, so tapes are written without the drive's health readings."
        ));
    }
    Ok(())
}

fn same_size(has: &str, asked: &Size) -> bool {
    Size::new("post_warning_bytes", has).is_ok_and(|has| has.bytes() == asked.bytes())
}

/// The `post_warning_bytes` a configured drive is to be given: `None` when
/// none was asked for or it has it. A different one is refused.
fn room_to_set(cx: &Cx, drive: &DriveFacts) -> Result<Option<Size>, StepError> {
    let Some(asked) = cx.answers.post_warning_bytes.as_ref().map(|a| &a.value) else {
        return Ok(None);
    };
    match &drive.post_warning_bytes {
        None => Ok(Some(asked.clone())),
        Some(has) if same_size(has, asked) => Ok(None),
        Some(has) => Err(StepError::refused(DriveRefusal::RoomIsSet {
            drive: drive.name.clone(),
            has: has.clone(),
            asked: asked.to_string(),
            archive: cx.state.catalog != CatalogState::Absent,
        })),
    }
}

fn set_room_args<'a>(name: &'a Word, room: &'a Size) -> [&'a str; 4] {
    ["setup-service", "drive-room", name.as_str(), room.as_str()]
}

fn name_of(drive: &DriveFacts) -> Result<Word, StepError> {
    Ok(Word::new("the drive's name in config.toml", &drive.name)?)
}

fn declared(cx: &Cx) -> Option<String> {
    cx.answers.generation.as_ref().map(|g| g.value.to_string())
}

/// The generation the drive writes: what was given, held to its model, else
/// its model's.
fn generation(cx: &Cx, device: &CheckedPath) -> Result<String, StepError> {
    drive_generation(
        device.as_str(),
        declared(cx).as_deref(),
        attached_identity(device.as_str()).as_ref(),
    )
    .map(|found| found.generation)
    .map_err(|e| StepError::refused(DriveRefusal::Generation { why: e.to_string() }))
}

fn add_args(cx: &Cx, device: &CheckedPath, generation: &str) -> Vec<String> {
    let name = drive_name(generation);
    let mut args: Vec<String> = [
        "setup-service",
        "add-drive",
        "--name",
        &name,
        "--device-tape",
        device.as_str(),
        "--generation",
        generation,
    ]
    .map(String::from)
    .to_vec();
    if let Some(room) = &cx.answers.post_warning_bytes {
        args.push("--post-warning-bytes".into());
        args.push(room.value.to_string());
    }
    args
}

/// What a drive without a measured room loses (the ledger's G28).
fn without_room(name: &str) -> String {
    format!(
        "the drive {name} has no post_warning_bytes: a write stops at the fill ceiling and does \
         not use the room past the drive's early warning, and no slice is held to that room. \
         Nothing is set. Once it is measured (docs/lto-profiling.md), run setup again with \
         --post-warning-bytes SIZE"
    )
}

fn no_drive(cx: &Cx) -> String {
    let mut note = format!(
        "no tape drive is on this host ({} lists none), so none is configured. Once one is \
         attached: {ADD_LATER}, or run setup again",
        cx.facts.by_id_dir.display()
    );
    if !list_drives(&cx.facts.by_id_dir).is_empty() {
        note.push_str(". (mhvtl's virtual drives are left out: --device names one)");
    }
    note
}

/// Config has drives, and this run is about none of them.
fn others(cx: &Cx, names: &[String]) -> Result<String, StepError> {
    let has = names.join(", ");
    let Some(device) = &cx.answers.device else {
        if cx.answers.post_warning_bytes.is_some() {
            return Err(StepError::refused(DriveRefusal::WhichRoom {
                drives: names.to_vec(),
            }));
        }
        return Ok(format!("config has the drives {has}"));
    };
    let later = if cx.state.catalog == CatalogState::Absent {
        "once setup is done, "
    } else {
        ""
    };
    Ok(format!(
        "config has {has}, and not {}, which is left out: {later}`tapectl-op drive add --name NAME \
         --device-tape {}` adds it beside",
        device.value, device.value
    ))
}

/// Add `device`: the group first, then the config.
fn add(cx: &mut Cx, device: &CheckedPath) -> Result<(), StepError> {
    let generation = match generation(cx, device) {
        Err(why) if cx.mode == Mode::Ask && declared(cx).is_none() => {
            cx.say(&format!("  {why}"));
            ask_generation(cx)?
        }
        found => found?,
    };
    match access(cx, device.as_str())? {
        Access::Open => {}
        Access::Join(group) => join(cx, device.as_str(), &group)?,
        Access::NotAttached => {
            return Err(StepError::refused(DriveRefusal::NotThere {
                device: device.to_string(),
            }))
        }
    }
    note_the_sg_node(cx, device.as_str())?;
    let args = add_args(cx, device, &generation);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    cx.service_ok(&args)?;
    let name = drive_name(&generation);
    cx.say(&format!(
        "  config has the drive {name}: {device}, {generation}."
    ));
    if cx.answers.post_warning_bytes.is_none() {
        cx.say(&format!("  note: {}.", without_room(&name)));
    }
    Ok(())
}

fn ask_generation(cx: &mut Cx) -> Result<String, StepError> {
    loop {
        let flag = "--generation";
        let typed = cx.ask_text("The generation the drive writes, as LTO-6", None, flag)?;
        match Generation::new(flag, &typed.unwrap_or_default()) {
            Ok(generation) => return Ok(generation.to_string()),
            Err(why) => cx.say(&format!("  {why}.")),
        }
    }
}

/// Which of `drives`: by its number, or the by-id node it was listed with.
fn choose(cx: &mut Cx, drives: &[FoundDrive]) -> Result<CheckedPath, StepError> {
    if cx.mode != Mode::Ask {
        return Err(StepError::refused(DriveRefusal::WhichDrive {
            drives: names(drives),
        }));
    }
    cx.say("  This host has more than one drive:");
    for (i, drive) in drives.iter().enumerate() {
        cx.say(&format!("    {}) {}", i + 1, drive.describe()));
    }
    loop {
        let typed = cx.ask_text("Which one, by its number", None, "--device PATH")?;
        let typed = typed.unwrap_or_default();
        let chosen = drives
            .iter()
            .enumerate()
            .find(|(i, drive)| typed == (i + 1).to_string() || Path::new(&typed) == drive.by_id);
        if let Some((_, drive)) = chosen {
            return node_of(drive);
        }
        cx.say(&format!("  (a number from 1 to {})", drives.len()));
    }
}

fn names(drives: &[FoundDrive]) -> Vec<String> {
    drives
        .iter()
        .map(|d| d.by_id.display().to_string())
        .collect()
}

/// What a run would do about a drive that is to be added.
fn add_lines(cx: &mut Cx, device: &CheckedPath, named: bool) -> Result<Vec<String>, StepError> {
    let mut lines = Vec::new();
    if !named {
        lines.push(format!("ask whether to use the drive {device}"));
    }
    if let Access::Join(group) = access(cx, device.as_str())? {
        lines.push(format!(
            "put {SERVICE_USER} in the drive's group, {group}, and prove that it can open {device}"
        ));
        lines.push(cx.host.root_line(&usermod(&group)));
    }
    match generation(cx, device) {
        Ok(generation) => {
            let args = add_args(cx, device, &generation);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            lines.push(cx.host.service_line(&args));
            if cx.answers.post_warning_bytes.is_none() {
                lines.push(format!(
                    "say that {}",
                    without_room(&drive_name(&generation))
                ));
            }
        }
        Err(_) if cx.mode != Mode::Yes && declared(cx).is_none() => lines.push(format!(
            "ask for the generation {device} writes (--generation answers it), and add the drive"
        )),
        Err(why) => lines.push(format!("stop here: {why}")),
    }
    Ok(lines)
}

/// What is left to do about a drive config has.
fn configured_lines(cx: &mut Cx, drive: &DriveFacts) -> Result<(Vec<String>, Access), StepError> {
    let mut lines = Vec::new();
    let room = room_to_set(cx, drive)?;
    let access = access(cx, &drive.device)?;
    if let Access::Join(group) = &access {
        lines.push(format!(
            "put {SERVICE_USER} in the group {group} of the drive {}",
            drive.name
        ));
        lines.push(cx.host.root_line(&usermod(group)));
    }
    if let Some(room) = room {
        lines.push(
            cx.host
                .service_line(&set_room_args(&name_of(drive)?, &room)),
        );
    }
    Ok((lines, access))
}

/// `state`, with a refusal still an error.
fn state(cx: &mut Cx) -> Result<StepState, StepError> {
    Ok(match which(cx)? {
        Which::Configured(drive) => {
            let (lines, access) = configured_lines(cx, &drive)?;
            if lines.is_empty() {
                let mut note = format!(
                    "config has the drive {} ({}, {})",
                    drive.name, drive.device, drive.generation
                );
                if access == Access::NotAttached {
                    note.push_str(", which is not attached now");
                }
                StepState::Done(note)
            } else {
                StepState::Todo(lines)
            }
        }
        Which::Others(names) => StepState::Done(others(cx, &names)?),
        Which::None => StepState::Done(no_drive(cx)),
        Which::Add { device, named } => StepState::Todo(add_lines(cx, &device, named)?),
        Which::Choose(drives) => StepState::Todo(vec![format!(
            "ask which drive to use (--device answers it): {}",
            names(&drives).join(", ")
        )]),
        Which::Gone(device) => StepState::Todo(vec![format!(
            "there is no drive at {device}: ask whether to go on without one"
        )]),
    })
}

impl Step for Drive {
    fn name(&self) -> &'static str {
        "drive"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        if cx.service_side != ServiceSide::Ready {
            let device = match &cx.answers.device {
                Some(device) => format!("the drive {}", device.value),
                None => "this host's drive".to_string(),
            };
            return Ok(StepState::Todo(vec![format!(
                "put {device} in the config, and {SERVICE_USER} in its group when it cannot open \
                 it: which of it is done already is not known until step 1 has run"
            )]));
        }
        match state(cx) {
            Err(StepError::Refused(why)) => Ok(StepState::Todo(vec![format!("stop here: {why}")])),
            found => found,
        }
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        match which(cx)? {
            Which::Configured(drive) => {
                let room = room_to_set(cx, &drive)?;
                if let Access::Join(group) = access(cx, &drive.device)? {
                    join(cx, &drive.device, &group)?;
                }
                if let Some(room) = room {
                    cx.service_ok(&set_room_args(&name_of(&drive)?, &room))?;
                    cx.say(&format!(
                        "  the drive {} has post_warning_bytes = {room}.",
                        drive.name
                    ));
                }
                Ok(())
            }
            Which::Others(names) => {
                let note = others(cx, &names)?;
                cx.say(&format!("  {note}."));
                Ok(())
            }
            Which::None => {
                let note = no_drive(cx);
                cx.say(&format!("  {note}."));
                Ok(())
            }
            Which::Add { device, named } => {
                if !named {
                    cx.say(&format!("  This host's drive is {device}."));
                    if !cx.confirm("Use this drive?", true)? {
                        cx.say(&format!(
                            "  No drive is configured. To add one later: {ADD_LATER}, or run \
                             setup again with --device PATH."
                        ));
                        return Ok(());
                    }
                }
                add(cx, &device)
            }
            Which::Choose(drives) => {
                let device = choose(cx, &drives)?;
                add(cx, &device)
            }
            Which::Gone(device) => {
                let refusal = DriveRefusal::NotThere {
                    device: device.to_string(),
                };
                if cx.mode != Mode::Ask {
                    return Err(StepError::refused(refusal));
                }
                cx.say(&format!("  {refusal}."));
                if cx.confirm("Go on without a drive?", false)? {
                    return Ok(());
                }
                Err(StepError::Declined {
                    what: format!("no drive is configured: {device} is not there"),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::answers::{OnHost, Resolved, Source, SystemFlags};
    use super::super::super::host::{Account, Call, FakeHost, FileStat, Host, Output};
    use super::super::super::places::SystemPlaces;
    use super::super::super::state::{ArchiveState, ConfigFacts, ConfigState};
    use super::super::super::transcript::Transcript;
    use super::super::super::{drive, STATE_ARGS};
    use super::*;
    use crate::setup::{Ask, Facts};

    struct World {
        host: FakeHost,
        state: ArchiveState,
        flags: SystemFlags,
        mode: Mode,
        input: &'static str,
        said: Transcript,
        /// `dev/tape/by-id`, and the nodes its links name.
        tmp: tempfile::TempDir,
    }

    const CLOSED: DeviceProbe = DeviceProbe::NoAccess {
        uid: 0,
        gid: 6,
        mode: 0o660,
    };
    const JOIN: [&str; 4] = ["usermod", "-aG", "tape", "tapectl"];

    impl World {
        /// A host with these by-id links, each to a node. No node is named as
        /// a real one is: sysfs is asked for its model by that name.
        fn new(links: &[(&str, &str)]) -> World {
            let said = Transcript::new();
            let mut host = FakeHost::new(SystemPlaces::host());
            host.set_transcript(said.clone());
            host.with_user(Account {
                name: "tapectl".into(),
                uid: 990,
                gid: 990,
                home: "/".into(),
                shell: "/bin/sh".into(),
            });
            host.with_file("/usr/bin/tapectl", "");
            host.with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o2750));
            host.script_look(&["getent", "group", "6"], Output::ok("tape:x:6:\n"));
            host.script_look(&["getent", "group", "0"], Output::ok("root:x:0:\n"));
            host.script_root(&JOIN, Output::ok(""));
            let tmp = tempfile::TempDir::new().unwrap();
            std::fs::create_dir(tmp.path().join("by-id")).unwrap();
            for (link, node) in links {
                std::fs::write(tmp.path().join(node), "").unwrap();
                std::os::unix::fs::symlink(
                    tmp.path().join(node),
                    tmp.path().join("by-id").join(link),
                )
                .unwrap();
            }
            World {
                host,
                state: ArchiveState {
                    config: ConfigState::Loaded(Box::default()),
                    ..ArchiveState::default()
                },
                flags: SystemFlags::default(),
                mode: Mode::Ask,
                input: "",
                said,
                tmp,
            }
        }

        /// One LTO-6, which the service user opens when `probes` say so.
        fn one(probes: &[DeviceProbe]) -> World {
            let mut world = World::new(&[("scsi-HU-nst", "node-a")]);
            world.flags.generation = Some("LTO-6".into());
            let node = world.by_id("scsi-HU-nst");
            world.probes(&node, probes);
            world.adds(&node, None);
            world
        }

        /// A host whose config has the drive of [`World::one`].
        fn configured(room: Option<&str>, probe: DeviceProbe) -> World {
            let mut world = World::one(&[probe]);
            let device = world.by_id("scsi-HU-nst");
            world.has(&[("lto6", &device, room)]);
            world
        }

        fn has(&mut self, drives: &[(&str, &str, Option<&str>)]) {
            self.state.config = ConfigState::Loaded(Box::new(ConfigFacts {
                drives: drives
                    .iter()
                    .map(|(name, device, room)| DriveFacts {
                        name: name.to_string(),
                        device: device.to_string(),
                        generation: "LTO-6".into(),
                        post_warning_bytes: room.map(String::from),
                    })
                    .collect(),
                ..ConfigFacts::default()
            }));
        }

        fn by_id(&self, link: &str) -> String {
            let path = self.tmp.path().join("by-id").join(link);
            path.to_str().unwrap().to_string()
        }

        fn probes(&mut self, node: &str, answers: &[DeviceProbe]) {
            for answer in answers {
                self.host.script_service(
                    &["setup-service", "probe-device", node],
                    Output::ok(answer.to_json()),
                );
            }
        }

        fn adds(&mut self, device: &str, room: Option<&str>) {
            let mut args = vec![
                "setup-service",
                "add-drive",
                "--name",
                "lto6",
                "--device-tape",
                device,
                "--generation",
                "LTO-6",
            ];
            args.extend(room.iter().flat_map(|r| ["--post-warning-bytes", r]));
            self.host.script_service(&args, Output::ok(""));
        }

        fn add_line(&self, room: &str) -> String {
            let n = if self.mode == Mode::Yes { " -n" } else { "" };
            format!(
                "sudo{n} -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml \
                 setup-service add-drive --name lto6 --device-tape {} --generation LTO-6{room}",
                self.by_id("scsi-HU-nst")
            )
        }

        fn with<T>(&mut self, body: impl FnOnce(&mut Cx) -> T) -> T {
            self.host.set_non_interactive(self.mode == Mode::Yes);
            self.host
                .script_service(&STATE_ARGS, Output::ok(self.state.to_json()));
            let places = SystemPlaces::host();
            let answers =
                Resolved::resolve(&self.flags, None, &OnHost::default(), &places, "op").unwrap();
            let facts = Facts {
                user: "op".into(),
                euid: 1000,
                user_home: "/home/op".into(),
                groups: vec![],
                path_var: "".into(),
                unit_dir: "/nonexistent".into(),
                by_id_dir: self.tmp.path().join("by-id"),
                tapectl_exe: "/usr/bin/tapectl".into(),
                stdin_is_terminal: true,
                linger: false,
            };
            let service_side = super::super::super::service_side(&self.host).unwrap();
            let mut input = self.input.as_bytes();
            body(&mut Cx {
                mode: self.mode,
                answers,
                host: &mut self.host,
                ask: Ask {
                    mode: self.mode,
                    input: &mut input,
                },
                places,
                facts: &facts,
                state: self.state.clone(),
                service_side,
                transcript: self.said.clone(),
                version: "2.6.0".into(),
            })
        }

        fn run(&mut self) -> Result<(), StepError> {
            self.with(|cx| drive(&[Box::new(Drive)], cx, None))
                .map_err(|e| match e {
                    SetupError::Step { source, .. } => source,
                    other => panic!("{other}"),
                })
        }

        /// The refusal of a run that changed nothing.
        fn refused(&mut self) -> DriveRefusal {
            let err = self.run().unwrap_err();
            assert_eq!(self.changes(), Vec::<String>::new());
            err.refusal::<DriveRefusal>()
                .unwrap_or_else(|| panic!("{err}"))
                .clone()
        }

        fn changes(&self) -> Vec<String> {
            let lines = self.host.lines();
            self.host
                .calls()
                .iter()
                .zip(lines)
                .filter(|(call, _)| match call {
                    Call::Look { .. } => false,
                    Call::Service { args } => {
                        !["state", "probe-device"].contains(&args[1].as_str())
                    }
                    _ => true,
                })
                .map(|(_, line)| line)
                .collect()
        }

        fn says(&self, words: &str) -> bool {
            self.said.text().contains(words)
        }
    }

    #[test]
    fn a_fresh_host_gets_the_group_the_proof_and_the_drive() {
        let mut world = World::one(&[CLOSED, CLOSED, DeviceProbe::Usable]);
        world.input = "\n\n";
        world.run().unwrap();
        assert_eq!(
            world.changes(),
            [
                "sudo usermod -aG tape tapectl".to_string(),
                world.add_line("")
            ]
        );
        assert!(world.says("    sudo usermod -aG tape tapectl\n"));
        // What it loses is said once, and nothing is set.
        assert_eq!(
            world
                .said
                .text()
                .matches("has no post_warning_bytes")
                .count(),
            1
        );
    }

    #[test]
    fn under_yes_the_one_drive_is_taken_with_its_room() {
        let mut world = World::one(&[DeviceProbe::Usable]);
        world.mode = Mode::Yes;
        world.flags.post_warning_bytes = Some("99008M".into());
        let node = world.by_id("scsi-HU-nst");
        world.adds(&node, Some("99008M"));
        world.run().unwrap();
        assert_eq!(
            world.changes(),
            [world.add_line(" --post-warning-bytes 99008M")]
        );
        assert!(!world.says("has no post_warning_bytes"));
    }

    #[test]
    fn a_dry_run_shows_the_lines_and_runs_none() {
        let mut world = World::one(&[CLOSED]);
        world.mode = Mode::DryRun;
        world.run().unwrap();
        assert_eq!(world.changes(), Vec::<String>::new());
        let add = world.add_line("");
        for line in ["sudo usermod -aG tape tapectl", add.as_str()] {
            assert!(world.says(&format!("  would: {line}\n")), "{line}");
        }
        // Before step 1 ran, nothing is asked and nothing is called done.
        let mut world = World::one(&[]);
        world.mode = Mode::DryRun;
        world
            .host
            .with_stat("/etc/tapectl", FileStat::dir(0, 0, 0o755));
        world.run().unwrap();
        assert_eq!(world.host.calls(), []);
        assert!(world.says("not known until step 1 has run"));
    }

    #[test]
    fn a_finished_host_is_done_in_every_mode() {
        for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
            for (probe, end) in [
                (DeviceProbe::Usable, "LTO-6)\n"),
                (DeviceProbe::Missing, "LTO-6), which is not attached now\n"),
            ] {
                let mut world = World::configured(Some("99008M"), probe);
                world.mode = mode;
                // The same room in other words is the same.
                world.flags.post_warning_bytes = Some("99008000000".into());
                world.run().unwrap();
                assert_eq!(world.changes(), Vec::<String>::new());
                assert!(world.says("already done: config has the drive lto6 ("));
                assert!(world.says(end));
            }
        }
    }

    #[test]
    fn a_configured_drive_gets_what_it_lacks() {
        let mut world = World::configured(None, CLOSED);
        let node = world.by_id("scsi-HU-nst");
        world.probes(&node, &[CLOSED, DeviceProbe::Usable]);
        world.flags.post_warning_bytes = Some("99008M".into());
        world.input = "\n";
        world.host.script_service(
            &["setup-service", "drive-room", "lto6", "99008M"],
            Output::ok(""),
        );
        world.run().unwrap();
        assert_eq!(
            world.changes(),
            [
                "sudo usermod -aG tape tapectl",
                "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml \
                 setup-service drive-room lto6 99008M"
            ]
        );
    }

    #[test]
    fn another_room_is_refused_naming_both() {
        for archive in [true, false] {
            let mut world = World::configured(Some("99008M"), DeviceProbe::Usable);
            world.flags.post_warning_bytes = Some("90G".into());
            if archive {
                world.state.catalog = CatalogState::Current { schema: 3 };
            }
            let refusal = world.refused();
            assert_eq!(
                refusal,
                DriveRefusal::RoomIsSet {
                    drive: "lto6".into(),
                    has: "99008M".into(),
                    asked: "90G".into(),
                    archive,
                }
            );
            let said = refusal.to_string();
            assert!(said.contains("99008M") && said.contains("90G"), "{said}");
            // `config set` refuses to run before `init` has.
            assert_eq!(said.contains("Once setup is done"), !archive, "{said}");
        }
        // More than one drive: whose is it?
        let mut world = World::configured(None, DeviceProbe::Usable);
        world.has(&[("a", "/dev/a", None), ("b", "/dev/b", None)]);
        world.flags.post_warning_bytes = Some("90G".into());
        world.mode = Mode::DryRun;
        world.run().unwrap();
        assert!(world.says("stop here: the config has the drives a, b"));
    }

    #[test]
    fn a_no_to_the_group_stops_and_a_no_to_the_drive_goes_on() {
        let mut world = World::one(&[CLOSED]);
        world.input = "\nn\n";
        let StepError::Declined { what } = world.run().unwrap_err() else {
            panic!("not a no");
        };
        assert!(what.contains("cannot open the drive"));
        assert_eq!(world.changes(), Vec::<String>::new());

        let mut world = World::one(&[DeviceProbe::Usable]);
        world.input = "n\n";
        world.run().unwrap();
        assert_eq!(world.changes(), Vec::<String>::new());
        assert!(world.says("To add one later: `tapectl-op drive add"));
    }

    #[test]
    fn a_group_that_does_not_help_and_roots_group_are_refused() {
        let mut world = World::one(&[CLOSED]);
        world.mode = Mode::Yes;
        let node = world.by_id("scsi-HU-nst");
        let refusal = world.run().unwrap_err();
        assert_eq!(
            refusal.refusal::<DriveRefusal>(),
            Some(&DriveRefusal::StillClosed {
                device: node,
                group: "tape".into()
            })
        );
        assert_eq!(world.changes(), ["sudo -n usermod -aG tape tapectl"]);

        for (gid, mode, group) in [(0, 0o660, "root"), (6, 0o600, "tape")] {
            let mut world = World::one(&[DeviceProbe::NoAccess { uid: 0, gid, mode }]);
            world.mode = Mode::Yes;
            assert!(matches!(
                world.refused(),
                DriveRefusal::NoGroupToJoin { group: g, .. } if g == group
            ));
        }
    }

    #[test]
    fn mhvtls_drives_are_left_out_unless_one_is_named() {
        let links = [
            ("scsi-XYZZY_A1-nst", "node-a"),
            ("scsi-350223344ab000100-nst", "node-a"),
        ];
        let mut world = World::new(&links);
        world.run().unwrap();
        assert!(world.says("already done: no tape drive is on this host"));
        assert!(world.says("mhvtl's virtual drives are left out"));

        let mut world = World::new(&links);
        let node = world.by_id("scsi-XYZZY_A1-nst");
        world.flags.device = Some(node.clone());
        world.flags.generation = Some("LTO-6".into());
        world.probes(&node, &[DeviceProbe::Usable]);
        world.adds(&node, None);
        world.mode = Mode::Yes;
        world.run().unwrap();
        assert_eq!(world.changes().len(), 1);

        // Beside a real one, the real one is the default.
        let mut both = World::new(&[links[0], links[1], ("scsi-HU-nst", "node-b")]);
        both.flags.generation = Some("LTO-6".into());
        both.mode = Mode::Yes;
        let real = both.by_id("scsi-HU-nst");
        both.probes(&real, &[DeviceProbe::Usable]);
        both.adds(&real, None);
        both.run().unwrap();
        assert_eq!(both.changes(), [both.add_line("")]);
    }

    #[test]
    fn a_host_with_no_drive_says_how_to_add_one_and_goes_on() {
        for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
            let mut world = World::new(&[]);
            world.mode = mode;
            world.run().unwrap();
            assert_eq!(world.changes(), Vec::<String>::new());
            assert!(world.says("tapectl-op drive add"));
            assert!(!world.says("mhvtl"));
        }
    }

    #[test]
    fn of_two_drives_one_is_chosen_and_never_by_yes() {
        let two = || {
            let mut world = World::new(&[("scsi-AA-nst", "node-b"), ("scsi-HU-nst", "node-a")]);
            world.flags.generation = Some("LTO-6".into());
            let node = world.by_id("scsi-HU-nst");
            world.probes(&node, &[DeviceProbe::Usable]);
            world.adds(&node, None);
            world
        };
        let mut world = two();
        world.input = "3\n2\n";
        world.run().unwrap();
        assert_eq!(world.changes(), [world.add_line("")]);
        let mut world = two();
        world.mode = Mode::Yes;
        let drives = vec![world.by_id("scsi-AA-nst"), world.by_id("scsi-HU-nst")];
        assert_eq!(world.refused(), DriveRefusal::WhichDrive { drives });
        // Named by its node, it is known by its by-id name.
        let mut world = two();
        world.mode = Mode::Yes;
        world.flags.device = Some(world.tmp.path().join("node-a").to_str().unwrap().into());
        world.run().unwrap();
        assert_eq!(world.changes(), [world.add_line("")]);
        // And to the steps after this one, once config has it too.
        let link = world.by_id("scsi-HU-nst");
        let known = |world: &mut World| {
            world.with(|cx| {
                Drive.state(cx).unwrap();
                cx.answers.device.clone().unwrap()
            })
        };
        assert_eq!(known(&mut world).value.as_str(), link);
        world.has(&[("lto6", &link, None)]);
        let device = known(&mut world);
        assert_eq!(device.value.as_str(), link);
        assert_eq!(device.source, Source::Flag);
    }

    #[test]
    fn a_named_drive_that_is_not_there_is_asked_about() {
        let gone = |mode, input| {
            let mut world = World::new(&[]);
            world.flags.device = Some("/dev/tape/by-id/scsi-X-nst".into());
            world.probes("/dev/tape/by-id/scsi-X-nst", &[DeviceProbe::Missing]);
            world.mode = mode;
            world.input = input;
            world
        };
        assert!(matches!(
            gone(Mode::Yes, "").refused(),
            DriveRefusal::NotThere { .. }
        ));
        assert!(matches!(
            gone(Mode::Ask, "\n").run(),
            Err(StepError::Declined { .. })
        ));
        gone(Mode::Ask, "y\n").run().unwrap();
        // Something else there.
        let mut world = gone(Mode::Yes, "");
        let node = "/dev/tape/by-id/scsi-X-nst";
        world
            .host
            .service(&["setup-service", "probe-device", node])
            .unwrap();
        world.flags.device = Some("/dev/null2".into());
        world.flags.generation = Some("LTO-6".into());
        world.probes("/dev/null2", &[DeviceProbe::NotADevice]);
        assert!(matches!(
            world.refused(),
            DriveRefusal::NotADevice { device } if device == "/dev/null2"
        ));
    }

    #[test]
    fn a_generation_the_model_does_not_tell_is_asked_for() {
        // The node is a plain file: the kernel knows no model for it.
        let mut world = World::one(&[DeviceProbe::Usable]);
        world.flags.generation = None;
        world.input = "\nLTO-66\nLTO-6\n";
        world.run().unwrap();
        assert_eq!(world.changes(), [world.add_line("")]);
        let mut world = World::one(&[DeviceProbe::Usable]);
        world.flags.generation = None;
        world.mode = Mode::Yes;
        let refusal = world.refused();
        assert!(matches!(refusal, DriveRefusal::Generation { .. }));
        assert!(refusal.to_string().contains("--generation"));
    }

    #[test]
    fn a_drive_beside_the_configured_one_is_named_and_left() {
        let mut world = World::configured(None, DeviceProbe::Usable);
        world.flags.device = Some("/dev/tape/by-id/scsi-OTHER-nst".into());
        world.mode = Mode::Yes;
        world.run().unwrap();
        assert_eq!(world.changes(), Vec::<String>::new());
        assert!(world.says("--device-tape /dev/tape/by-id/scsi-OTHER-nst"));
        assert!(world.says("once setup is done, `tapectl-op drive add"));
    }

    #[test]
    fn a_node_that_rewinds_is_taken_by_the_drives_other_one() {
        // No host has a drive of this number for sysfs to know.
        let links = [("scsi-HU-nst", "nst987"), ("scsi-HU", "st987")];
        for named in ["by-id/scsi-HU", "st987"] {
            let world = || {
                let mut world = World::new(&links);
                let path = world.tmp.path().join(named);
                world.flags.device = Some(path.to_str().unwrap().into());
                world.flags.generation = Some("LTO-6".into());
                world.mode = Mode::Yes;
                world
            };
            let mut fresh = world();
            let node = fresh.by_id("scsi-HU-nst");
            fresh.probes(&node, &[DeviceProbe::Usable]);
            fresh.adds(&node, None);
            fresh.run().unwrap();
            assert_eq!(fresh.changes(), [fresh.add_line("")], "{named}");
            assert_eq!(fresh.said.text().matches("rewinds the tape").count(), 1);
            // Config has it: it is that drive, not one beside it.
            let mut again = world();
            let node = again.by_id("scsi-HU-nst");
            again.probes(&node, &[DeviceProbe::Usable]);
            again.has(&[("lto6", &node, None)]);
            again.run().unwrap();
            assert!(again.says("already done: config has the drive lto6 ("));
        }
        // The other node is not listed.
        let mut world = World::new(&[("scsi-HU", "st987")]);
        let device = world.by_id("scsi-HU");
        world.flags.device = Some(device.clone());
        assert_eq!(world.refused(), DriveRefusal::Rewinds { device });
        for (node, number) in [
            ("/dev/st0", Some(0)),
            ("/dev/st12a", Some(12)),
            ("/dev/nst0", None),
            ("/dev/st", None),
            ("/dev/stderr", None),
        ] {
            assert_eq!(rewinding_number(Path::new(node)), number, "{node}");
        }
    }
}
