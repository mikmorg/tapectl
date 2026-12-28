//! What the service user needs on a collection's source tree, as the root
//! lines that give it.
//!
//! **Side: the operator's process.** The shape is `first-run.sh`'s
//! `grant_collection`, and [`crate::collection::access`] prints the same one:
//! traverse on each folder above the root that keeps the service user out,
//! read on the tree and by default on what is added to it later, and write on
//! each unit folder alone, for its `.tapectl-unit.toml`. They are POSIX ACL
//! entries: no owner, group or mode is changed.

use super::super::super::places::SERVICE_USER;
use super::super::super::service::DirProbe;
use super::super::super::values::ArgumentPath;
use super::super::locations::probe_dir;
use super::super::{Cx, StepError};
use super::TenantsRefusal;

/// A collection's root, as the grants need it.
#[derive(Debug, Clone)]
pub(super) struct Source {
    /// The collection's name.
    pub collection: String,
    /// Its root.
    pub root: ArgumentPath,
    /// How deep under the root a unit folder is.
    pub depth: usize,
    /// Whether the service user writes a dotfile in each unit folder.
    pub dotfiles: bool,
}

/// The grants of one collection.
#[derive(Debug)]
pub(super) struct Grants {
    pub source: Source,
    /// Root's commands, in the order they must run: the pass over the whole
    /// tree would take the write on the unit folders away again.
    pub commands: Vec<Vec<String>>,
    /// The unit folders that are there now, fit to be shown.
    pub units: Vec<String>,
}

const LINK: u32 = 0o120_000;
const FOLDER: u32 = 0o040_000;
const KIND: u32 = 0o170_000;

fn words(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|word| word.to_string()).collect()
}

/// Every folder on the way to `root` from below `/`, and `root` last.
fn way_to(root: &ArgumentPath) -> Vec<String> {
    let mut parts: Vec<String> = root
        .as_path()
        .ancestors()
        .filter(|part| part.parent().is_some())
        .map(|part| part.to_string_lossy().into_owned())
        .collect();
    parts.reverse();
    parts
}

/// Refuse a root that is not there, is no folder, or is reached through a
/// link: `collection add` follows one, and the folders above what it points
/// to are not the ones named here. Asked as root: a source tree may be closed
/// to the operator too.
fn refuse_unfit(cx: &mut Cx, source: &Source, way: &[String]) -> Result<(), StepError> {
    let mut argv = vec!["stat", "-c", "%f", "--"];
    argv.extend(way.iter().map(String::as_str));
    let out = cx
        .host
        .root_look(&argv, "is the collection's root a folder")?;
    let collection = source.collection.clone();
    let root = source.root.to_string();
    let mut kinds = out.stdout.lines();
    for part in way {
        // stat prints a line for each part that is there; below one that is
        // not there is nothing.
        let Some(kind) = kinds
            .next()
            .and_then(|mode| u32::from_str_radix(mode.trim(), 16).ok())
            .map(|mode| mode & KIND)
        else {
            return Err(StepError::refused(TenantsRefusal::RootMissing {
                collection,
                root,
                missing: part.clone(),
            }));
        };
        if kind == LINK {
            return Err(StepError::refused(TenantsRefusal::RootThroughLink {
                collection,
                root,
                link: part.clone(),
            }));
        }
        if kind != FOLDER {
            return Err(StepError::refused(TenantsRefusal::RootNotAFolder {
                collection,
                root,
                what: part.clone(),
            }));
        }
    }
    Ok(())
}

/// An ACL entry's permissions as the mask leaves them.
fn effective(entry: &str) -> &str {
    let bare = entry.split_whitespace().next().unwrap_or_default();
    entry
        .split_once("#effective:")
        .map_or(bare, |(_, left)| left.trim())
}

/// What a `getfacl` block gives the service user by name, as written, for
/// what the mask leaves of it see [`effective`].
fn named_entry(block: &str) -> Option<&str> {
    let prefix = format!("user:{SERVICE_USER}:");
    block.lines().find_map(|line| line.strip_prefix(&prefix))
}

/// Whether a `getfacl` block lets the service user through as it is: by its
/// own entry, or because it lets everyone through.
fn lets_through(block: &str) -> bool {
    match named_entry(block) {
        Some(entry) => effective(entry).contains('x'),
        None => {
            let mut entries = block
                .lines()
                .filter(|line| !line.is_empty() && !line.starts_with("mask:"))
                .filter(|line| !line.starts_with("default:"))
                .peekable();
            entries.peek().is_some() && entries.all(|line| effective(line).ends_with('x'))
        }
    }
}

/// The traverse entry on each folder above the root that keeps the service
/// user out. The service user's own probe names the first one alone: what is
/// below it cannot be asked about before it is open, so each of those gets the
/// entry too, unless it lets the service user through as it is (an entry of
/// its own would then take away what everyone has). An entry that is there
/// keeps what it gives.
fn traverse(cx: &mut Cx, blocked: &str, way: &[String]) -> Result<Vec<Vec<String>>, StepError> {
    let above = &way[..way.len() - 1];
    let Some(from) = above.iter().position(|part| part == blocked) else {
        return Ok(Vec::new());
    };
    let closed = &above[from..];
    let mut argv = vec!["getfacl", "-cp", "--"];
    argv.extend(closed.iter().map(String::as_str));
    let acls = cx
        .host
        .root_look(&argv, "what the folders above the root give already")?;
    if !acls.success() {
        return Err(StepError::CommandFailed {
            line: cx.host.root_line(&argv),
            status: acls.status,
        });
    }
    let mut blocks = acls.stdout.split("\n\n");
    let mut commands = Vec::new();
    for (i, folder) in closed.iter().enumerate() {
        let block = blocks.next().unwrap_or_default();
        if i > 0 && lets_through(block) {
            continue;
        }
        let kept: String = named_entry(block)
            .and_then(|entry| entry.split_whitespace().next())
            .unwrap_or_default()
            .replace(['-', 'x'], "");
        let grant = format!("u:{SERVICE_USER}:{kept}x");
        commands.push(words(&["setfacl", "-m", &grant, folder]));
    }
    Ok(commands)
}

/// The unit folders that are there, as text that cannot change the terminal
/// it is shown on. Nothing is run on this text.
fn unit_folders(cx: &mut Cx, root: &str, depth: &str) -> Result<Vec<String>, StepError> {
    let argv = [
        "find",
        root,
        "-mindepth",
        depth,
        "-maxdepth",
        depth,
        "-type",
        "d",
        "-print0",
    ];
    let out = cx.host.root_look(&argv, "the collection's unit folders")?;
    if !out.success() {
        return Err(StepError::CommandFailed {
            line: cx.host.root_line(&argv),
            status: out.status,
        });
    }
    let mut units: Vec<String> = out
        .stdout
        .split('\0')
        .filter(|unit| !unit.is_empty())
        .map(|unit| {
            unit.chars()
                .flat_map(|c| match c.is_control() {
                    true => c.escape_default().collect::<Vec<_>>(),
                    false => vec![c],
                })
                .collect()
        })
        .collect();
    units.sort();
    Ok(units)
}

/// What `source` needs, looked up and changed nowhere.
pub(super) fn examine(cx: &mut Cx, source: &Source) -> Result<Grants, StepError> {
    let way = way_to(&source.root);
    refuse_unfit(cx, source, &way)?;
    let root = source.root.as_path().to_string_lossy().into_owned();
    let mut commands = match probe_dir(cx, &root)? {
        DirProbe::NotTraversable { ancestor } => traverse(cx, &ancestor.to_string_lossy(), &way)?,
        _ => Vec::new(),
    };
    let read = format!("u:{SERVICE_USER}:rX");
    commands.push(words(&["setfacl", "-R", "-m", &read, &root]));
    commands.push(words(&["setfacl", "-R", "-d", "-m", &read, &root]));
    let mut units = Vec::new();
    if source.dotfiles {
        let depth = source.depth.to_string();
        units = unit_folders(cx, &root, &depth)?;
        // find hands setfacl as many folders as one command line holds, and
        // begins another, however many there are.
        let write = format!("u:{SERVICE_USER}:rwX");
        commands.push(words(&[
            "find",
            &root,
            "-mindepth",
            &depth,
            "-maxdepth",
            &depth,
            "-type",
            "d",
            "-exec",
            "setfacl",
            "-m",
            &write,
            "{}",
            "+",
        ]));
    }
    Ok(Grants {
        source: source.clone(),
        commands,
        units,
    })
}

impl Grants {
    /// Root's lines, whole.
    pub fn lines(&self, cx: &Cx) -> Vec<String> {
        self.commands
            .iter()
            .map(|argv| {
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                cx.host.root_line(&argv)
            })
            .collect()
    }

    /// What they give, and to which folders.
    pub fn describe(&self) -> Vec<String> {
        let Source {
            collection,
            root,
            dotfiles,
            ..
        } = &self.source;
        if !dotfiles {
            return vec![format!(
                "collection {collection}: read on {root}, write nowhere"
            )];
        }
        let mut lines = vec![match self.units.len() {
            0 => format!("collection {collection}: read on {root}; it has no unit folder yet"),
            n => format!(
                "collection {collection}: read on {root}, and write on {} for the unit file:",
                crate::render::plural(n as i64, "unit folder", "unit folders")
            ),
        }];
        lines.extend(self.units.iter().map(|unit| format!("  {unit}")));
        lines
    }

    /// Run them, and prove that the service user can now read the root.
    pub fn apply(&self, cx: &mut Cx) -> Result<(), StepError> {
        let collection = &self.source.collection;
        for argv in &self.commands {
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            let why = format!("the service user reads collection {collection}");
            if !cx.host.root(&argv, &why)?.success() {
                return Err(StepError::refused(TenantsRefusal::GrantFailed {
                    collection: collection.clone(),
                    line: cx.host.root_line(&argv),
                }));
            }
        }
        let root = self.source.root.as_path().to_string_lossy().into_owned();
        let probe = probe_dir(cx, &root)?;
        if !probe.facts().is_some_and(|facts| facts.readable) {
            return Err(StepError::refused(TenantsRefusal::GrantDidNotHold {
                collection: collection.clone(),
                root,
            }));
        }
        Ok(())
    }
}
