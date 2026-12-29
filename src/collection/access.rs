//! What `collection add` checks before it writes the table (ADR-0012 item
//! 206; the 1.9.0 coordinator's OQ23): that the user tapectl runs as (the
//! service user, under `tapectl-op`) can reach the root, read every folder
//! and file under it, and write each unit folder for its
//! `.tapectl-unit.toml` unless the collection keeps no dotfiles. The
//! kernel answers for that user (`faccessat` with the effective ids), so an
//! ACL counts as it will when `collection sync` and `snapshot create` run.
//!
//! Nothing is granted here: tapectl runs as the user that lacks the access.
//! When something fails, [`Access::grant`] gives the `setfacl` lines, and the
//! command refuses. `setup --system` runs the same ones
//! ([`tree_grants`]).

use std::path::{Path, PathBuf};

use nix::unistd::AccessFlags;
use walkdir::WalkDir;

use crate::config::CollectionConfig;
use crate::staging::exclude::Excludes;

/// How many failures of one kind are named; the walk stops reading the tree
/// after this many, since the grant covers the rest.
const SHOWN: usize = 5;

/// Root's commands that let `user` read the tree at `root`, what is added to
/// it later too, and, with `write_at`, write each folder that deep under it.
/// They are POSIX ACL entries: no owner or group is changed, and a mode only
/// in its group bits, which then show the entries' mask.
///
/// The order matters twice. The pass over the whole tree would take the write
/// on the unit folders away again. And **what opens the root is last**: when
/// they stop partway the root is still closed to `user`, so the next look
/// finds the access missing and asks for all of them again.
pub(crate) fn tree_grants(user: &str, root: &str, write_at: Option<usize>) -> Vec<Vec<String>> {
    let words = |argv: &[&str]| argv.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    let read = format!("u:{user}:rX");
    // What is in the root and not the root: `-P` passes over a link that is
    // named to it, as `-R` does over one it meets.
    let mut contents = words(&["find", root, "-mindepth", "1", "-maxdepth", "1", "-exec"]);
    contents.extend(words(&["setfacl", "-R", "-P", "-m", &read, "{}", "+"]));
    let mut commands = vec![contents];
    commands.push(words(&["setfacl", "-R", "-d", "-m", &read, root]));
    if let Some(depth) = write_at {
        commands.push(write_grant(user, root, depth));
    }
    commands.push(words(&["setfacl", "-m", &read, root]));
    commands
}

/// Root's command that lets `user` write each folder `depth` under `root`.
/// find hands setfacl as many folders as one command line holds, and begins
/// another, however many there are.
fn write_grant(user: &str, root: &str, depth: usize) -> Vec<String> {
    let (depth, write) = (depth.to_string(), format!("u:{user}:rwX"));
    let find = ["find", root, "-mindepth", &depth, "-maxdepth", &depth];
    let each = ["-type", "d", "-exec", "setfacl", "-m", &write, "{}", "+"];
    find.iter().chain(&each).map(|w| w.to_string()).collect()
}

/// What the user tapectl runs as may not do under one collection root.
#[derive(Debug, Clone)]
pub struct Access {
    user: String,
    root: PathBuf,
    unit_depth: usize,
    dotfiles: bool,
    /// Directories above the root it may not pass through.
    untraversable: Vec<PathBuf>,
    /// Folders and files under the root it may not read.
    unreadable: Vec<PathBuf>,
    /// Unit folders it may not write a dotfile into.
    unwritable: Vec<PathBuf>,
}

/// Whether this process (its effective ids) may `mode` `path`.
fn may(path: &Path, mode: AccessFlags) -> bool {
    nix::unistd::faccessat(None, path, mode, nix::fcntl::AtFlags::AT_EACCESS).is_ok()
}

/// Check `root` (canonical) for `lib`'s units.
pub fn check(root: &Path, lib: &CollectionConfig) -> Access {
    let unit_depth = lib.unit_depth.max(1);
    let mut access = Access {
        user: crate::unit::effective_user_name(),
        root: root.to_path_buf(),
        unit_depth,
        dotfiles: lib.dotfiles,
        untraversable: Vec::new(),
        unreadable: Vec::new(),
        unwritable: Vec::new(),
    };
    // `/` is passable for every user; each directory below it, down to the
    // root's parent, must be too.
    let mut ancestors: Vec<&Path> = root
        .ancestors()
        .skip(1)
        .filter(|a| a.parent().is_some())
        .collect();
    ancestors.reverse();
    access.untraversable = ancestors
        .into_iter()
        .filter(|a| !may(a, AccessFlags::X_OK))
        .map(Path::to_path_buf)
        .collect();
    if !access.untraversable.is_empty() {
        // Nothing below can be reached to be checked.
        return access;
    }

    let excludes = Excludes::new(root, &lib.exclude);
    let walk = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        // A unit folder the collection excludes is never a unit, so it is
        // never read.
        //
        // Above the unit depth a folder is pruned only when a DIRECTORY
        // pattern names it (`lost+found/`): that pattern excludes its whole
        // subtree, as sync's walk does. A plain pattern matches an
        // intermediate folder's name alone, so units below it would still be
        // looked for, and the folder stays checked (review11 A2, item 360).
        .filter_entry(|e| {
            if !e.file_type().is_dir() {
                return true;
            }
            if e.depth() == unit_depth {
                return !excludes.excludes_unit_dir(e.path());
            }
            !(e.depth() < unit_depth && excludes.dir_self_pattern(e.path()).is_some())
        });
    for entry in walk {
        if access.unreadable.len() >= SHOWN {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                let denied = err
                    .io_error()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied);
                // A directory the walk yielded, found unreadable, and then
                // failed to enter is named once.
                if let (true, Some(path)) = (denied, err.path()) {
                    if !access.unreadable.iter().any(|p| p == path) {
                        access.unreadable.push(path.to_path_buf());
                    }
                }
                continue;
            }
        };
        let ft = entry.file_type();
        if ft.is_symlink() {
            // Archived as a link: nothing behind it is read.
            continue;
        }
        let path = entry.path();
        let readable = match ft.is_dir() {
            true => may(path, AccessFlags::R_OK | AccessFlags::X_OK),
            false => may(path, AccessFlags::R_OK),
        };
        if !readable {
            access.unreadable.push(path.to_path_buf());
        }
        if access.dotfiles
            && ft.is_dir()
            && entry.depth() == unit_depth
            && !may(path, AccessFlags::W_OK | AccessFlags::X_OK)
            && access.unwritable.len() < SHOWN
        {
            access.unwritable.push(path.to_path_buf());
        }
    }
    access
}

impl Access {
    /// `None` when the user may do everything the collection needs;
    /// otherwise the refusal: the `setfacl` lines that grant it, to run as
    /// root, then what failed.
    pub fn grant(&self) -> Option<String> {
        if self.untraversable.is_empty() && self.unreadable.is_empty() && self.unwritable.is_empty()
        {
            return None;
        }
        let u = &self.user;
        let root = self.root.display().to_string();
        // What cannot be reached cannot be checked: every grant below it is
        // printed. A tree not wholly read may hide unit folders too.
        let blind = !self.untraversable.is_empty();
        let read = blind || !self.unreadable.is_empty();
        let write = self.dotfiles && (read || !self.unwritable.is_empty());

        let mut commands = Vec::new();
        if read {
            commands = tree_grants(u, &root, write.then_some(self.unit_depth));
        } else if write {
            commands.push(write_grant(u, &root, self.unit_depth));
        }
        // Last, as the root's own entry is: until then the tree stays closed.
        if blind {
            let mut way = vec!["setfacl".to_string(), "-m".into(), format!("u:{u}:x")];
            let dirs = self.untraversable.iter();
            way.extend(dirs.map(|d| d.display().to_string()));
            commands.push(way);
        }
        let shown = |word: &String| match word.as_str() {
            "{}" => word.clone(),
            word => crate::unit::shell_word(word),
        };
        let lines = commands.iter().map(|argv| {
            let words: Vec<String> = argv.iter().map(shown).collect();
            format!("sudo {}", words.join(" "))
        });

        let mut msg = format!(
            "user {u} cannot {} under {}, and tapectl cannot grant that itself. Grant it as \
             root, in this order (POSIX ACL entries: no owner or group is changed, and a mode \
             only in its group bits, which then show the entries' mask; an entry of someone else \
             that a mode held back takes effect again):",
            match (read, write) {
                (true, true) => "read everything and write each unit folder's .tapectl-unit.toml",
                (true, false) => "read everything",
                (false, _) => "write each unit folder's .tapectl-unit.toml",
            },
            self.root.display()
        );
        for line in lines {
            msg.push_str(&format!("\n  {line}"));
        }
        msg.push_str("\nthen run `tapectl collection add` again.");
        if write && !self.unwritable.is_empty() {
            msg.push_str(
                " For a source tapectl must not write, add it with --no-dotfiles instead: each \
                 unit is then known by its path.",
            );
        }
        msg.push_str(" What failed:");
        let named = |what: &str, paths: &[PathBuf]| -> Vec<String> {
            let mut out: Vec<String> = paths
                .iter()
                .take(SHOWN)
                .map(|p| format!("\n  cannot {what} {}", p.display()))
                .collect();
            if paths.len() >= SHOWN {
                out.push(format!("\n  (the first {SHOWN}; there may be more)"));
            }
            out
        };
        for line in named("pass through", &self.untraversable)
            .into_iter()
            .chain(named("read", &self.unreadable))
            .chain(named("write", &self.unwritable))
        {
            msg.push_str(&line);
        }
        Some(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn lib(root: &Path, dotfiles: bool) -> CollectionConfig {
        CollectionConfig {
            name: "photos".into(),
            root: root.display().to_string(),
            tenant: "t".into(),
            unit_depth: 1,
            exclude: vec!["skip*".into()],
            archive_set: None,
            dotfiles,
            snapshot_command: None,
            release_command: None,
        }
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Mode bits do not bind root (nor some filesystems): probe the real
    /// precondition, as `staging::clean`'s tests do, before asserting.
    fn modes_bind(dir: &Path) -> bool {
        let probe = dir.join("probe");
        std::fs::create_dir(&probe).unwrap();
        chmod(&probe, 0o500);
        let binds = std::fs::write(probe.join("x"), b"x").is_err();
        chmod(&probe, 0o700);
        std::fs::remove_dir_all(&probe).unwrap();
        binds
    }

    #[test]
    fn a_tree_the_user_may_read_and_write_needs_no_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a/f"), b"x").unwrap();
        assert!(check(&root, &lib(&root, true)).grant().is_none());
    }

    /// The four `setfacl` shapes, each only when needed, with the real user
    /// and the real paths; `--no-dotfiles` asks for no write.
    #[test]
    fn each_missing_access_prints_the_grant_that_fixes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        if !modes_bind(&root) {
            eprintln!("SKIPPED: directory modes do not bind this user (root?)");
            return;
        }
        let user = crate::unit::effective_user_name();
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::create_dir_all(root.join("skipped")).unwrap();
        chmod(&root.join("a"), 0o555);
        // An excluded folder is never a unit: neither read nor written.
        chmod(&root.join("skipped"), 0o000);

        let grant = check(&root, &lib(&root, true))
            .grant()
            .expect("a is unwritable");
        assert!(
            grant.contains(&format!(
                "sudo find {} -mindepth 1 -maxdepth 1 -type d -exec setfacl -m u:{user}:rwX {{}} +",
                root.display()
            )),
            "{grant}"
        );
        assert!(!grant.contains("-R"), "nothing unreadable: {grant}");
        assert!(grant.contains(&format!("cannot write {}", root.join("a").display())));
        assert!(grant.contains("--no-dotfiles"), "{grant}");
        assert!(check(&root, &lib(&root, false)).grant().is_none());

        chmod(&root.join("b"), 0o000);
        let grant = check(&root, &lib(&root, false))
            .grant()
            .expect("b is unreadable");
        assert!(
            grant.contains(&format!(
                "sudo find {} -mindepth 1 -maxdepth 1 -exec setfacl -R -P -m u:{user}:rX {{}} +",
                root.display()
            )),
            "{grant}"
        );
        assert!(grant.contains(&format!(
            "sudo setfacl -R -d -m u:{user}:rX {}",
            root.display()
        )));
        assert!(
            !grant.contains("rwX"),
            "--no-dotfiles: no write grant: {grant}"
        );
        let unreadable = format!("cannot read {}", root.join("b").display());
        assert_eq!(grant.matches(&unreadable).count(), 1, "named once: {grant}");

        for d in ["a", "b", "skipped"] {
            chmod(&root.join(d), 0o755);
        }
    }

    /// review11 A2 (item 360): above `unit_depth`, an unreadable folder named
    /// by a DIRECTORY exclude (`lost+found/`) is skipped, as sync's walk skips
    /// it; a plain pattern (`*.partial`) does not exclude what lies below, so
    /// the same unreadable folder stays refused.
    #[test]
    fn an_excluded_unreadable_folder_above_the_unit_depth_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        if !modes_bind(&root) {
            eprintln!("SKIPPED: directory modes do not bind this user (root?)");
            return;
        }
        std::fs::create_dir_all(root.join("show/ep1")).unwrap();
        std::fs::create_dir_all(root.join("lost+found")).unwrap();
        std::fs::create_dir_all(root.join("x.partial")).unwrap();
        chmod(&root.join("lost+found"), 0o000);
        chmod(&root.join("x.partial"), 0o000);
        let with = |exclude: &[&str]| {
            let mut c = lib(&root, false);
            c.unit_depth = 2;
            c.exclude = exclude.iter().map(|s| s.to_string()).collect();
            check(&root, &c).grant()
        };
        let dir_pattern = with(&["lost+found/", "x.partial/"]);
        let nothing = with(&[]);
        let plain = with(&["lost+found/", "*.partial"]);
        for d in ["lost+found", "x.partial"] {
            chmod(&root.join(d), 0o755);
        }
        assert!(dir_pattern.is_none(), "{dir_pattern:?}");
        // Positive controls: no exclude refuses both; a plain pattern still
        // refuses the folder it names.
        let nothing = nothing.expect("both unreadable");
        assert!(nothing.contains("lost+found"), "{nothing}");
        let plain = plain.expect("x.partial is only excluded by name");
        assert!(plain.contains("x.partial"), "{plain}");
        assert!(!plain.contains("lost+found"), "{plain}");
    }

    #[test]
    fn an_ancestor_the_user_cannot_pass_through_is_named_with_every_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        if !modes_bind(&top) {
            eprintln!("SKIPPED: directory modes do not bind this user (root?)");
            return;
        }
        let user = crate::unit::effective_user_name();
        let root = top.join("closed").join("photos");
        std::fs::create_dir_all(&root).unwrap();
        chmod(&top.join("closed"), 0o600);
        let grant = check(&root, &lib(&root, true)).grant().expect("blind");
        chmod(&top.join("closed"), 0o755);
        // What opens the root comes after the whole tree, and the way to it
        // last: lines that stop partway leave it closed, and are asked again.
        let (root, closed) = (root.display(), top.join("closed"));
        let lines: Vec<&str> = grant
            .lines()
            .filter_map(|line| line.strip_prefix("  sudo "))
            .collect();
        assert_eq!(
            lines,
            [
                format!(
                    "find {root} -mindepth 1 -maxdepth 1 -exec setfacl -R -P -m u:{user}:rX {{}} +"
                ),
                format!("setfacl -R -d -m u:{user}:rX {root}"),
                format!(
                    "find {root} -mindepth 1 -maxdepth 1 -type d -exec setfacl -m u:{user}:rwX \
                     {{}} +"
                ),
                format!("setfacl -m u:{user}:rX {root}"),
                format!("setfacl -m u:{user}:x {}", closed.display()),
            ]
        );
        assert!(!grant.contains("modes stay as they are"), "{grant}");
    }

    /// The operator guide shows this refusal, and a person may copy its lines.
    #[test]
    fn the_operator_guide_shows_the_refusal_as_it_is() {
        let root = Path::new("/media/movies");
        let access = Access {
            user: "tapectl".into(),
            root: root.into(),
            unit_depth: 1,
            dotfiles: true,
            untraversable: Vec::new(),
            unreadable: vec![root.join("Alien.1979")],
            unwritable: vec![root.join("Heat.1995")],
        };
        let guide = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/operator-guide.md");
        let guide = std::fs::read_to_string(guide).unwrap();
        let shown = format!("\nerror: {}\n```", access.grant().unwrap());
        assert!(guide.contains(&shown), "the guide does not show: {shown}");
    }
}
