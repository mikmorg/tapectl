//! The age the Heir Kit carries (ADR-0012 item 336, plan step 7b).
//!
//! Every tape tapectl 2.2.0 writes is sealed to post-quantum keys
//! (`mlkem768x25519`), which only age 1.3 or later reads; the age 1.2.1 that
//! Ubuntu 26.04 and Debian 13 install refuses the key file ("unknown identity
//! type"). So `key escrow-kit` puts one pinned release of age beside the
//! kit's RESTORE.sh: the `age` and `age-keygen` of age v1.3.2's
//! `linux-amd64` tarball, static Go programs that need no installation, with
//! that release's LICENSE (BSD 3-Clause, whose notice goes with every copy).
//!
//! The pins are in one place, [`HEIR_AGE`]: the tarball's URL and sha256
//! (the package's build and CI read it from here, held by a test below) and the sha256 and size of each program in it. The kit copies a
//! pair whose sha256s are the pins and nothing else: from `--age-dir`, or as
//! `command -v` would find them on PATH ([`AgeSource`]). Tests pass their own
//! [`AgePins`] for small stand-in files.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Result, TapectlError};

/// One release of age, pinned: what the kit copies and what its sheet names.
#[derive(Debug, Clone, Copy)]
pub struct AgePins<'a> {
    /// The release's tag, as `age --version` prints it (`v1.3.2`).
    pub tag: &'a str,
    /// The release tarball the programs come from.
    pub tarball_url: &'a str,
    /// Its sha256 (hex).
    pub tarball_sha256: &'a str,
    /// The machine type the programs are built for.
    pub arch: &'a str,
    /// sha256 (hex) and size of the tarball's `age/age`.
    pub age_sha256: &'a str,
    pub age_bytes: u64,
    /// sha256 (hex) and size of the tarball's `age/age-keygen`.
    pub keygen_sha256: &'a str,
    pub keygen_bytes: u64,
    /// The tarball's `age/LICENSE`, carried with the programs.
    pub license: &'a [u8],
    /// Its sha256 (hex).
    pub license_sha256: &'a str,
}

impl AgePins<'_> {
    /// The version without the tag's `v`: `1.3.2`.
    pub fn version(&self) -> &str {
        self.tag.trim_start_matches('v')
    }
}

/// age v1.3.2's `linux-amd64` release, measured by the coordinator from the
/// tarball. A new release is a new pin here and nowhere else:
/// `packaging/build.sh` and CI read this constant
/// (`this_is_the_one_pin_of_age`).
pub const HEIR_AGE: AgePins<'static> = AgePins {
    tag: "v1.3.2",
    tarball_url:
        "https://github.com/FiloSottile/age/releases/download/v1.3.2/age-v1.3.2-linux-amd64.tar.gz",
    tarball_sha256: "cbe24006683f8eb669266162894b9a522a1af52f2665fbc63a4bb032ed26ac10",
    arch: "x86_64",
    age_sha256: "eb7dd1b518f0a307c99cd97782623c5321da049154b04acd2d98d21aa7bc9b2c",
    age_bytes: 6_977_014,
    keygen_sha256: "0a0009db842259d6717f7eeb30acb6b90d2a2eb924c6acd0a0db0ca1f1537899",
    keygen_bytes: 4_051_278,
    license: include_bytes!("age-LICENSE"),
    license_sha256: "afbdb4e07a359499db587ae632815809b1fc1670a92d5449af112ce9a67833a2",
};

/// The tarball's file name, the last part of its URL.
pub fn tarball_name(pins: &AgePins) -> String {
    pins.tarball_url
        .rsplit('/')
        .next()
        .unwrap_or(pins.tarball_url)
        .to_string()
}

/// Where `key escrow-kit` looks for the age it copies.
#[derive(Debug, Clone, Copy)]
pub enum AgeSource<'a> {
    /// `age` and `age-keygen` as `command -v` finds them in this PATH value
    /// (the process's, in production): the first executable of that name.
    Path(Option<&'a OsStr>),
    /// `--age-dir DIR`: `DIR/age` and `DIR/age-keygen`, e.g. the `age`
    /// directory the release tarball unpacks to.
    Dir(&'a Path),
    /// `--without-age`: the kit carries no age, and its sheet says where to
    /// get it.
    Without,
}

/// The pair to copy, checked against the pins.
#[derive(Debug, Clone)]
pub struct AgeFound {
    pub age: PathBuf,
    pub age_keygen: PathBuf,
}

/// The `age-keygen` the package installs, which is on no `PATH`
/// (`docs/design/v2.6-install-plan.md` 4.3).
pub const PACKAGED_KEYGEN: &str = "/usr/lib/tapectl/age-keygen";

/// The command that checks a paper copy of the escrow secret, typed on its
/// stdin. On a packaged host it names the package's program: a bare name
/// that is not found, or that is an age before 1.3, ends at once, and the
/// secret is then typed at the shell's prompt, into its history.
pub fn paper_check_command() -> String {
    check_command_with(Path::new(PACKAGED_KEYGEN))
}

fn check_command_with(packaged: &Path) -> String {
    match packaged.is_file() {
        true => format!("{} -y | sha256sum", packaged.display()),
        false => "age-keygen -y | sha256sum".to_string(),
    }
}

/// The first executable `name` in `path`, as `command -v` finds it: each
/// entry in order, an empty entry being the current directory; a regular
/// file (after symlinks) with an execute bit set.
pub fn find_on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = path?;
    std::env::split_paths(path).find_map(|dir| {
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        let candidate = dir.join(name);
        let meta = fs::metadata(&candidate).ok()?;
        (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(candidate)
    })
}

/// sha256 (hex) of the file at `path`, following a symlink.
pub fn sha256_of_file(path: &Path) -> std::io::Result<String> {
    let mut hashing = crate::util::HashingReader::new(fs::File::open(path)?);
    std::io::copy(&mut hashing, &mut std::io::sink())?;
    Ok(hashing.finalize_hex())
}

/// Where `source` says the program `name` is: `command -v`'s answer for a
/// PATH, `DIR/name` when it is a file for `--age-dir`.
fn locate(source: AgeSource, name: &str) -> Option<PathBuf> {
    match source {
        AgeSource::Without => None,
        AgeSource::Path(path) => find_on_path(name, path),
        AgeSource::Dir(dir) => {
            let p = dir.join(name);
            fs::metadata(&p).is_ok_and(|m| m.is_file()).then_some(p)
        }
    }
}

/// What the check saw of one program.
enum Looked {
    NotFound,
    Unreadable(PathBuf, String),
    Hashed(PathBuf, String),
}

/// Find `age` and `age-keygen` where `source` says, and check each against
/// its pin. `Ok(None)` for [`AgeSource::Without`]. A refusal names what was
/// looked at (each path and its sha256, or "not found"), the pins, and the
/// remedy. Writes nothing.
pub fn check(source: AgeSource, pins: &AgePins) -> Result<Option<AgeFound>> {
    let where_ = match source {
        AgeSource::Without => return Ok(None),
        AgeSource::Path(_) => "on PATH".to_string(),
        AgeSource::Dir(dir) => format!("in --age-dir {}", dir.display()),
    };
    let look = |name: &str| match locate(source, name) {
        None => Looked::NotFound,
        Some(p) => match sha256_of_file(&p) {
            Ok(sha) => Looked::Hashed(p, sha),
            Err(e) => Looked::Unreadable(p, e.to_string()),
        },
    };
    let age = look("age");
    let keygen = look("age-keygen");
    let matches = |l: &Looked, pin: &str| matches!(l, Looked::Hashed(_, sha) if sha == pin);
    if matches(&age, pins.age_sha256) && matches(&keygen, pins.keygen_sha256) {
        let (Looked::Hashed(age, _), Looked::Hashed(age_keygen, _)) = (age, keygen) else {
            unreachable!("both matched");
        };
        return Ok(Some(AgeFound { age, age_keygen }));
    }
    let line = |name: &str, l: &Looked, pin: &str| match l {
        Looked::NotFound => format!("  {name:<11} not found {where_}; the pin is sha256 {pin}"),
        Looked::Unreadable(p, e) => format!(
            "  {name:<11} {} could not be read ({e}); the pin is sha256 {pin}",
            p.display()
        ),
        Looked::Hashed(p, sha) if sha == pin => {
            format!("  {name:<11} {} has sha256 {sha}, the pin", p.display())
        }
        Looked::Hashed(p, sha) => format!(
            "  {name:<11} {} has sha256 {sha}, not the pin {pin}",
            p.display()
        ),
    };
    Err(TapectlError::Other(format!(
        "the Heir Kit carries age {tag}, the release this tapectl pins (ADR-0012 item 336): \
         its tapes are sealed to post-quantum keys, which only age 1.3 or later reads, and \
         the kit holds the one build whose sha256 it can state. What it found {where_}:\n\
         {age_line}\n\
         {keygen_line}\n\
         Install age {tag} from its release tarball, {url} (sha256 {tarball_sha}), and give \
         --age-dir the age directory it unpacks to, or put that directory first on PATH; or \
         give --without-age to make a kit without age, whose sheet then says where to get it.",
        tag = pins.tag,
        age_line = line("age", &age, pins.age_sha256),
        keygen_line = line("age-keygen", &keygen, pins.keygen_sha256),
        url = pins.tarball_url,
        tarball_sha = pins.tarball_sha256,
    )))
}

/// A file the kit wrote, as it reads back.
#[derive(Debug, Clone)]
pub struct KitFile {
    pub path: PathBuf,
    /// Hex sha256 of the file in the kit, read back from the disk.
    pub sha256: String,
    /// Its size in bytes.
    pub bytes: u64,
}

/// The names the kit gives the age it carries, in the kit's folder.
pub const KIT_AGE_FILES: [&str; 3] = ["age", "age-keygen", "age-LICENSE"];

/// A kit without age (`--without-age`) made into a folder that holds an
/// earlier kit's age: remove that kit's [`KIT_AGE_FILES`], and only those,
/// so the folder holds what its sheet says. Returns what was removed. A
/// directory of one of those names is not a file a kit wrote, and is an
/// error that names it.
pub fn remove_earlier(out_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for name in KIT_AGE_FILES {
        let p = out_dir.join(name);
        match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(TapectlError::Other(format!(
                    "could not look at {} in the kit's folder: {e}",
                    p.display()
                )))
            }
            Ok(m) if m.is_dir() => {
                return Err(TapectlError::Other(format!(
                    "{} is a directory, not the file an earlier kit wrote; this kit carries \
                     no age (--without-age), and its folder must not hold one under that \
                     name. Move it away and run this again",
                    p.display()
                )))
            }
            Ok(_) => {
                fs::remove_file(&p).map_err(|e| {
                    TapectlError::Other(format!(
                        "could not remove an earlier kit's {} (this kit carries no age, \
                         --without-age, so its folder must not hold one): {e}",
                        p.display()
                    ))
                })?;
                removed.push(p);
            }
        }
    }
    Ok(removed)
}

/// The age the kit carries: its two programs and its licence.
#[derive(Debug, Clone)]
pub struct AgeCopy {
    /// The release's tag (`v1.3.2`).
    pub tag: String,
    pub age: KitFile,
    pub age_keygen: KitFile,
    /// `age-LICENSE`, mode 0644.
    pub license: KitFile,
}

/// Copy the checked pair into `out_dir` as `age` and `age-keygen` (mode
/// 0755) and write `age-LICENSE` (mode 0644), each read back and held to its
/// pin. On any failure every one of the three is removed, so no file is
/// left that a sheet could be taken to describe.
pub fn copy_into(found: &AgeFound, out_dir: &Path, pins: &AgePins) -> Result<AgeCopy> {
    let dests = KIT_AGE_FILES.map(|name| out_dir.join(name));
    let result = (|| {
        let age = copy_one(&found.age, &dests[0], pins.age_sha256)?;
        let age_keygen = copy_one(&found.age_keygen, &dests[1], pins.keygen_sha256)?;
        let license = write_license(&dests[2], pins)?;
        Ok(AgeCopy {
            tag: pins.tag.to_string(),
            age,
            age_keygen,
            license,
        })
    })();
    if result.is_err() {
        for d in &dests {
            let _ = fs::remove_file(d);
        }
    }
    result
}

/// Copy `src` to `dest` as an executable and hold the copy to `pin`. When
/// `src` IS `dest` (a `--age-dir` or PATH entry that is the kit's own
/// folder), nothing is copied: `fs::copy` onto itself would truncate it.
fn copy_one(src: &Path, dest: &Path, pin: &str) -> Result<KitFile> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let fail = |e: String| {
        TapectlError::Other(format!(
            "could not copy {} into the kit as {}: {e}",
            src.display(),
            dest.display()
        ))
    };
    let same = match (fs::metadata(src), fs::metadata(dest)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    };
    if !same {
        fs::copy(src, dest).map_err(|e| fail(e.to_string()))?;
    }
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755))
        .map_err(|e| fail(e.to_string()))?;
    read_back(dest, pin).map_err(fail)
}

/// Write the pinned LICENSE bytes to `dest`, mode 0644, held to their pin.
fn write_license(dest: &Path, pins: &AgePins) -> Result<KitFile> {
    use std::os::unix::fs::PermissionsExt;
    let fail = |e: String| {
        TapectlError::Other(format!(
            "could not write age's LICENSE into the kit as {}: {e}",
            dest.display()
        ))
    };
    fs::write(dest, pins.license).map_err(|e| fail(e.to_string()))?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o644))
        .map_err(|e| fail(e.to_string()))?;
    read_back(dest, pins.license_sha256).map_err(fail)
}

/// Hash `dest` as it lies in the kit and hold it to `pin`.
fn read_back(dest: &Path, pin: &str) -> std::result::Result<KitFile, String> {
    let mut hashing =
        crate::util::HashingReader::new(fs::File::open(dest).map_err(|e| e.to_string())?);
    let bytes = std::io::copy(&mut hashing, &mut std::io::sink()).map_err(|e| e.to_string())?;
    let sha256 = hashing.finalize_hex();
    if sha256 != pin {
        return Err(format!(
            "the copy reads back with sha256 {sha256}, not the pin {pin}"
        ));
    }
    Ok(KitFile {
        path: dest.to_path_buf(),
        sha256,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(bytes))
    }

    /// The LICENSE carried is the release's, byte for byte (BSD 3-Clause:
    /// its notice goes with every binary copy).
    #[test]
    fn the_license_bytes_are_the_pinned_release_license() {
        assert_eq!(sha256_hex(HEIR_AGE.license), HEIR_AGE.license_sha256);
        assert_eq!(HEIR_AGE.license.len(), 2975);
        let text = std::str::from_utf8(HEIR_AGE.license).unwrap();
        assert!(text.contains("Redistribution and use in source and binary forms"));
    }

    /// The pin is here alone: what downloads age, the package's build and
    /// CI's heir job, reads it from this file and holds no copy of its own.
    /// (The control: this file holds the value the search looks for.)
    #[test]
    fn this_is_the_one_pin_of_age() {
        let read = |rel: &str| {
            fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
                .unwrap_or_else(|e| panic!("read {rel}: {e}"))
        };
        let pins = [
            HEIR_AGE.tarball_url,
            HEIR_AGE.tarball_sha256,
            HEIR_AGE.age_sha256,
            HEIR_AGE.keygen_sha256,
        ];
        let here = read("src/crypto/heir_age.rs");
        for pin in pins {
            assert_eq!(here.matches(pin).count(), 1, "{pin}");
        }
        for reader in ["packaging/build.sh", ".github/workflows/ci.yml"] {
            let text = read(reader);
            assert!(text.contains("src/crypto/heir_age.rs"), "{reader}");
            assert!(
                !text.contains("FiloSottile/age/releases/download"),
                "{reader} names a release of its own"
            );
            for pin in pins {
                assert!(!text.contains(pin), "{reader} holds {pin}");
            }
        }
        assert_eq!(tarball_name(&HEIR_AGE), "age-v1.3.2-linux-amd64.tar.gz");
        assert_eq!(HEIR_AGE.version(), "1.3.2");
    }

    /// `command -v`'s order: the first entry that has an executable file of
    /// that name; a non-executable one is passed over; a symlink is followed.
    #[test]
    fn find_on_path_takes_the_first_executable_like_command_v() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        for d in [&a, &b, &c] {
            fs::create_dir(d).unwrap();
        }
        fs::write(a.join("age"), b"not executable").unwrap();
        fs::set_permissions(a.join("age"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(c.join("age"), b"the real one").unwrap();
        fs::set_permissions(c.join("age"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(c.join("age"), b.join("age")).unwrap();
        let path = std::env::join_paths([&a, &b, &c]).unwrap();
        assert_eq!(find_on_path("age", Some(&path)), Some(b.join("age")));
        assert_eq!(find_on_path("age-keygen", Some(&path)), None);
        assert_eq!(find_on_path("age", None), None);
        // A directory of that name is not a program.
        fs::create_dir(a.join("age-keygen")).unwrap();
        assert_eq!(find_on_path("age-keygen", Some(&path)), None);
    }

    /// The package's program is named by its path where it is there.
    #[test]
    fn the_paper_check_names_the_packaged_program() {
        let dir = tempfile::tempdir().unwrap();
        let keygen = dir.path().join("age-keygen");
        assert_eq!(check_command_with(&keygen), "age-keygen -y | sha256sum");
        std::fs::write(&keygen, "").unwrap();
        assert_eq!(
            check_command_with(&keygen),
            format!("{} -y | sha256sum", keygen.display())
        );
        let places = crate::setup::system::places::SystemPlaces::host();
        assert_eq!(places.age_keygen(), Path::new(PACKAGED_KEYGEN));
    }
}
