//! Step 8 of 13, `tenants`: tenants and collections.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: tenants (minted, or adopted from `--adopt-keys-from`, every key file
//! > checked before the first tenant is added); collections: for each, the read
//! > grants the service user needs on the source tree, printed whole and applied
//! > after one yes (`setfacl`, access and default entries, write on each unit
//! > folder for the dotfile), then `collection add`, a dry-run sync shown, and
//! > the sync after one yes; a collection that exists has its grants proven
//! > again (the service user's probe of its root), and offered again when they
//! > fail
//! >
//! > Done when: each named one exists
//! >
//! > Was: 11
//!
//! Everything that can be refused is, before the first tenant is added or the
//! first right is given. A key file is read by tapectl, as the service user,
//! and by nothing else: setup passes on its path, never opens it, never copies
//! it, and never changes who may read it. One the service user cannot read is
//! refused, with the lines that hand it over (ADR-0012 item 42).

mod grants;

use std::path::{Component, Path, PathBuf};

use self::grants::{Grants, Source};
use super::super::answers::TenantSpec;
use super::super::places::SERVICE_USER;
use super::super::service::DirProbe;
use super::super::state::{CollectionFacts, NotTheDocument};
use super::super::values::ArgumentPath;
use super::super::{ServiceSide, SetupError};
use super::locations::{catalog, catalog_now, probe_dir};
use super::{Cx, Step, StepError, StepState};
use crate::setup::Mode;
use crate::unit::shell_word;

/// Step 8, `tenants`.
pub struct Tenants;

/// Why step 8 stopped.
#[derive(Debug, thiserror::Error)]
pub enum TenantsRefusal {
    /// A tenant to adopt has no key file.
    #[error(
        "--adopt-keys-from: there is no {file} for the tenant {tenant}, so no tenant was added. \
         Copy that tenant's key there under that name (docs/keys-and-recovery.md), or leave \
         --adopt-keys-from out to make new keys"
    )]
    KeyMissing {
        /// The tenant.
        tenant: String,
        /// The file looked for.
        file: String,
    },

    /// The service user cannot get to the file.
    #[error(
        "--adopt-keys-from: the service user cannot enter {folder}, so it cannot read {file}, \
         the key of the tenant {tenant}, and no tenant was added. {}",
        hand_over(tenant, file)
    )]
    KeyOutOfReach {
        /// The tenant.
        tenant: String,
        /// Its key file.
        file: String,
        /// The folder that keeps the service user out.
        folder: String,
    },

    /// The service user may not read the file.
    #[error(
        "--adopt-keys-from: the service user cannot read {file}, the key of the tenant \
         {tenant}, so no tenant was added. Give it the file, `sudo chown {SERVICE_USER} {0} && \
         sudo chmod 0600 {0}`, and run this again",
        shell_word(file)
    )]
    KeyUnreadable {
        /// The tenant.
        tenant: String,
        /// Its key file.
        file: String,
    },

    /// tapectl read the file and will not take it as this tenant's key.
    #[error(
        "--adopt-keys-from: tapectl does not take {file} as the key of the tenant {tenant} (the \
         reason is above), so no tenant was added. Put the right key there under that name, or \
         leave --adopt-keys-from out to make new keys"
    )]
    KeyRefused {
        /// The tenant.
        tenant: String,
        /// Its key file.
        file: String,
    },

    /// Two tenants' files hold one key.
    #[error(
        "--adopt-keys-from: {one} and {other} hold the same key, and a key belongs to one \
         tenant, so no tenant was added. Put the right key in the one that is wrong"
    )]
    KeyTwice {
        /// One file.
        one: String,
        /// The other.
        other: String,
    },

    /// A collection's tenant does not exist and is not named to be added.
    #[error(
        "the collection {collection} is for the tenant {tenant}, which does not exist and is \
         not named to be added: add a [[tenant]] table for it to the answers file, or correct \
         the name"
    )]
    UnknownTenant {
        /// The collection.
        collection: String,
        /// The tenant it names.
        tenant: String,
    },

    /// A collection's tenant was deleted.
    #[error(
        "the collection {collection} is for the tenant {tenant}, which was deleted on this host, \
         and a deleted tenant takes no new units: give the collection another tenant in the \
         answers file (or with --tenant)"
    )]
    TenantDeleted {
        /// The collection.
        collection: String,
        /// The tenant it names.
        tenant: String,
    },

    /// `unit-depth = 0`.
    #[error(
        "the collection {collection} has unit-depth 0, which would make its root the unit: give \
         1 for the root's subfolders, 2 for theirs"
    )]
    DepthZero {
        /// The collection.
        collection: String,
    },

    /// The root is, holds or lies in a folder of tapectl's own, or is `/`.
    #[error(
        "the collection {collection} cannot have the root {root}, which {why}: name the folder \
         that holds the unit folders and nothing else"
    )]
    RootNotFit {
        /// The collection.
        collection: String,
        /// Its root.
        root: String,
        /// What is wrong with it.
        why: String,
    },

    /// Two collections' roots overlap.
    #[error(
        "the collection {collection} ({root}) and the collection {other} ({other_root}) \
         overlap, so a folder would belong to both: give one of them another root"
    )]
    RootsOverlap {
        /// The collection to add.
        collection: String,
        /// Its root.
        root: String,
        /// The other one.
        other: String,
        /// The other one's root.
        other_root: String,
    },

    /// A collection of that name is configured otherwise.
    #[error(
        "the collection {collection} is there already with {has}, and {asked} was asked for: \
         setup does not change one. To keep it, correct what was asked for; to replace it, run \
         `tapectl-op collection remove {collection}` (its units stay registered) and then this \
         again"
    )]
    CollectionDiffers {
        /// The collection.
        collection: String,
        /// Its root, tenant and depth.
        has: String,
        /// Those asked for.
        asked: String,
    },

    /// The root is not there.
    #[error(
        "the collection {collection}: {root} is not there ({missing} is missing). Mount its \
         filesystem, or correct the path, and run this again"
    )]
    RootMissing {
        /// The collection.
        collection: String,
        /// Its root.
        root: String,
        /// The first part of it that is missing.
        missing: String,
    },

    /// The root, or something above it, is no folder.
    #[error("the collection {collection}: {what} is not a folder, so {root} cannot be its root")]
    RootNotAFolder {
        /// The collection.
        collection: String,
        /// Its root.
        root: String,
        /// The part that is not one.
        what: String,
    },

    /// The root is reached through a link.
    #[error(
        "the collection {collection}: {link} is a link, so rights given on the way to {root} \
         would go to other folders than the ones named. Give the real path, which `sudo \
         realpath {}` prints",
        shell_word(root)
    )]
    RootThroughLink {
        /// The collection.
        collection: String,
        /// Its root, as given.
        root: String,
        /// The part that is a link.
        link: String,
    },

    /// `--yes`, and the rights would turn on what others were given and a
    /// file's mode holds back.
    #[error(
        "the rights the collection {collection} needs on {root} would also turn on access that \
         is written on these files and that their modes hold back now: {what}. --yes does not \
         decide that. Run this without --yes to be asked, or take the written entries off each \
         one (`sudo setfacl -b PATH`: its owner keeps what the mode gives, everyone else named \
         on it loses it) and run this again"
    )]
    WouldReopen {
        /// The collection.
        collection: String,
        /// Its root.
        root: String,
        /// The files and folders, each with its entries.
        what: String,
    },

    /// A right could not be given.
    #[error(
        "`{line}` failed (the reason is above), so the rights on the collection {collection} are \
         not complete{}. If one file stops it, put that file right; if the filesystem keeps no \
         ACLs, turn them on (the mount option acl; on ZFS acltype=posixacl). Then run this \
         again: it gives all of them again",
        if *configured { "" } else { " and it was not added" }
    )]
    GrantFailed {
        /// The collection.
        collection: String,
        /// The line that failed.
        line: String,
        /// Whether config.toml has the collection already.
        configured: bool,
    },

    /// The rights were given and the service user still cannot read the root.
    #[error(
        "the rights on {root} were given and the service user still cannot read it, so the \
         collection {collection} is not ready. `sudo -u {SERVICE_USER} ls {}` says what stops \
         it; put that right and run this again",
        shell_word(root)
    )]
    GrantDidNotHold {
        /// The collection.
        collection: String,
        /// Its root.
        root: String,
    },

    /// `collection add` refused, or failed after it wrote the table: it
    /// shows what a sync would do last.
    #[error(
        "`tapectl collection add` did not finish for the collection {collection} (the reason is \
         above). Put that right and run this again: it goes on from what config.toml then has"
    )]
    CollectionRefused {
        /// The collection.
        collection: String,
    },

    /// `collection sync` met an error.
    #[error(
        "`{line}` exited {status} (the reason is above). The collections are in config.toml; \
         put that right, then register the units with `tapectl-op collection sync`"
    )]
    SyncFailed {
        /// The line.
        line: String,
        /// Its exit status.
        status: i32,
    },
}

/// The lines that put a key file where the service user can read it, and no
/// one else.
fn hand_over(tenant: &str, file: &str) -> String {
    format!(
        "Put a copy where it can, in a folder of its own: `sudo install -d -m 0700 -o \
         {SERVICE_USER} /srv/adopt-keys && sudo install -m 0600 -o {SERVICE_USER} {} \
         /srv/adopt-keys/{tenant}.key`, for each tenant and the operator; then run this again \
         with --adopt-keys-from /srv/adopt-keys",
        shell_word(file)
    )
}

/// A tenant to add.
#[derive(Debug)]
struct NewTenant {
    spec: TenantSpec,
    /// The key file it adopts; `None`: its keys are made.
    key: Option<ArgumentPath>,
}

impl NewTenant {
    fn args(&self) -> Vec<&str> {
        let mut args = vec!["tenant", "add", self.spec.name.as_str()];
        if let Some(description) = &self.spec.description {
            args.extend(["--description", description.as_str()]);
        }
        if let Some(key) = &self.key {
            args.extend(["--adopt-key", key.as_str()]);
        }
        args
    }
}

/// A collection to add.
#[derive(Debug)]
struct NewCollection {
    source: Source,
    tenant: String,
}

impl NewCollection {
    fn depth(&self) -> String {
        self.source.depth.to_string()
    }
}

fn add_collection_args<'a>(new: &'a NewCollection, depth: &'a str) -> [&'a str; 8] {
    [
        "collection",
        "add",
        &new.source.collection,
        new.source.root.as_str(),
        "--tenant",
        &new.tenant,
        "--unit-depth",
        depth,
    ]
}

const SYNC: [&str; 2] = ["collection", "sync"];
const SYNC_DRY: [&str; 3] = ["collection", "sync", "--dry-run"];
/// Whose the errors of a sync are.
const SYNC_JUDGE: [&str; 4] = ["--json", "collection", "sync", "--dry-run"];

/// What is missing, before the source trees and the key files are looked at.
#[derive(Debug, Default)]
struct Needs {
    tenants: Vec<NewTenant>,
    collections: Vec<NewCollection>,
    /// Configured collections whose root the service user can no longer read.
    closed: Vec<Source>,
    /// Configured collections named again of which no unit is registered: a
    /// run stopped between `collection add` and the sync.
    unsynced: Vec<String>,
    /// What the person is told of the others.
    notes: Vec<String>,
}

impl Needs {
    fn nothing(&self) -> bool {
        self.tenants.is_empty()
            && self.collections.is_empty()
            && self.closed.is_empty()
            && self.unsynced.is_empty()
    }
}

/// The tenants to add. One that exists keeps its keys, whatever is in the
/// folder; one that was deleted cannot be added again ([`deleted_notes`]).
fn new_tenants(cx: &Cx) -> Result<Vec<NewTenant>, StepError> {
    let there: &[String] = catalog(cx)?.map_or(&[], |facts| &facts.tenants);
    let operator = operator(cx)?;
    let from = &cx.answers.adopt_keys_from;
    let mut tenants = Vec::new();
    for spec in &cx.answers.tenants {
        let name = spec.name.as_str();
        if name == operator || there.iter().any(|t| t == name) || is_deleted(cx, name)? {
            continue;
        }
        let key = match from {
            None => None,
            Some(dir) => Some(ArgumentPath::new(
                "--adopt-keys-from",
                &dir.value
                    .as_path()
                    .join(format!("{name}.key"))
                    .to_string_lossy(),
            )?),
        };
        tenants.push(NewTenant {
            spec: spec.clone(),
            key,
        });
    }
    Ok(tenants)
}

fn is_deleted(cx: &Cx, tenant: &str) -> Result<bool, StepError> {
    Ok(catalog(cx)?.is_some_and(|facts| facts.deleted_tenants.iter().any(|t| t == tenant)))
}

/// A named tenant that was deleted on this host stops nothing: its name is
/// never given twice, so there is nothing to add.
fn deleted_notes(cx: &Cx) -> Result<Vec<String>, StepError> {
    let mut notes = Vec::new();
    for spec in &cx.answers.tenants {
        if is_deleted(cx, spec.name.as_str())? {
            notes.push(format!(
                "the tenant {} was deleted on this host, and a deleted tenant's name is not used \
                 again, so it is not added: take it out of the answers",
                spec.name
            ));
        }
    }
    Ok(notes)
}

/// The operator tenant's name: the catalog's, or before there is one the one
/// `init` will be given.
fn operator(cx: &Cx) -> Result<String, StepError> {
    Ok(catalog(cx)?
        .and_then(|facts| facts.operator.clone())
        .unwrap_or_else(|| cx.answers.operator.value.to_string()))
}

fn configured<'c>(cx: &'c Cx) -> &'c [CollectionFacts] {
    cx.state
        .config
        .facts()
        .map_or(&[], |config| &config.collections)
}

/// `root` as its parts alone, with no slash at the end: `stat` and `setfacl`
/// follow a link that is written with one. `None` when it goes up (`..`):
/// what it names then cannot be told from its text.
fn plain_root(root: &ArgumentPath) -> Option<ArgumentPath> {
    let path = root.as_path();
    if path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let plain: PathBuf = path.components().collect();
    ArgumentPath::new("root", &plain.to_string_lossy()).ok()
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// The collections to add, each held to what can be told without looking at
/// its tree.
fn new_collections(cx: &Cx, tenants: &[NewTenant]) -> Result<Vec<NewCollection>, StepError> {
    let refuse = |refusal| Err(StepError::refused(refusal));
    let there: &[String] = catalog(cx)?.map_or(&[], |facts| &facts.tenants);
    let operator = operator(cx)?;
    let mut new: Vec<NewCollection> = Vec::new();
    for spec in &cx.answers.collections.value {
        let collection = spec.name.to_string();
        let Some(plain) = plain_root(&spec.root) else {
            return refuse(TenantsRefusal::RootNotFit {
                collection,
                root: spec.root.to_string(),
                why: "has `..` in it".to_string(),
            });
        };
        let root = plain.as_path();
        let tenant = spec
            .tenant
            .as_ref()
            .map_or(operator.clone(), |tenant| tenant.to_string());
        let depth = spec.unit_depth as usize;
        if let Some(has) = configured(cx).iter().find(|c| c.name == collection) {
            // Compared as paths: a slash at the end is no difference.
            if Path::new(&has.root) != root || has.tenant != tenant || has.unit_depth != depth {
                let said = |root: &str, tenant: &str, depth: usize| {
                    format!("root {root}, tenant {tenant}, unit-depth {depth}")
                };
                return refuse(TenantsRefusal::CollectionDiffers {
                    collection,
                    has: said(&has.root, &has.tenant, has.unit_depth),
                    asked: said(spec.root.as_str(), &tenant, depth),
                });
            }
            continue;
        }
        if depth == 0 {
            return refuse(TenantsRefusal::DepthZero { collection });
        }
        let known = tenant == operator
            || there.contains(&tenant)
            || tenants.iter().any(|t| t.spec.name.as_str() == tenant);
        if is_deleted(cx, &tenant)? {
            return refuse(TenantsRefusal::TenantDeleted { collection, tenant });
        }
        if !known {
            return refuse(TenantsRefusal::UnknownTenant { collection, tenant });
        }
        let config_dir = cx.places.config_dir();
        let own = [
            (cx.answers.state.value.as_path(), "the state folder"),
            (cx.answers.logs.value.as_path(), "the logs folder"),
            (cx.answers.staging.value.as_path(), "the staging folder"),
            (cx.answers.backup_dir.value.as_path(), "the backup folder"),
            (config_dir.as_path(), "the config's folder"),
        ];
        let why = if root.parent().is_none() {
            Some("is the whole host".to_string())
        } else {
            own.iter()
                .find(|(folder, _)| overlap(root, folder))
                .map(|(folder, what)| {
                    format!("overlaps tapectl's own {what}, {}", folder.display())
                })
        };
        if let Some(why) = why {
            return refuse(TenantsRefusal::RootNotFit {
                collection,
                root: spec.root.to_string(),
                why: why.replace("own the", "own"),
            });
        }
        let others = configured(cx)
            .iter()
            .map(|c| (c.name.as_str(), c.root.as_str()))
            .chain(
                new.iter()
                    .map(|n| (n.source.collection.as_str(), n.source.root.as_str())),
            );
        for (other, other_root) in others {
            if overlap(root, Path::new(other_root)) {
                return refuse(TenantsRefusal::RootsOverlap {
                    collection,
                    root: spec.root.to_string(),
                    other: other.to_string(),
                    other_root: other_root.to_string(),
                });
            }
        }
        new.push(NewCollection {
            source: Source {
                collection,
                root: plain.clone(),
                depth,
                dotfiles: true,
                configured: false,
            },
            tenant,
        });
    }
    Ok(new)
}

/// What is missing. The configured collections' roots are asked about, as the
/// service user; nothing is changed.
fn needs(cx: &mut Cx) -> Result<Needs, StepError> {
    let tenants = new_tenants(cx)?;
    let collections = new_collections(cx, &tenants)?;
    let mut needs = Needs {
        tenants,
        collections,
        notes: deleted_notes(cx)?,
        ..Needs::default()
    };
    for has in configured(cx).to_vec() {
        let root = match ArgumentPath::new(&format!("collections[{}].root", has.name), &has.root) {
            Ok(root) => root,
            Err(e) => {
                needs.notes.push(e.to_string());
                continue;
            }
        };
        let Some(root) = plain_root(&root) else {
            needs.notes.push(format!(
                "the collection {}: its root {root} has `..` in it, so setup does not look at it",
                has.name
            ));
            continue;
        };
        match probe_dir(cx, root.as_str())? {
            DirProbe::ReadOnly(facts) | DirProbe::Writable(facts) if facts.readable => {
                sync_owed(cx, &has, &mut needs)?;
            }
            DirProbe::Missing { .. } | DirProbe::NotAFolder { .. } => {
                needs.notes.push(format!(
                    "the collection {}: its folder {root} is not there; is its filesystem \
                     mounted?",
                    has.name
                ));
            }
            _ => needs.closed.push(Source {
                collection: has.name.clone(),
                root,
                depth: has.unit_depth.max(1),
                dotfiles: !has.no_dotfiles,
                configured: true,
            }),
        }
    }
    Ok(needs)
}

/// Whether a configured collection the service user can read still waits for
/// its sync. One that was named and has no unit does: its sync never ran. One
/// that has some and lacks others is a note, since a folder the sync refuses
/// is in no unit however often it runs; and so is one this run did not name.
fn sync_owed(cx: &Cx, has: &CollectionFacts, needs: &mut Needs) -> Result<(), StepError> {
    let Some(facts) = catalog(cx)? else {
        return Ok(());
    };
    let units = facts.collection_units.get(&has.name).copied();
    let units = units.unwrap_or_default();
    if units.unregistered == 0 {
        return Ok(());
    }
    let named = &cx.answers.collections.value;
    let named = named.iter().any(|spec| spec.name.as_str() == has.name);
    if named && units.registered == 0 && facts.tenants.contains(&has.tenant) {
        needs.unsynced.push(has.name.clone());
    } else {
        needs.notes.push(format!(
            "the collection {}: {} under its root {} in no unit; `tapectl-op collection sync` \
             registers what it can and says why not for the rest",
            has.name,
            crate::render::plural(units.unregistered as i64, "folder", "folders"),
            if units.unregistered == 1 { "is" } else { "are" },
        ));
    }
    Ok(())
}

/// Every key file is there and the service user can get to it. `probe-dir`
/// answers for a file too, and opens none.
fn refuse_missing_keys(cx: &mut Cx, tenants: &[NewTenant]) -> Result<(), StepError> {
    for new in tenants {
        let Some(key) = &new.key else { continue };
        let tenant = new.spec.name.to_string();
        let file = key.to_string();
        match probe_dir(cx, key.as_str())? {
            DirProbe::NotAFolder { what } if what == key.as_path() => {}
            DirProbe::NotTraversable { ancestor } => {
                return Err(StepError::refused(TenantsRefusal::KeyOutOfReach {
                    tenant,
                    file,
                    folder: ancestor.display().to_string(),
                }));
            }
            _ => {
                return Err(StepError::refused(TenantsRefusal::KeyMissing {
                    tenant,
                    file,
                }))
            }
        }
    }
    Ok(())
}

/// Whether the service user may read `file`, as far as its owner, its group
/// and its mode tell. Asked only of a file tapectl has just failed to take.
fn seems_readable(cx: &mut Cx, file: &str) -> Result<bool, StepError> {
    let argv = ["stat", "-L", "-c", "%u %g %a", "--", file];
    let out = cx.host.root_look(&argv, "whose the key file is")?;
    let words: Vec<&str> = out.stdout.split_whitespace().collect();
    let [uid, gid, mode] = words[..] else {
        return Ok(true);
    };
    let (Ok(uid), Ok(gid), Ok(mode), Some(service)) = (
        uid.parse::<u32>(),
        gid.parse::<u32>(),
        u32::from_str_radix(mode, 8),
        cx.host.user(SERVICE_USER),
    ) else {
        return Ok(true);
    };
    Ok(if uid == service.uid {
        mode & 0o400 != 0
    } else if gid == service.gid {
        mode & 0o040 != 0
    } else {
        mode & 0o004 != 0
    })
}

/// What a command run with `--json` says of its own failure: that is on
/// stdout, which is captured, and not on the terminal.
fn json_reason(stdout: &str) -> Option<String> {
    let document: serde_json::Value = serde_json::from_str(stdout).ok()?;
    Some(document.get("error")?.as_str()?.to_string())
}

/// Hold every key file to what `tenant add --adopt-key` takes, all of them
/// before the first tenant is added, and show whose each one is by its public
/// half. Two files with one key pass one by one and are refused together.
fn check_keys(cx: &mut Cx, tenants: &[NewTenant]) -> Result<(), StepError> {
    #[derive(serde::Deserialize)]
    struct Adopts {
        public_key: String,
    }
    let mut seen: Vec<(String, String)> = Vec::new();
    for new in tenants {
        let Some(key) = &new.key else { continue };
        let mut args = vec!["--dry-run", "--json"];
        args.extend(new.args());
        let out = cx.host.service(&args)?;
        let tenant = new.spec.name.to_string();
        let file = key.to_string();
        if !out.success() {
            if let Some(reason) = json_reason(&out.stdout) {
                for line in reason.lines() {
                    cx.say(&format!("  {line}"));
                }
            }
            return Err(StepError::refused(if seems_readable(cx, key.as_str())? {
                TenantsRefusal::KeyRefused { tenant, file }
            } else {
                TenantsRefusal::KeyUnreadable { tenant, file }
            }));
        }
        let adopts: Adopts = serde_json::from_str(&out.stdout)
            .map_err(|e| StepError::from(SetupError::from(NotTheDocument::from(e))))?;
        if let Some((_, one)) = seen.iter().find(|(public, _)| *public == adopts.public_key) {
            return Err(StepError::refused(TenantsRefusal::KeyTwice {
                one: one.clone(),
                other: file,
            }));
        }
        cx.say(&format!(
            "  {tenant} adopts {file}, whose public key is {}",
            crate::crypto::recipient::shorten(&adopts.public_key)
        ));
        seen.push((adopts.public_key, file));
    }
    Ok(())
}

/// The grants of the collections to add, then of the configured ones that
/// are closed. A configured one whose tree is not fit for them is a note: it
/// is no reason to stop a run that did not name it.
fn examine(cx: &mut Cx, needs: &mut Needs) -> Result<Vec<Grants>, StepError> {
    let mut all = Vec::new();
    for new in &needs.collections {
        all.push(grants::examine(cx, &new.source)?);
    }
    for source in &needs.closed {
        match grants::examine(cx, source) {
            Ok(grants) => all.push(grants),
            Err(e) if e.refusal::<TenantsRefusal>().is_some() => needs.notes.push(e.to_string()),
            Err(e) => return Err(e),
        }
    }
    Ok(all)
}

/// Say what a sync printed; exit 1 is a warning about a folder, which stops
/// nothing. A sync goes over every collection, and an error of one that is
/// not `mine` (one this run added, opened or found with no unit) is no reason
/// to stop either.
fn sync(cx: &mut Cx, args: &[&str], mine: &[String]) -> Result<(), StepError> {
    let out = cx.host.service(args)?;
    for line in out.stdout.lines() {
        cx.say(&format!("    {line}"));
    }
    let failed = |cx: &Cx| {
        Err(StepError::refused(TenantsRefusal::SyncFailed {
            line: cx.host.service_line(args),
            status: out.status,
        }))
    };
    match out.status {
        0 => Ok(()),
        // A sync says a line for each collection. sudo exits 1 too, when it
        // refuses, and nothing has run then.
        1 if !out.stdout.trim().is_empty() => {
            cx.say(
                "  note: the sync has warnings, above. They stop nothing; each says what to do \
                 about it",
            );
            Ok(())
        }
        crate::error::EXIT_ERROR => {
            let others = errors_of_others(cx, mine, args == SYNC)?;
            if others.is_empty() {
                return failed(cx);
            }
            cx.say(&format!(
                "  note: the errors above are of {}, which this run did not add or change. Once \
                 they are put right, `tapectl-op collection sync` goes over it again",
                others.join(", ")
            ));
            Ok(())
        }
        _ => failed(cx),
    }
}

/// The collections a sync that exited 2 has errors for, when none of them is
/// one of `mine`; empty when one is, or when it cannot be told. After the
/// sync itself (`registered`) none of `mine` may have a folder left that a
/// sync would register: one whose unit file could not be written is no error
/// of a dry run.
fn errors_of_others(
    cx: &mut Cx,
    mine: &[String],
    registered: bool,
) -> Result<Vec<String>, StepError> {
    #[derive(serde::Deserialize)]
    struct Synced {
        collection: String,
        created: Option<u64>,
        errors: Vec<String>,
    }
    let out = cx.host.service(&SYNC_JUDGE)?;
    let Ok(rows) = serde_json::from_str::<Vec<Synced>>(&out.stdout) else {
        return Ok(Vec::new());
    };
    let is_well = |row: &Synced| {
        row.errors.is_empty() && row.created.is_some_and(|left| !registered || left == 0)
    };
    let well = |name: &String| {
        rows.iter()
            .any(|row| row.collection == *name && is_well(row))
    };
    if !mine.iter().all(well) {
        return Ok(Vec::new());
    }
    Ok(rows
        .into_iter()
        .filter(|row| !row.errors.is_empty())
        .map(|row| row.collection)
        .collect())
}

/// Say what a collection that was not given its rights goes without.
fn say_left_out(cx: &Cx, source: &Source) {
    let (collection, root) = (&source.collection, &source.root);
    cx.say(&match source.configured {
        false => format!(
            "  The collection {collection} was not added: no right was given on {root}. The next \
             run of setup asks again; a tree the service user can read already is added with \
             `tapectl-op collection add`.",
        ),
        true => format!(
            "  The collection {collection} stays closed to the service user: its folders cannot \
             be archived until it can read {root}.",
        ),
    });
}

/// Give the rights, after one yes, and before it one for each collection
/// whose rights would turn on what others were given. Returns the collections
/// that got them.
fn give_rights(cx: &mut Cx, all: &[Grants]) -> Result<Vec<String>, StepError> {
    if all.is_empty() {
        return Ok(Vec::new());
    }
    cx.say(
        "  The service user has to read these trees. It is given POSIX ACL entries: no owner or \
         group changes, and no one else gets access but where that is said below. `ls -l` then \
         shows the entries in the group's place, so a program that wants a file private, as ssh \
         does its keys, may refuse one there. A file made there later takes its group's and \
         others' access from its folder, and no longer from its maker's umask. A large tree \
         takes a while.",
    );
    let mut agreed = Vec::new();
    for grants in all {
        for line in grants.describe() {
            cx.say(&format!("  {line}"));
        }
        if grants.reopened.count > 0
            && !cx.confirm("Turn that access on too, for the others it names?", false)?
        {
            say_left_out(cx, &grants.source);
            continue;
        }
        agreed.push(grants);
    }
    if agreed.is_empty() {
        return Ok(Vec::new());
    }
    let lines: Vec<String> = agreed.iter().flat_map(|grants| grants.lines(cx)).collect();
    if !cx.consent(&lines, "Give the service user these rights?")? {
        for grants in agreed {
            say_left_out(cx, &grants.source);
        }
        return Ok(Vec::new());
    }
    for grants in &agreed {
        grants.apply(cx)?;
    }
    Ok(agreed
        .iter()
        .map(|grants| grants.source.collection.clone())
        .collect())
}

/// Add the collections: the rights after one yes, `collection add`, a dry run
/// of the sync, and the sync after another.
fn collections(cx: &mut Cx, needs: &Needs, all: &[Grants]) -> Result<(), StepError> {
    let mut mine = give_rights(cx, all)?;
    for new in &needs.collections {
        if !mine.contains(&new.source.collection) {
            continue;
        }
        let depth = new.depth();
        if !cx
            .host
            .service(&add_collection_args(new, &depth))?
            .success()
        {
            return Err(StepError::refused(TenantsRefusal::CollectionRefused {
                collection: new.source.collection.clone(),
            }));
        }
        cx.say(&format!(
            "  added the collection {}: {}, tenant {}",
            new.source.collection, new.source.root, new.tenant
        ));
    }
    mine.extend(needs.unsynced.iter().cloned());
    if mine.is_empty() {
        return Ok(());
    }
    cx.say("  What a sync would register:");
    sync(cx, &SYNC_DRY, &mine)?;
    let question = "Register these units (each folder gets a .tapectl-unit.toml)?";
    if cx.confirm(question, true)? {
        sync(cx, &SYNC, &mine)
    } else {
        cx.say("  No unit was registered: `tapectl-op collection sync` does it.");
        Ok(())
    }
}

impl Step for Tenants {
    fn name(&self) -> &'static str {
        "tenants"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        if cx.service_side != ServiceSide::Ready {
            return Ok(StepState::Todo(not_known(cx)));
        }
        let mut needs = needs(cx)?;
        if needs.nothing() {
            return Ok(StepState::Done(done_note(cx, &needs)));
        }
        if cx.mode != Mode::DryRun {
            // `run` looks at the trees and the key files, once.
            return Ok(StepState::Todo(vec![
                "add what is missing of the tenants and collections".to_string(),
            ]));
        }
        refuse_missing_keys(cx, &needs.tenants)?;
        let all = examine(cx, &mut needs)?;
        let mut lines = Vec::new();
        if needs.tenants.iter().any(|new| new.key.is_some()) {
            lines.push(
                "hold every key file to what tapectl adopts, before the first tenant is added"
                    .to_string(),
            );
        }
        lines.extend(
            needs
                .tenants
                .iter()
                .map(|new| cx.host.service_line(&new.args())),
        );
        for grants in &all {
            lines.extend(grants.describe());
            lines.extend(grants.lines(cx));
        }
        for new in &needs.collections {
            let depth = new.depth();
            lines.push(cx.host.service_line(&add_collection_args(new, &depth)));
        }
        if !all.is_empty() || !needs.unsynced.is_empty() {
            lines.push(cx.host.service_line(&SYNC_DRY));
            lines.push(format!("ask, then {}", cx.host.service_line(&SYNC)));
        }
        lines.extend(needs.notes.iter().map(|note| format!("say: {note}")));
        Ok(StepState::Todo(lines))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        catalog_now(cx)?;
        let mut needs = needs(cx)?;
        // Every refusal comes before the first change.
        refuse_missing_keys(cx, &needs.tenants)?;
        let all = examine(cx, &mut needs)?;
        check_keys(cx, &needs.tenants)?;

        for new in &needs.tenants {
            cx.service_ok(&new.args())?;
            cx.say(&format!("  added the tenant {}", new.spec.name));
        }
        if let Some(from) = &cx.answers.adopt_keys_from {
            if !needs.tenants.is_empty() {
                cx.say(&format!(
                    "  note: the key files in {} are still there. Remove them once a backup \
                     that holds the keys exists (docs/keys-and-recovery.md).",
                    from.value
                ));
            }
        }
        for note in &needs.notes {
            cx.say(&format!("  note: {note}"));
        }
        collections(cx, &needs, &all)
    }
}

/// The lines of a dry run that could not ask what is there.
fn not_known(cx: &Cx) -> Vec<String> {
    let mut lines = vec![
        "which tenants and collections are there is not known until step 1 has run".to_string(),
    ];
    let names: Vec<&str> = cx.answers.tenants.iter().map(|t| t.name.as_str()).collect();
    if !names.is_empty() {
        lines.push(format!(
            "add the tenants that are missing: {}",
            names.join(", ")
        ));
    }
    for spec in &cx.answers.collections.value {
        lines.push(format!(
            "add the collection {} if it is missing: give the service user read on {} and write \
             on its unit folders, after one yes",
            spec.name, spec.root
        ));
    }
    lines
}

fn done_note(cx: &Cx, needs: &Needs) -> String {
    let tenants = catalog(cx)
        .ok()
        .flatten()
        .map_or(Vec::new(), |facts| facts.tenants.clone());
    let collections: Vec<&str> = configured(cx).iter().map(|c| c.name.as_str()).collect();
    let mut note = match tenants.is_empty() {
        true => "no tenant is asked for beside the operator".to_string(),
        false => format!("tenants {}", tenants.join(", ")),
    };
    note.push_str(&match collections.is_empty() {
        true => "; no collection is asked for".to_string(),
        false => format!("; collections {}", collections.join(", ")),
    });
    for more in &needs.notes {
        note.push_str(&format!("; note: {more}"));
    }
    note
}

#[cfg(test)]
mod tests;
