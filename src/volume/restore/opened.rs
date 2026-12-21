//! Folders a restore opens to their owner while it writes into them, and gives
//! back their mode when it is done (review 15 B4a-2, ADR-0012 item 365).
//!
//! GNU tar gives a folder its recorded mode when its run ends, the fatal
//! "Unexpected EOF" end of a run tapectl cut included. A folder recorded
//! without owner write (0555: a copied CD, a Go module cache, any `chmod -R
//! a-w` tree) is then sealed against a user who is not root, the service
//! user's normal case: the next tar run cannot make the members after a cut
//! in it, a cut member's partial file cannot be removed from it, and the
//! repair cannot install a file into it. Each such folder is recorded,
//! opened (`u+wx`) and given its recorded mode back when the [`Opened`] goes,
//! the way tar's own delayed set-stat works within one run. The end state is
//! what tar left. Root writes into any folder, and is changed nothing for.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The owner's write and search bits.
const OWNER_WX: u32 = 0o300;

/// Folders opened, with the mode each had, in the order they were opened.
#[derive(Default)]
pub(super) struct Opened {
    dirs: Vec<(PathBuf, u32)>,
}

fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

impl Opened {
    /// Open `dir` if it is a folder (never through a symbolic link) that
    /// lacks owner write or search.
    pub(super) fn open_dir(&mut self, dir: &Path) {
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return;
        };
        if !meta.is_dir() || is_root() {
            return;
        }
        let mode = meta.permissions().mode() & 0o7777;
        if mode & OWNER_WX == OWNER_WX {
            return;
        }
        if std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | OWNER_WX)).is_ok() {
            self.dirs.push((dir.to_path_buf(), mode));
        }
    }

    /// Open every folder at or under `root` that lacks owner write or
    /// search, never following a symbolic link.
    pub(super) fn open_tree(&mut self, root: &Path) {
        if is_root() {
            return;
        }
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            self.open_dir(&dir);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    pending.push(entry.path());
                }
            }
        }
    }

    /// Open `root` and every folder between it and `path`'s parent.
    pub(super) fn open_parents(&mut self, root: &Path, path: &Path) {
        let Some(parent) = path.parent() else {
            return;
        };
        let Ok(below) = parent.strip_prefix(root) else {
            return;
        };
        let mut at = root.to_path_buf();
        self.open_dir(&at);
        for component in below.components() {
            at.push(component);
            self.open_dir(&at);
        }
    }

    /// Do not give `dir` its old mode back: something set the mode it is
    /// to keep (the repair's recorded metadata of a folder it filled).
    pub(super) fn forget(&mut self, dir: &Path) {
        self.dirs.retain(|(d, _)| d != dir);
    }

    /// Give every folder opened its mode back, the last opened first.
    pub(super) fn close(&mut self) {
        while let Some((dir, mode)) = self.dirs.pop() {
            if let Err(e) = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)) {
                tracing::warn!(folder = %dir.display(), "its recorded mode could not be put back: {e}");
            }
        }
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.close();
    }
}
