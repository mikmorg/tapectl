//! The Heir Kit generator (ADR-0005, contents ratified in ADR-0009, issue #69).
//!
//! This module produces the *artifacts*. It deliberately stops there: the
//! ceremony that gives them their value — printing, sealing into
//! tamper-evident envelopes, distributing across at least two independent
//! failure domains — is physical and belongs to the operator. Issue #69 sat
//! deferred on the belief that the whole of it needed a person; that covered
//! only the second half.
//!
//! Eight files land in the output directory: five with `--without-age`, and
//! one more with `--static-binary`.
//!
//! | file | what it is |
//! |---|---|
//! | `COVER.txt` | The plain-text cover sheet. The artifact with the decades-scale claim: no browser, no tooling, readable with `cat`. Carries the escrow IDENTITY (the public half: a post-quantum key of 1,959 characters printed whole, and its sha256 FINGERPRINT, which is what a person compares; ADR-0012 item 336) and a boxed hand-fill area for the escrow SECRET (77 characters, `AGE-SECRET-KEY-PQ-1` and 58 cells), which `tapectl init` printed once and nothing on this machine holds (ADR-0005, issue #341). The public half decrypts nothing; the sheet says so and tells the operator to write the secret in. It also names the drives that read the sealed volumes' media generations ([`Generation::can_read`], issue #448), lists the places the catalog shelves them beside a hand-fill "Tapes are at" box, and gives RESTORE.sh's tool list. |
//! | `escrow-kit.html` | The same content, self-contained, with the identity as an inline SVG QR (the key's exact text, at least half a millimetre a module when printed) and print styling. Exists so the ceremony is one keystroke, because ADR-0005 requires repeating it after every write session and a ceremony with friction is one that gets skipped. |
//! | `catalog.db.age` | The **full** `tapectl.db`, age-encrypted to the escrow recipient. |
//! | `RESTORE.sh` | The heir's restore script exactly as this build writes it as File 2 of every tape ([`crate::volume::heir::RESTORE_SH`], never a second copy), mode 0755 (ADR-0012 item 317). It reads every Layout 3 tape written by its own release or an earlier one (`tests/recorded_tape.rs` holds that for an older tape), so when a tape's own File 2 does not read, the heir runs the kit's in its place. The cover sheet and the HTML page name it with its size and sha256. |
//! | `tapectl-<version>` | A copy of the tapectl program that generated the kit (`std::env::current_exe`), mode 0755, so the heir's one tool for reading around a damaged slice does not depend on a repository still existing (ADR-0012 item 109, #485). The cover sheet and the HTML page name it with its size and sha256. |
//! | `tapectl-<version>-x86_64-linux-musl` | Only with `--static-binary FILE`: the release's static build of the same version (ADR-0012 items 230, 234; #486), checked to be a static ELF for x86_64 whose `--version` is this tapectl's and that opens a catalog on the machine making the kit (`init` in a throwaway home; ADR-0012 item 339), mode 0755. The sheets name it first, with its size and sha256, as the one to try on a different Linux. |
//! | `age`, `age-keygen` | The pinned static age the tapes need (ADR-0012 item 336, [`crate::crypto::heir_age`]): age 1.3.2's `linux-amd64` programs, mode 0755, copied from `--age-dir DIR` or from PATH as `command -v` finds them, and only when each one's sha256 is the pin (refused before anything is written otherwise). Every tape 2.2.0 writes is sealed to post-quantum keys, which only age 1.3 or later reads. The sheets name both with size and sha256 and tell the heir to run the kit's own. Not with `--without-age`: then the sheets say the kit carries no age and name the release tarball by its URL and sha256, and an earlier kit's `age`, `age-keygen` and `age-LICENSE` in the folder are removed, so it holds what its sheet says. |
//! | `age-LICENSE` | With `age`: the release's LICENSE (BSD 3-Clause), mode 0644, whose notice goes with every copy of the programs. |
//!
//! **The static binary (#486).** A copy of a dynamically linked tapectl runs
//! only where its C library does. When the running program is itself static
//! (an ELF with no `PT_INTERP` program header, [`elf_facts`]) its copy is the
//! static binary and the sheet says so; there is no second file. When it is
//! not, and no `--static-binary` was given, the sheet names the release asset
//! by its URL ([`static_asset_url`]) and says to check it against that
//! release's `SHA256SUMS`: the kit states a sha256 only for a file it holds.
//!
//! **Why the full database and not #83's filtered `catalog.db`** (ADR-0009):
//! the filtered schema was designed to ride *on tape*, where the sacred
//! invariant forbids tenant and unit names in plaintext, so it carries no
//! `locations` and no `cartridges`. An heir holding it could enumerate what
//! the archive contains but could not learn which cartridge to fetch or which
//! building it is in — the one question the kit exists to answer. It is safe
//! to escrow the whole database because it holds **no secret material**: only
//! `tenants.public_key` is stored, and every private half is a file under
//! `keys/`.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::config::TapectlPaths;
use crate::crypto::heir_age::{self, AgeCopy, AgePins, AgeSource, HEIR_AGE};
use crate::db::{events, queries};
use crate::error::{Result, TapectlError};
use crate::media::Generation;

/// What a generation produced, for the CLI to render.
#[derive(Debug)]
pub struct KitReport {
    pub out_dir: PathBuf,
    pub cover_txt: PathBuf,
    pub html: PathBuf,
    pub catalog_age: PathBuf,
    /// `RESTORE.sh` in the output directory: this build's File 2 (item 317).
    pub restore_sh: PathBuf,
    /// Its sha256 (hex), read back from the file, as the cover sheet names it.
    pub restore_sh_sha256: String,
    /// Its size in bytes, as the cover sheet names it.
    pub restore_sh_bytes: u64,
    /// The copy of the tapectl program that generated the kit (#485), in the
    /// output directory as `tapectl-<version>`.
    pub tapectl_copy: PathBuf,
    /// Its sha256 (hex), read back from the copy, as the cover sheet names it.
    pub tapectl_sha256: String,
    /// Its size in bytes, as the cover sheet names it.
    pub tapectl_bytes: u64,
    /// The copy is a static program (#486): it is the static binary, and no
    /// second file was written.
    pub program_is_static: bool,
    /// The static binary `--static-binary` put in the kit (#486), when the
    /// running program is not static.
    pub static_copy: Option<StaticCopy>,
    /// Where the release's static binary is, when the kit holds none: the
    /// running program is not static and no `--static-binary` was given.
    pub static_url: Option<String>,
    /// The age the kit carries (item 336): `age`, `age-keygen` and
    /// `age-LICENSE`. `None` with `--without-age`.
    pub age_copy: Option<AgeCopy>,
    /// The release the sheet names for the heir to fetch, when the kit
    /// carries no age (`--without-age`).
    pub age_release: Option<AgeRelease>,
    /// An earlier kit's `age`, `age-keygen` and `age-LICENSE` that a kit
    /// without age removed from its folder (item 336).
    pub age_removed: Vec<PathBuf>,
    /// `tapectl-*` files in the folder that this kit did not write (an
    /// earlier kit's `tapectl-<version>`, or its static build when this one
    /// carries none), removed so the folder holds what its sheet says
    /// (UX-4, ADR-0012 item 339).
    pub programs_removed: Vec<PathBuf>,
    /// Anything else in the folder that is not a file the kit writes: named
    /// for the operator and left as it is (UX-4).
    pub other_files: Vec<PathBuf>,
    /// The static build of this release that an earlier kit left in the
    /// folder, removed because it failed the check a `--static-binary` is
    /// held to, with that check's words (KIT-3, ADR-0012 item 341). One that
    /// passes is kept and named, as [`KitReport::static_copy`].
    pub static_dropped: Option<StaticDropped>,
    /// The mode an existing folder had before the kit made it 0700, when
    /// that changed it (KIT-1, item 341); `None` for a folder the kit made,
    /// or one already 0700.
    pub folder_mode_was: Option<u32>,
    /// The programs the kit wrote (RESTORE.sh, `age`, `age-keygen`,
    /// `tapectl-*`) whose mode, read back, lacks the execute bits it was
    /// given (HEIR-2, ADR-0012 item 339): a FAT or exFAT medium keeps none.
    pub not_executable: Vec<PathBuf>,
    /// Size of the encrypted catalog bundle, so the operator can sanity-check
    /// that something real was written before carrying it to a printer.
    pub catalog_bytes: u64,
    pub escrow_public_key: String,
    /// Volumes sealed at generation time. Recorded on the event so the
    /// staleness check has a baseline to compare against.
    pub sealed_volumes: i64,
}

/// The age release a kit without age names (item 336): where to get it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgeRelease {
    /// The release's tag (`v1.3.2`).
    pub tag: String,
    pub tarball_url: String,
    pub tarball_sha256: String,
}

/// The age a kit carries: where to look for it and the pins it is held to
/// (item 336). Production holds it to [`HEIR_AGE`]; tests to their own.
#[derive(Debug, Clone, Copy)]
pub struct KitAge<'a> {
    pub source: AgeSource<'a>,
    pub pins: &'a AgePins<'a>,
}

impl KitAge<'static> {
    /// `--without-age`, the release named on the sheet being [`HEIR_AGE`].
    pub const WITHOUT: KitAge<'static> = KitAge {
        source: AgeSource::Without,
        pins: &HEIR_AGE,
    };
}

/// The static binary `--static-binary` put in the kit (#486).
#[derive(Debug, Clone)]
pub struct StaticCopy {
    /// `tapectl-<version>-x86_64-linux-musl` in the kit directory.
    pub path: PathBuf,
    /// Hex sha256 of the copy in the kit, read back from the disk.
    pub sha256: String,
    /// Its size in bytes.
    pub bytes: u64,
}

/// A static build the kit found in its folder and removed (KIT-3, ADR-0012
/// item 341): where it was, and why it failed the check.
#[derive(Debug, Clone)]
pub struct StaticDropped {
    pub path: PathBuf,
    pub reason: String,
}

/// The release asset's name for this version's static build, as
/// `.github/workflows/release.yml` attaches it (ADR-0012 item 230).
pub fn static_asset_name() -> String {
    format!("tapectl-{}-x86_64-linux-musl", env!("CARGO_PKG_VERSION"))
}

/// Where the release keeps this version's static build.
pub fn static_asset_url() -> String {
    format!(
        "https://github.com/mikmorg/tapectl/releases/download/v{}/{}",
        env!("CARGO_PKG_VERSION"),
        static_asset_name()
    )
}

/// What an ELF file's header says, as far as the kit cares (#486).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfFacts {
    /// No `PT_INTERP` program header: the kernel runs it without a dynamic
    /// loader, so it needs no library from the machine (static or static-pie).
    pub is_static: bool,
    /// Built for x86-64 (`e_machine` 62).
    pub x86_64: bool,
}

/// Read `path`'s ELF header and program headers. `Ok(None)` when it is not
/// an ELF file at all (a script, a truncated download).
pub fn elf_facts(path: &Path) -> std::io::Result<Option<ElfFacts>> {
    use std::io::{Seek, SeekFrom};
    const PT_INTERP: u32 = 3;
    const EM_X86_64: u16 = 62;

    let mut f = fs::File::open(path)?;
    let mut ident = [0u8; 64];
    let n = read_up_to(&mut f, &mut ident)?;
    if n < 52 || ident[..4] != [0x7f, b'E', b'L', b'F'] {
        return Ok(None);
    }
    let wide = match ident[4] {
        1 => false,
        2 => true,
        _ => return Ok(None),
    };
    let little = match ident[5] {
        1 => true,
        2 => false,
        _ => return Ok(None),
    };
    if wide && n < 64 {
        return Ok(None);
    }
    let u16_at = |b: &[u8], o: usize| {
        let a = [b[o], b[o + 1]];
        if little {
            u16::from_le_bytes(a)
        } else {
            u16::from_be_bytes(a)
        }
    };
    let u32_at = |b: &[u8], o: usize| {
        let a = [b[o], b[o + 1], b[o + 2], b[o + 3]];
        if little {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        }
    };
    let machine = u16_at(&ident, 18);
    let (phoff, phentsize, phnum) = if wide {
        let mut a = [0u8; 8];
        a.copy_from_slice(&ident[32..40]);
        let off = if little {
            u64::from_le_bytes(a)
        } else {
            u64::from_be_bytes(a)
        };
        (off, u16_at(&ident, 54), u16_at(&ident, 56))
    } else {
        (
            u64::from(u32_at(&ident, 28)),
            u16_at(&ident, 42),
            u16_at(&ident, 44),
        )
    };
    let mut is_static = true;
    if phnum > 0 {
        if (phentsize as usize) < 4 {
            return Ok(None);
        }
        // T3-5: the header's own fields size the buffer only once they fit
        // inside the file (a damaged or hostile header asks for ~4 GiB).
        let Some(table_len) = program_table_len(phoff, phentsize, phnum, f.metadata()?.len())
        else {
            return Ok(None);
        };
        let mut table = vec![0u8; table_len];
        f.seek(SeekFrom::Start(phoff))?;
        if read_up_to(&mut f, &mut table)? < table.len() {
            return Ok(None);
        }
        is_static = !table
            .chunks_exact(phentsize as usize)
            .any(|ph| u32_at(ph, 0) == PT_INTERP);
    }
    Ok(Some(ElfFacts {
        is_static,
        x86_64: machine == EM_X86_64,
    }))
}

/// The byte length of the program header table, or `None` when it does not
/// lie wholly inside a file of `file_len` bytes. Checked before anything is
/// allocated from the header's own fields.
fn program_table_len(phoff: u64, phentsize: u16, phnum: u16, file_len: u64) -> Option<usize> {
    let len = u64::from(phentsize) * u64::from(phnum);
    (phoff.checked_add(len)? <= file_len).then_some(len as usize)
}

/// `read` until `buf` is full or the file ends; the bytes read.
fn read_up_to(f: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// The version a tapectl program reports: the second word of the first line
/// of `<program> --version` (`tapectl 1.9.1 (v1.9.1, 2026-11-10)`).
pub fn version_by_running(program: &Path) -> Result<String> {
    let out = std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            TapectlError::Other(format!(
                "could not run {} --version: {e}",
                program.display()
            ))
        })?;
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next().unwrap_or("");
    let mut words = first.split_whitespace();
    match (out.status.success(), words.next(), words.next()) {
        (true, Some("tapectl"), Some(v)) => Ok(v.to_string()),
        _ => Err(TapectlError::Other(format!(
            "{} --version did not name a tapectl version (it printed {:?}{})",
            program.display(),
            first,
            if out.status.success() {
                String::new()
            } else {
                format!(", and exited {}", out.status)
            }
        ))),
    }
}

/// Check that `file` is this release's static build: a static ELF for
/// x86_64 whose `--version` (as `version_of` reads it) is this tapectl's
/// (#486), and that opens a catalog on this machine (as `opens_catalog`
/// proves it; ADR-0012 item 339, RV-1). Called before anything is written,
/// so a refusal leaves no kit.
fn check_static_binary(
    file: &Path,
    version_of: &dyn Fn(&Path) -> Result<String>,
    opens_catalog: &dyn Fn(&Path) -> Result<()>,
) -> Result<()> {
    let want = env!("CARGO_PKG_VERSION");
    let facts = elf_facts(file).map_err(|e| {
        TapectlError::Other(format!(
            "could not read --static-binary {}: {e}",
            file.display()
        ))
    })?;
    let Some(facts) = facts else {
        return Err(TapectlError::Other(format!(
            "--static-binary {} is not a Linux program (it has no ELF header). The release's \
             static build of tapectl {want} is {}",
            file.display(),
            static_asset_url()
        )));
    };
    if !facts.is_static {
        return Err(TapectlError::Other(format!(
            "--static-binary {} is not static: it asks for a program interpreter, so it needs \
             the libraries of the machine it runs on. The release's static build of tapectl \
             {want} is {}",
            file.display(),
            static_asset_url()
        )));
    }
    if !facts.x86_64 {
        return Err(TapectlError::Other(format!(
            "--static-binary {} is not built for x86_64 machines, and the kit names it \
             {}. The release's static build is {}",
            file.display(),
            static_asset_name(),
            static_asset_url()
        )));
    }
    let got = version_of(file)?;
    if got != want {
        return Err(TapectlError::Other(format!(
            "--static-binary {} is tapectl {got}, not {want}, the tapectl making this kit; a \
             kit carries one release. The static build of {want} is {}",
            file.display(),
            static_asset_url()
        )));
    }
    opens_catalog(file)
}

/// The signal a CPU sends a program that runs an instruction it lacks.
const SIGILL: i32 = 4;

/// Prove that `program` opens a catalog on this machine (ADR-0012 item 339,
/// RV-1): run it as `<program> --home <work>/h init --operator probe
/// --no-escrow`, with `HOME` in the same throwaway work directory of the
/// home ([`crate::staging::home_work_dir`]) and `TAPECTL_HOME_POINTER` at a
/// path that does not exist, so it touches no home but its own. It must
/// exit 0 and leave `<work>/h/tapectl.db`. `--version` alone proves little:
/// the release builds up to 2.2.0 print it, then die of SIGILL at their
/// first catalog on a CPU without AVX. The work directory, and the probe's
/// throwaway keys in it, are removed on return.
pub fn opens_a_catalog(program: &Path, paths: &TapectlPaths) -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    let work = crate::staging::home_work_dir(paths, ".static-probe-")?;
    let home = work.path().join("h");
    let out = std::process::Command::new(program)
        .arg("--home")
        .arg(&home)
        .args(["init", "--operator", "probe", "--no-escrow"])
        .env("HOME", work.path())
        .env("TAPECTL_HOME_POINTER", "/nonexistent")
        .env_remove("TAPECTL_HOME")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            TapectlError::Other(format!(
                "could not run --static-binary {} to prove it opens a catalog: {e}",
                program.display()
            ))
        })?;
    let made_db = home.join("tapectl.db").is_file();
    if out.status.success() && made_db {
        return Ok(());
    }
    let status = out.status;
    let ill = status.signal() == Some(SIGILL) || status.code() == Some(128 + SIGILL);
    let what = if !status.success() {
        format!("it exited {status}")
    } else {
        "it exited 0 but left no tapectl.db".to_string()
    };
    let why = if ill {
        " (SIGILL: the program uses an instruction this CPU lacks; the release \
         builds up to 2.2.0 need AVX)"
            .to_string()
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        match err.lines().find(|l| !l.trim().is_empty()) {
            Some(l) => format!(" (it said {:?})", l.trim()),
            None => String::new(),
        }
    };
    Err(TapectlError::Other(format!(
        "--static-binary {} does not open a catalog on this machine: `init` in a \
         throwaway home {what}{why}. A kit names the static build as the one that runs \
         on a different Linux, so it carries none that does not run here. Nothing was \
         written. The release's static build is {}",
        program.display(),
        static_asset_url()
    )))
}

/// Generate the Heir Kit into `out_dir`.
///
/// Refuses when no escrow recipient is registered: ADR-0005 makes the escrow
/// identity the thing the whole kit is addressed to, so a kit without one
/// would be a cover sheet pointing at nothing and an unopenable bundle.
///
/// `static_binary` is `--static-binary FILE` (#486): the release's static
/// build, copied in beside the running program's copy when that is not
/// static, after [`check_static_binary`] runs it with `--version` and proves
/// it opens a catalog here ([`opens_a_catalog`], item 339).
///
/// `age` is where the pinned age is looked for (`--age-dir`, PATH, or
/// `--without-age`; item 336), held to [`HEIR_AGE`].
pub fn generate(
    conn: &Connection,
    paths: &TapectlPaths,
    out_dir: &Path,
    static_binary: Option<&Path>,
    age: AgeSource,
) -> Result<KitReport> {
    let exe = std::env::current_exe().map_err(|e| {
        TapectlError::Other(format!(
            "cannot find the running tapectl program to copy into the kit: {e}. \
             The kit carries the program that made it (ADR-0012 item 109)."
        ))
    })?;
    generate_with_programs(
        conn,
        paths,
        out_dir,
        &exe,
        static_binary,
        &version_by_running,
        &|file: &Path| opens_a_catalog(file, paths),
        &KitAge {
            source: age,
            pins: &HEIR_AGE,
        },
    )
}

/// [`generate`] with the program to copy named: the running binary in
/// production, a small file in the tests (a copy of a debug test binary is
/// hundreds of megabytes, once for each test). No `--static-binary`, and
/// `--without-age` (item 336: the tests that copy an age name their own).
pub fn generate_with_program(
    conn: &Connection,
    paths: &TapectlPaths,
    out_dir: &Path,
    program: &Path,
) -> Result<KitReport> {
    generate_with_programs(
        conn,
        paths,
        out_dir,
        program,
        None,
        &version_by_running,
        &|_: &Path| Ok(()),
        &KitAge::WITHOUT,
    )
}

/// [`generate`] with everything it runs named: the program to copy, the
/// `--static-binary` file, how a program's version is read (`--version`
/// in production; the tests' stand-in ELF headers do not run), how it is
/// proved to open a catalog ([`opens_a_catalog`] in production), and the age
/// the kit carries with the pins it is held to (item 336; the tests' are
/// small stand-ins with their own hashes).
#[allow(clippy::too_many_arguments)]
pub fn generate_with_programs(
    conn: &Connection,
    paths: &TapectlPaths,
    out_dir: &Path,
    program: &Path,
    static_binary: Option<&Path>,
    version_of: &dyn Fn(&Path) -> Result<String>,
    opens_catalog: &dyn Fn(&Path) -> Result<()>,
    age: &KitAge,
) -> Result<KitReport> {
    let escrow = queries::escrow_public_key(conn)?.ok_or_else(|| {
        TapectlError::Other(
            "no escrow recipient is registered, so there is nobody to address the kit to \
             (ADR-0005). Create one with `tapectl key generate --escrow`, or adopt an \
             existing public key with `tapectl key import --escrow escrow.pub`, where \
             escrow.pub is what `age-keygen -y escrow.key > escrow.pub` writes from its \
             secret (age 1.3 or later)."
                .into(),
        )
    })?;
    // ADR-0012 items 336 and 337: `catalog.db.age` is sealed to the escrow
    // alone, which must be post-quantum; an X25519 escrow is refused by name
    // before anything is written.
    crate::crypto::recipient::check_write_recipients(std::slice::from_ref(&escrow))?;

    // #486: whether the program the kit copies is itself static, and the
    // --static-binary file checked, before anything is written.
    let program_is_static = elf_facts(program)
        .ok()
        .flatten()
        .is_some_and(|f| f.is_static);
    if let Some(file) = static_binary {
        check_static_binary(file, version_of, opens_catalog)?;
    }
    // KIT-1 and KIT-2 (ADR-0012 item 341): the files the kit is made from,
    // by identity (device and inode, through any symlink). The folder's
    // tidy never removes one, no copy is made over one, and a cleanup never
    // removes one; a source already at the name the kit gives it is used
    // in place.
    let sources: Vec<FileId> = std::iter::once(program)
        .chain(static_binary)
        .filter_map(file_id)
        .collect();
    let tapectl_copy = out_dir.join(program_file_name());
    let static_dest = out_dir.join(static_asset_name());
    if !program_is_static {
        // A source at the name the kit writes the OTHER program to would
        // be overwritten by that copy.
        if let Some(file) = static_binary {
            if same_file(file, &tapectl_copy) {
                return Err(TapectlError::Other(format!(
                    "--static-binary {} is the file the kit writes its copy of the running \
                     program to ({}), so that copy would overwrite it. Move it out of the \
                     kit's folder, or name it {}, the kit's name for the static build. \
                     Nothing was written.",
                    file.display(),
                    program_file_name(),
                    static_asset_name()
                )));
            }
            if same_file(program, &static_dest) {
                return Err(TapectlError::Other(format!(
                    "the running tapectl {} is not static, but lies at {}, the kit's name \
                     for the static build, which --static-binary would overwrite. Run a \
                     tapectl from outside the kit's folder. Nothing was written.",
                    program.display(),
                    static_asset_name()
                )));
            }
        }
    }
    // KIT-3 (item 341): without --static-binary, a static build of this
    // release already in the folder (the one an earlier kit was given) is
    // held to the same check as --static-binary: kept and named when it
    // passes, removed with the check's words when it does not.
    let mut static_dropped = None;
    let kept_static = if static_binary.is_none()
        && !program_is_static
        && fs::symlink_metadata(&static_dest).is_ok_and(|m| m.is_file())
    {
        match check_static_binary(&static_dest, version_of, opens_catalog) {
            Ok(()) => Some(static_dest.clone()),
            Err(e) => {
                if !is_source(&static_dest, &sources) {
                    static_dropped = Some(StaticDropped {
                        path: static_dest.clone(),
                        reason: e.to_string(),
                    });
                }
                None
            }
        }
    } else {
        None
    };
    // Item 336: the pinned age the kit carries, found and held to its pins
    // before anything is written (`None` with `--without-age`).
    let age_found = heir_age::check(age.source, age.pins)?;

    let mode_before = folder_mode(out_dir);
    fs::create_dir_all(out_dir)?;
    // The directory holds an encrypted bundle and a cover sheet naming where
    // the tapes live. Neither is secret material, but both are custody
    // documents, so the directory is not world-readable. An existing
    // folder whose mode this changes is named (KIT-1, item 341).
    crate::config::secure_path(out_dir, 0o700);
    let folder_mode_was = match (mode_before, folder_mode(out_dir)) {
        (Some(was), Some(now)) if was != now => Some(was),
        _ => None,
    };
    // An earlier kit's sheets go before anything else is changed, and this
    // kit's are put in place last, whole: a folder with a COVER.txt holds the
    // kit that sheet describes, wherever a run stopped (2.6.0 T3.5: setup's
    // kit step tells a finished kit by it).
    let cover_txt = out_dir.join("COVER.txt");
    let html = out_dir.join("escrow-kit.html");
    for sheet in [&cover_txt, &html] {
        match fs::remove_file(sheet) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(TapectlError::Other(format!(
                    "could not remove {}, the earlier kit's sheet: {e}",
                    sheet.display()
                )))
            }
            _ => {}
        }
    }
    if let Some(d) = &static_dropped {
        fs::remove_file(&d.path).map_err(|e| {
            TapectlError::Other(format!(
                "could not remove {}, a static build that failed its check ({}): {e}",
                d.path.display(),
                d.reason
            ))
        })?;
    }

    // Item 336: a kit without age, made where an earlier kit left its age,
    // removes that kit's age, age-keygen and age-LICENSE (only those), so
    // the folder holds what this kit's sheet says. After every check, where
    // the kit begins to write.
    let age_removed = if age_found.is_none() {
        heir_age::remove_earlier(out_dir)?
    } else {
        Vec::new()
    };

    // UX-4 (item 339): the same for an earlier kit's tapectl programs. A
    // `tapectl-*` file this kit does not write now is removed; anything else
    // that is not one of the kit's files is named and left.
    let mut writes = vec![program_file_name()];
    if (static_binary.is_some() || kept_static.is_some()) && !program_is_static {
        writes.push(static_asset_name());
    }
    let (programs_removed, other_files) = tidy_folder(out_dir, &writes, &sources)?;

    let catalog_age = out_dir.join("catalog.db.age");

    let catalog_bytes = write_encrypted_catalog(conn, paths, &catalog_age, &escrow)?;

    // Item 317: the heir's script as this build writes it as File 2. It reads
    // every older Layout 3 tape, so it stands in for a tape's own that does
    // not read. Written before the sheet, which names its sha256 and size.
    let restore_sh = out_dir.join("RESTORE.sh");
    let (restore_sh_sha256, restore_sh_bytes) = write_restore_sh(&restore_sh)?;

    // The program that made the kit, beside the sheet that names it (#485).
    // Copied before the sheet is rendered: the sheet carries the sha256 and
    // size of the file as it now lies in the kit, read back from the disk.
    // KIT-2: the kit's own copy, run on its folder, is used in place.
    let placed = place_program(program, &tapectl_copy)?;
    let (tapectl_sha256, tapectl_bytes) = (placed.sha256.clone(), placed.bytes);
    // A cleanup removes only what this run wrote (KIT-2, item 341).
    let remove_if_written = |p: &Placed, path: &Path| {
        if p.written {
            let _ = fs::remove_file(path);
        }
    };

    // #486: the release's static build beside it, named first on the sheet;
    // not when the program copied is itself static (it IS the static binary).
    // KIT-3: a present one that passed its check is hashed where it lies.
    let static_from = match (static_binary, &kept_static) {
        (Some(file), _) => Some(file),
        (None, Some(kept)) => Some(kept.as_path()),
        (None, None) => None,
    };
    let static_placed = match static_from {
        Some(file) if !program_is_static => Some(
            place_program(file, &static_dest)
                .inspect_err(|_| remove_if_written(&placed, &tapectl_copy))?,
        ),
        _ => None,
    };
    let static_copy = static_placed.as_ref().map(|p| StaticCopy {
        path: static_dest.clone(),
        sha256: p.sha256.clone(),
        bytes: p.bytes,
    });
    let static_url = (!program_is_static && static_copy.is_none()).then(static_asset_url);
    // Item 336: the pinned age beside RESTORE.sh, read back against its
    // pins. A failure removes the programs copied before it, as a failed
    // static copy does: no file is left that a sheet could be taken to name.
    let age_copy: Option<AgeCopy> = match &age_found {
        Some(found) => Some(
            heir_age::copy_into(found, out_dir, age.pins).inspect_err(|_| {
                remove_if_written(&placed, &tapectl_copy);
                if let Some(p) = &static_placed {
                    remove_if_written(p, &static_dest);
                }
            })?,
        ),
        None => None,
    };
    // HEIR-2 (item 339): each program's mode read back. A FAT or exFAT
    // stick (udisks2 mounts one `showexec`) drops the 0755 it was given
    // without an error; the operator is told, and the sheet tells the heir
    // to copy the kit to a disk and chmod it there.
    let mut programs = vec![restore_sh.clone(), tapectl_copy.clone()];
    if let Some(c) = &static_copy {
        programs.push(c.path.clone());
    }
    if let Some(c) = &age_copy {
        programs.push(c.age.path.clone());
        programs.push(c.age_keygen.path.clone());
    }
    let not_executable = not_executable(&programs)?;
    let age_release = age_copy.is_none().then(|| AgeRelease {
        tag: age.pins.tag.to_string(),
        tarball_url: age.pins.tarball_url.to_string(),
        tarball_sha256: age.pins.tarball_sha256.to_string(),
    });

    let sealed_volumes: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM volumes WHERE {}",
            crate::policy::coverage::kit_sealed_volume("volumes")
        ),
        [],
        |r| r.get(0),
    )?;

    let warehouse_deposits: i64 =
        conn.query_row("SELECT COUNT(*) FROM volume_deposits", [], |r| r.get(0))?;

    let generations = sealed_generations(conn)?;
    let places = sealed_places(conn)?;

    let facts = KitFacts {
        escrow_public_key: &escrow,
        sealed_volumes,
        catalog_bytes,
        warehouse_deposits,
        generations: &generations,
        places: &places,
        restore_sh: Some(ScriptFact {
            version: env!("CARGO_PKG_VERSION"),
            sha256: restore_sh_sha256.clone(),
            bytes: restore_sh_bytes,
        }),
        program: Some(ProgramFact {
            file_name: program_file_name(),
            version: env!("CARGO_PKG_VERSION"),
            arch: std::env::consts::ARCH,
            sha256: tapectl_sha256.clone(),
            bytes: tapectl_bytes,
        }),
        static_binary: Some(match &static_copy {
            _ if program_is_static => StaticFact::RunningIs,
            Some(c) => StaticFact::InKit(ProgramFact {
                file_name: static_asset_name(),
                version: env!("CARGO_PKG_VERSION"),
                arch: "x86_64",
                sha256: c.sha256.clone(),
                bytes: c.bytes,
            }),
            None => StaticFact::AtRelease {
                url: static_asset_url(),
            },
        }),
        age: Some(match &age_copy {
            Some(c) => AgeFact::InKit {
                version: age.pins.version().to_string(),
                arch: age.pins.arch.to_string(),
                age: (c.age.sha256.clone(), c.age.bytes),
                age_keygen: (c.age_keygen.sha256.clone(), c.age_keygen.bytes),
            },
            None => AgeFact::AtRelease {
                version: age.pins.version().to_string(),
                url: age.pins.tarball_url.to_string(),
                tarball_name: heir_age::tarball_name(age.pins),
                sha256: age.pins.tarball_sha256.to_string(),
            },
        }),
    };
    // Both are rendered before the first is written, and COVER.txt is last.
    let (cover_text, html_text) = (render_cover_text(&facts), render_cover_html(&facts)?);
    write_sheet(&html, &html_text)?;
    write_sheet(&cover_txt, &cover_text)?;

    // Issue #69 / ADR-0009: this event is what makes the staleness check
    // possible. `audit` compares volumes sealed since this timestamp against
    // what the kit could reach, and WARNS (never blocks) when paper has
    // fallen behind tape.
    events::log_event(
        conn,
        "system",
        0,
        None,
        "escrow_kit_generated",
        None,
        None,
        None,
        Some(&format!(
            "sealed_volumes={sealed_volumes} catalog_bytes={catalog_bytes}"
        )),
        None,
    )?;

    Ok(KitReport {
        out_dir: out_dir.to_path_buf(),
        cover_txt,
        html,
        catalog_age,
        restore_sh,
        restore_sh_sha256,
        restore_sh_bytes,
        tapectl_copy,
        tapectl_sha256,
        tapectl_bytes,
        program_is_static,
        static_copy,
        static_url,
        age_copy,
        age_release,
        age_removed,
        programs_removed,
        other_files,
        static_dropped,
        folder_mode_was,
        not_executable,
        catalog_bytes,
        escrow_public_key: escrow,
        sealed_volumes,
    })
}

/// Write a sheet beside its name and rename it there, so that it is whole or
/// not there: a sheet cut short by a full disk is one an heir would trust.
fn write_sheet(dest: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    let partial = dest.with_file_name(format!(".{name}.partial"));
    let write = || {
        let mut file = fs::File::create(&partial)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&partial, dest)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&partial);
        TapectlError::Other(format!("could not write {}: {e}", dest.display()))
    })
}

/// The kit's copy of the program is named for the release that made it.
fn program_file_name() -> String {
    format!("tapectl-{}", env!("CARGO_PKG_VERSION"))
}

/// The files a kit writes under fixed names; with its `tapectl-*`
/// programs, all a kit's folder holds.
const KIT_FILES: [&str; 4] = [
    "COVER.txt",
    "escrow-kit.html",
    "catalog.db.age",
    "RESTORE.sh",
];

/// Make `out_dir` hold no `tapectl-*` file but the ones in `writes`, the
/// programs this kit writes (UX-4, ADR-0012 item 339): an earlier kit's
/// `tapectl-<version>` or static build is removed, as `--without-age`
/// removes an earlier age, so the folder holds what its sheet says. Returns
/// what was removed, and what else is there that a kit does not write
/// (`RECOVERY-old.txt`, a directory named `tapectl-*`), which is left.
///
/// Only a name a kit writes is removed (`tapectl-<X.Y.Z>` and
/// `tapectl-<X.Y.Z>-x86_64-linux-musl`, [`kit_program_name`]), never one of
/// the `sources` the kit is made from (KIT-1, ADR-0012 item 341): an
/// operator's `tapectl-notes`, or a `--static-binary` downloaded into the
/// folder, is named and left.
fn tidy_folder(
    out_dir: &Path,
    writes: &[String],
    sources: &[FileId],
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let look = |e: std::io::Error| {
        TapectlError::Other(format!(
            "could not list the kit's folder {}: {e}",
            out_dir.display()
        ))
    };
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(out_dir).map_err(look)? {
        let entry = entry.map_err(look)?;
        entries.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        ));
    }
    entries.sort();
    let mut removed = Vec::new();
    let mut others = Vec::new();
    for (name, path) in entries {
        if writes.contains(&name)
            || KIT_FILES.contains(&name.as_str())
            || heir_age::KIT_AGE_FILES.contains(&name.as_str())
        {
            continue;
        }
        let is_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        if kit_program_name(&name) && !is_dir && !is_source(&path, sources) {
            fs::remove_file(&path).map_err(|e| {
                TapectlError::Other(format!(
                    "could not remove {}, a tapectl program this kit does not carry and its \
                     sheet does not name: {e}",
                    path.display()
                ))
            })?;
            removed.push(path);
        } else {
            others.push(path);
        }
    }
    Ok((removed, others))
}

/// Whether a file of `mode` runs as a program for anyone (HEIR-2): its
/// three execute bits are set, as the 0755 the kit gives its programs sets
/// them.
fn runs_as_a_program(mode: u32) -> bool {
    mode & 0o111 == 0o111
}

/// The `files` whose mode, read back from the medium, does not run as a
/// program (HEIR-2): what a FAT or exFAT stick leaves of a 0755.
fn not_executable(files: &[PathBuf]) -> Result<Vec<PathBuf>> {
    use std::os::unix::fs::PermissionsExt;
    let mut out = Vec::new();
    for f in files {
        let mode = fs::metadata(f)
            .map_err(|e| {
                TapectlError::Other(format!(
                    "could not read back the mode of {} in the kit: {e}",
                    f.display()
                ))
            })?
            .permissions()
            .mode();
        if !runs_as_a_program(mode) {
            out.push(f.clone());
        }
    }
    Ok(out)
}

/// Whether `name` is one a kit writes its tapectl programs under:
/// `tapectl-<X.Y.Z>` or `tapectl-<X.Y.Z>-x86_64-linux-musl`, the version
/// three dot-separated numbers (KIT-1, ADR-0012 item 341).
fn kit_program_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("tapectl-") else {
        return false;
    };
    let version = rest.strip_suffix("-x86_64-linux-musl").unwrap_or(rest);
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// A file's identity: its device and inode, through any symlink.
type FileId = (u64, u64);

fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Whether `a` and `b` are the same file (both exist, one identity).
fn same_file(a: &Path, b: &Path) -> bool {
    matches!((file_id(a), file_id(b)), (Some(x), Some(y)) if x == y)
}

/// Whether `path` is one of the files the kit is made from.
fn is_source(path: &Path, sources: &[FileId]) -> bool {
    file_id(path).is_some_and(|id| sources.contains(&id))
}

/// The permission bits of an existing directory, or `None`.
fn folder_mode(dir: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(dir)
        .ok()
        .filter(|m| m.is_dir())
        .map(|m| m.permissions().mode() & 0o7777)
}

/// A program as it lies in the kit: its sha256 and size read back from the
/// disk, and whether this run wrote it (a cleanup removes nothing else).
struct Placed {
    sha256: String,
    bytes: u64,
    written: bool,
}

/// Put `program` in the kit as `dest`, an executable (mode 0755, and failing
/// if that cannot be set: an heir who gets a file that will not run learns
/// nothing from a best-effort chmod), and return the sha256 and size of the
/// file as it now lies in the kit.
///
/// KIT-2 (ADR-0012 item 341): a `program` that already IS `dest` (the kit's
/// own `tapectl-<v>` run on its folder, or a `--static-binary` at the
/// kit's name for it) is used in place: hashed, never copied onto itself,
/// which truncates it, or fails "Text file busy" for a running program.
/// Otherwise the copy is written beside `dest` and renamed over it, so a
/// failure leaves only that partial file to remove, never `dest` nor the
/// program, and a running program at `dest` is replaced, not written into.
fn place_program(program: &Path, dest: &Path) -> Result<Placed> {
    use std::os::unix::fs::PermissionsExt;
    let fail = |e: std::io::Error| {
        TapectlError::Other(format!(
            "could not copy the tapectl program {} into the kit as {}: {e}",
            program.display(),
            dest.display()
        ))
    };
    let in_place =
        fs::symlink_metadata(dest).is_ok_and(|m| m.is_file()) && same_file(program, dest);
    if !in_place {
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let partial = dest.with_file_name(format!(".{name}.partial"));
        let copied = (|| {
            fs::copy(program, &partial)?;
            fs::set_permissions(&partial, fs::Permissions::from_mode(0o755))?;
            fs::rename(&partial, dest)
        })();
        if let Err(e) = copied {
            let _ = fs::remove_file(&partial);
            return Err(fail(e));
        }
    } else {
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).map_err(fail)?;
    }
    let mut hashing = crate::util::HashingReader::new(fs::File::open(dest).map_err(fail)?);
    let bytes = std::io::copy(&mut hashing, &mut std::io::sink()).map_err(fail)?;
    Ok(Placed {
        sha256: hashing.finalize_hex(),
        bytes,
        written: !in_place,
    })
}

/// Write this build's RESTORE.sh ([`crate::volume::heir::RESTORE_SH`], the
/// bytes the volume builder writes as File 2) to `dest` as an executable
/// (mode 0755, failing if that cannot be set), over any older one, and return
/// the sha256 and size of the file as it now lies in the kit (item 317). A
/// half-written file is removed.
fn write_restore_sh(dest: &Path) -> Result<(String, u64)> {
    write_and_hash(crate::volume::heir::RESTORE_SH.as_bytes(), dest).map_err(|e| {
        let _ = fs::remove_file(dest);
        TapectlError::Other(format!(
            "could not write RESTORE.sh into the kit as {}: {e}",
            dest.display()
        ))
    })
}

fn write_and_hash(bytes: &[u8], dest: &Path) -> std::io::Result<(String, u64)> {
    use std::os::unix::fs::PermissionsExt;
    fs::write(dest, bytes)?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
    let mut hashing = crate::util::HashingReader::new(fs::File::open(dest)?);
    let n = std::io::copy(&mut hashing, &mut std::io::sink())?;
    Ok((hashing.finalize_hex(), n))
}

/// Snapshot the live database and encrypt it to the escrow recipient.
///
/// The snapshot goes through `rusqlite`'s online backup rather than a file
/// copy: the source may be mid-transaction under WAL, and copying the `.db`
/// alone would produce a torn database whose `-wal` sidecar is missing.
///
/// The intermediate plaintext is a `NamedTempFile` (mode 0600) in a fresh
/// work directory of the home ([`crate::staging::home_work_dir`]: under
/// `<home>/tmp`, mode 0700, swept by `stage clean`), removed when the guards
/// drop on every path out, including an error. It is never made in the kit's
/// directory (S-2 of the 2026-11-26 review, #613): that is often a USB stick,
/// and this is the operator's whole catalog in plaintext, which a crash there
/// would leave behind. Nor in the system temp dir, often a world-readable
/// tmpfs. Only the encrypted bundle lands at `out_path`.
fn write_encrypted_catalog(
    conn: &Connection,
    paths: &TapectlPaths,
    out_path: &Path,
    escrow_public_key: &str,
) -> Result<u64> {
    let work = crate::staging::home_work_dir(paths, ".catalog-snapshot-")?;
    let plain = tempfile::Builder::new()
        .prefix(".catalog-snapshot-")
        .suffix(".db")
        .tempfile_in(work.path())?;
    #[cfg(test)]
    SNAPSHOT_MADE_AT.with(|c| *c.borrow_mut() = Some(plain.path().to_path_buf()));

    {
        // The snapshot is of `conn`, the open catalog; `paths` names the
        // home it belongs to, whose work directory holds the snapshot.
        debug_assert!(paths.db_file.exists() || cfg!(test));
        let mut dst = Connection::open(plain.path())?;
        let backup = rusqlite::backup::Backup::new(conn, &mut dst)?;
        backup
            .run_to_completion(100, std::time::Duration::from_millis(10), None)
            .map_err(TapectlError::Database)?;
    }

    let encryptor =
        crate::staging::build_encryptor(std::slice::from_ref(&escrow_public_key.to_string()))?;
    let out_file = fs::File::create(out_path)?;
    let mut writer = encryptor
        .wrap_output(out_file)
        .map_err(|e| TapectlError::Encryption(format!("wrap_output failed: {e}")))?;
    let mut reader = fs::File::open(plain.path())?;
    // Streamed, not read-then-encrypt: the catalog grows with the number of
    // archived files (`files` is one row each), and the
    // H9 class of defect in this repo is exactly whole-object buffering.
    std::io::copy(&mut reader, &mut writer)?;
    writer
        .finish()
        .map_err(|e| TapectlError::Encryption(format!("finish failed: {e}")))?;

    crate::config::secure_path(out_path, 0o600);
    drop(plain);
    drop(work);
    Ok(fs::metadata(out_path)?.len())
}

#[cfg(test)]
thread_local! {
    /// Where the last plaintext snapshot on this thread was made (S-2): the
    /// tests' one view of a file that exists only while the bundle is
    /// encrypted.
    static SNAPSHOT_MADE_AT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

struct KitFacts<'a> {
    escrow_public_key: &'a str,
    sealed_volumes: i64,
    catalog_bytes: u64,
    /// Recorded warehouse deposits (ADR-0006). When there are none the cover
    /// sheet says nothing about warehouses — a tape-only archive does not
    /// need a paragraph about cloud billing, and every unnecessary paragraph
    /// on a one-page emergency sheet costs attention that the reader may not
    /// have to spare.
    warehouse_deposits: i64,
    /// The media generation of each sealed volume, grouped (#448): what the
    /// reading drive must be able to read. Parsed from `volumes.media_type`.
    generations: &'a [GenerationFact],
    /// Where the catalog says the sealed volumes are (#448), grouped by
    /// place, as a starting point for the hand-filled "Tapes are at" box.
    places: &'a [PlaceFact],
    /// The RESTORE.sh in the kit (item 317); `None` renders no mention of
    /// one (the unit tests of the other paragraphs).
    restore_sh: Option<ScriptFact>,
    /// The copy of the tapectl program in the kit (#485); `None` renders no
    /// mention of one (the unit tests of the other paragraphs).
    program: Option<ProgramFact>,
    /// The static binary (#486): the program's copy is it, a second file is,
    /// or the release has it. Rendered only beside a `program`.
    static_binary: Option<StaticFact>,
    /// The age the tapes need (item 336): in the kit, or named at its
    /// release. `None` renders the sheet's general text alone (the unit
    /// tests of the other paragraphs).
    age: Option<AgeFact>,
}

/// The age the sheet tells the heir to use (item 336).
#[derive(Debug, Clone, PartialEq, Eq)]
enum AgeFact {
    /// The kit carries `age`, `age-keygen` and `age-LICENSE`.
    InKit {
        /// `1.3.2`.
        version: String,
        /// The machine type the programs are built for.
        arch: String,
        /// sha256 and size of `age` and of `age-keygen` in the kit, read
        /// back from the disk.
        age: (String, u64),
        age_keygen: (String, u64),
    },
    /// `--without-age`: the release the heir downloads.
    AtRelease {
        version: String,
        url: String,
        tarball_name: String,
        sha256: String,
    },
}

/// Where the heir finds a static tapectl (#486).
#[derive(Debug, Clone, PartialEq, Eq)]
enum StaticFact {
    /// The program the kit copied is static: its copy is the static binary.
    RunningIs,
    /// `--static-binary` put the release's static build in the kit.
    InKit(ProgramFact),
    /// The kit holds none; the release does, at this URL.
    AtRelease { url: String },
}

/// The RESTORE.sh the kit carries (item 317), as the cover sheet names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScriptFact {
    /// The release whose File 2 it is: `CARGO_PKG_VERSION`.
    version: &'static str,
    /// Hex sha256 of the file in the kit, read back from the disk.
    sha256: String,
    /// Its size in bytes.
    bytes: u64,
}

/// The tapectl program the kit carries, as the cover sheet names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProgramFact {
    /// `tapectl-<version>`, the file's name in the kit directory.
    file_name: String,
    /// The release that made the kit: `CARGO_PKG_VERSION`, whose tag in the
    /// repository is `v` followed by it.
    version: &'static str,
    /// The machine type the program was built for (`std::env::consts::ARCH`).
    arch: &'static str,
    /// Hex sha256 of the copy in the kit, read back from the disk.
    sha256: String,
    /// Its size in bytes.
    bytes: u64,
}

/// A group of sealed volumes written on one media generation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GenerationFact {
    /// `Some` when `volumes.media_type` names an LTO generation
    /// ([`Generation::parse`]); `None` for anything else.
    generation: Option<Generation>,
    /// The `media_type` as the catalog stores it, for the `None` case.
    stored: String,
    volumes: i64,
}

/// Sealed volumes the catalog shelves in one place (`None`: no place
/// recorded). Each volume is its label and, when a cartridge is bound, the
/// barcode on its sticker.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlaceFact {
    place: Option<String>,
    volumes: Vec<(String, Option<String>)>,
}

/// Every drive generation, in release order. `Lto7M8` is a media format an
/// LTO-8 drive writes, never a drive, so it is not here ([`Generation::can_read`]
/// is false for it as a drive). `a_new_generation_must_be_considered_here`
/// fails to compile when a variant is added.
const DRIVE_GENERATIONS: [Generation; 10] = [
    Generation::Lto1,
    Generation::Lto2,
    Generation::Lto3,
    Generation::Lto4,
    Generation::Lto5,
    Generation::Lto6,
    Generation::Lto7,
    Generation::Lto8,
    Generation::Lto9,
    Generation::Lto10,
];

/// Position of `g` in release order, for sorting (`Generation` is
/// deliberately not `Ord`).
fn release_order(g: Generation) -> usize {
    match g {
        Generation::Lto1 => 1,
        Generation::Lto2 => 2,
        Generation::Lto3 => 3,
        Generation::Lto4 => 4,
        Generation::Lto5 => 5,
        Generation::Lto6 => 6,
        Generation::Lto7 => 7,
        Generation::Lto7M8 => 8,
        Generation::Lto8 => 9,
        Generation::Lto9 => 10,
        Generation::Lto10 => 11,
    }
}

/// The media generations of the sealed volumes, grouped, in release order
/// (anything [`Generation::parse`] does not know last, by stored text).
/// `volumes.media_type` is the generation detected at `volume init` (ADR-0010).
fn sealed_generations(conn: &Connection) -> Result<Vec<GenerationFact>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT media_type, COUNT(*) FROM volumes
          WHERE {} AND media_type IS NOT NULL AND media_type != ''
          GROUP BY media_type",
        crate::policy::coverage::kit_sealed_volume("volumes")
    ))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out: Vec<GenerationFact> = Vec::new();
    for (stored, volumes) in rows {
        let generation = Generation::parse(&stored);
        // Two spellings of one generation ("LTO6", "LTO-6") are one group.
        if let Some(g) = generation {
            if let Some(existing) = out.iter_mut().find(|f| f.generation == Some(g)) {
                existing.volumes += volumes;
                continue;
            }
        }
        out.push(GenerationFact {
            generation,
            stored,
            volumes,
        });
    }
    out.sort_by(|a, b| {
        let key = |f: &GenerationFact| match f.generation {
            Some(g) => (release_order(g), String::new()),
            None => (usize::MAX, f.stored.clone()),
        };
        key(a).cmp(&key(b))
    });
    Ok(out)
}

/// The sealed volumes by the place the catalog shelves them, named places
/// alphabetically and the volumes with no recorded place last.
fn sealed_places(conn: &Connection) -> Result<Vec<PlaceFact>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT l.name, v.label, c.barcode
           FROM volumes v
           LEFT JOIN locations l ON l.id = v.location_id
           LEFT JOIN cartridge_volumes cv ON cv.volume_id = v.id
           LEFT JOIN cartridges c ON c.id = cv.cartridge_id
          WHERE {}
          ORDER BY l.name IS NULL, l.name, v.label",
        crate::policy::coverage::kit_sealed_volume("v")
    ))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out: Vec<PlaceFact> = Vec::new();
    for (place, label, barcode) in rows {
        match out.last_mut() {
            Some(last) if last.place == place => last.volumes.push((label, barcode)),
            _ => out.push(PlaceFact {
                place,
                volumes: vec![(label, barcode)],
            }),
        }
    }
    Ok(out)
}

/// The drives that can read media of generation `media`, in release order
/// ([`Generation::can_read`]). `pub(crate)`: File 1 (`volume::layout`) says the
/// same thing for the tape it is written on, from this one list.
pub(crate) fn drives_that_read(media: Generation) -> Vec<Generation> {
    DRIVE_GENERATIONS
        .iter()
        .copied()
        .filter(|d| Generation::can_read(*d, media))
        .collect()
}

/// "an LTO-6 or LTO-7 drive", "an LTO-5, LTO-6 or LTO-7 drive".
pub(crate) fn drive_phrase(drives: &[Generation]) -> String {
    let names: Vec<&str> = drives.iter().map(|g| g.as_str()).collect();
    match names.as_slice() {
        [] => "no current drive".to_string(),
        [one] => format!("an {one} drive"),
        [init @ .., last] => format!("an {} or {last} drive", init.join(", ")),
    }
}

/// Lay `items` out after `lead` in lines of at most `width` columns, each
/// continuation line indented `hang` spaces. An item is never split.
fn wrap_items(lead: &str, items: &[String], hang: usize, width: usize) -> String {
    let mut out = String::new();
    let mut line = lead.to_string();
    for (i, item) in items.iter().enumerate() {
        let piece = if i + 1 < items.len() {
            format!("{item},")
        } else {
            item.clone()
        };
        if line.chars().count() + 1 + piece.chars().count() > width {
            out.push_str(&line);
            out.push('\n');
            line = format!("{}{piece}", " ".repeat(hang));
        } else {
            line.push(' ');
            line.push_str(&piece);
        }
    }
    out.push_str(&line);
    out
}

/// The generations paragraph of WHAT TO DO FIRST item 2: which drives read
/// the cartridges the catalog knew when the sheet was made (#448).
fn generations_text(generations: &[GenerationFact]) -> String {
    if generations.is_empty() {
        return "\
   The catalog lists no sealed cartridge, so this sheet cannot say
   which drives read them. The cartridge's label names its
   generation (LTO-6, LTO-7, ...): look up which drives read it
   in the maker's compatibility table.
"
        .to_string();
    }
    let mut lines = String::from(
        "   The tapes the catalog listed when this sheet was made, and
   the drives that read them:

",
    );
    for f in generations {
        match f.generation {
            Some(g) => {
                lines.push_str(&format!(
                    "     {} ({} volume(s)): {}\n",
                    g.as_str(),
                    f.volumes,
                    drive_phrase(&drives_that_read(g)),
                ));
            }
            None => {
                lines.push_str(&format!(
                    "     {} ({} volume(s)): not a generation this sheet knows;\n",
                    f.stored, f.volumes
                ));
                lines.push_str("       look it up in the maker's compatibility table\n");
            }
        }
    }
    lines.push_str(
        "
   A NEWER drive often cannot read an OLDER cartridge: an LTO-8
   drive reads only LTO-7, LTO-7 Type M and LTO-8, for example.
",
    );
    lines
}

/// The "where the tapes are" section: the places the catalog knew, then a
/// hand-fill box (#448). Cross-checked by `escrow_kit_stale`, which warns
/// when a tape moves after the kit was made.
fn places_text(places: &[PlaceFact]) -> String {
    let mut known = String::new();
    if places.is_empty() {
        known.push_str("The catalog lists no sealed cartridge yet.\n");
    } else {
        known.push_str(
            "The catalog knew these places when this sheet was made.
Places change: cross out what is no longer true.

",
        );
        for p in places {
            let items: Vec<String> = p
                .volumes
                .iter()
                .map(|(label, barcode)| match barcode {
                    Some(b) => format!("{label} ({b})"),
                    None => label.clone(),
                })
                .collect();
            let lead = format!(
                "    {}:",
                p.place.as_deref().unwrap_or("(no place recorded)")
            );
            known.push_str(&wrap_items(&lead, &items, 8, 64));
            known.push('\n');
        }
    }
    format!(
        "\
WHERE THE TAPES ARE -- FILL THIS IN
-----------------------------------
{known}
  +------------------------------------------------------------+
  |                                                            |
  |  Tapes are at:                                             |
  |                                                            |
  |  ______________________________________________________    |
  |                                                            |
  |  ______________________________________________________    |
  |                                                            |
  +------------------------------------------------------------+

  Written by: ______________________  Date: ________

"
    )
}

/// The warehouse paragraph, present only when deposits exist.
///
/// `docs/operator-guide.md` records this as an obligation on the kit: the
/// billing fragility and the retrieval wait "are exactly what the printed
/// Heir Kit must say, because an heir will meet this copy with no context at
/// all". Discharged here.
fn warehouse_section(deposits: i64) -> String {
    if deposits == 0 {
        return String::new();
    }
    format!(
        "\
ABOUT THE CLOUD COPIES
----------------------
The catalog records {deposits} copy/copies held by a commercial
storage provider, in addition to the tapes. Two things an heir
must know about those, because they are not obvious:

  * THEY STOP EXISTING IF NOBODY PAYS. A storage account whose
    bills go unpaid is deleted, typically within weeks. The
    tapes have no such dependency -- they keep working in a
    drawer. If you are settling an estate, do not cancel the
    payment method before retrieving the data.

  * RETRIEVAL IS NOT INSTANT. These copies are usually in a
    \"cold\" storage class: requesting a file can take many hours
    before the download will even start, and costs money per
    retrieval. A tape in hand is faster than a cloud copy.

Nobody has re-checked these copies since they were uploaded.
Treat the tapes as the authoritative copy.

"
    )
}

/// The cover sheet, as plain text.
///
/// Written future-self-first, per ADR-0005: the reader may be the operator in
/// twenty years or an heir who has never heard of tapectl, so it opens with
/// what the tapes are and what to do first, not with terminology. Pure so it
/// is testable without touching a filesystem.
///
/// The sheet prints the escrow PUBLIC key only. Until issue #341 it called
/// that value "the key" without which "the tapes cannot be decrypted" — false,
/// a public key decrypts nothing, and the secret half is shown exactly once by
/// `tapectl init` and stored nowhere (ADR-0005). The sheet now says what the
/// printed value is (the identity: WHICH secret is needed) and carries a
/// hand-fill box for the secret, so the ceremony cannot skip the one thing
/// that makes the kit worth anything. The box geometry is pinned by the
/// `the_secret_box_has_exactly_one_cell_per_secret_character` test.
///
/// Item 336: the escrow is post-quantum. Its public key is 1,959 characters,
/// which nobody retypes: it is printed whole ([`key_lines`]) with a short
/// FINGERPRINT ([`fingerprint_lines`]) that `age-keygen -y escrow.key >
/// escrow.pub` and `sha256sum escrow.pub` reproduce, and a rebuilt machine
/// derives it from the secret. The secret is 77 characters: the box prints
/// `AGE-SECRET-KEY-PQ-1` and has 58 cells, 20, 20 and 18, the rows aligned
/// under the first cell; the box is the sheet's full 64 columns wide, as the
/// longer prefix and 20 cells of two columns do not fit in the 62 the X25519
/// box had.
fn render_cover_text(f: &KitFacts) -> String {
    format!(
        "\
================================================================
                    ARCHIVE RECOVERY KIT
================================================================

WHAT THIS IS
------------
Somewhere with this sheet there are one or more magnetic tape
cartridges (LTO). They hold a long-term backup of personal
files: documents, photos, and similar. The tapes are encrypted.
Opening them takes a SECRET that was shown exactly once, on the
screen of the person who set this archive up, and was never
stored on any computer. This sheet does three things:

  1. It names WHICH secret is needed: the escrow identity
     printed below. That printed value opens nothing by itself.
  2. It has a box for the secret to be written in BY HAND.
  3. It has a box for WHERE THE TAPES ARE, to keep current.

With the box filled in, this sheet is the key to the tapes. If
the box is empty, look for the secret on another piece of paper
in the same envelope. Without the secret the tapes cannot be
decrypted by anyone -- including the people who made them.

WHAT TO DO FIRST
----------------
1. Do NOT bulk-erase, degauss, or reformat the cartridges.
   They are readable for decades if left alone.

2. You need an LTO tape drive that can READ these cartridges.
{generations}
   The drive connects by SAS (some models by Fibre Channel), so
   the computer needs a matching host adapter (HBA) card; there
   is no USB or SATA tape drive. If you do not have a drive, a
   data-recovery firm does. The tapes are standard hardware;
   nothing about them is proprietary.

   Do NOT give a firm this sheet, or this envelope: the secret
   written on it opens every tape for every person whose files
   are on them. Ask the firm for a raw copy of each tape file
   and decrypt the copies yourself (the guide on each tape,
   its File 1, says how).

3. Every cartridge is SELF-DESCRIBING. Near the start of each
   tape there is a plain-text guide and a script named
   RESTORE.sh that can recover the contents using only common
   tools. You do not need the tapectl program, and you do not
   need this catalog file, to get the data back. Both exist to
   make it easier, not to make it possible.

   RESTORE.sh checks for its tools before it reads the tape and
   names any that is missing. It needs:
     mt     package mt-st (it can set the tape's block size)
     dd, head, tail, tar, sha256sum
            standard on Linux (coreutils, tar). Any tar reads
            the tape; it need not be GNU tar.
     age    age-encryption.org, version 1.3 or newer. The files
            are in the age v1 format, encrypted to post-quantum
            keys, which an older age cannot read.
{age_tool_note}     gzip, xz, zstd
            only for a unit that was stored compressed (its
            guide and RECOVERY.md say which one): the one it
            names, packages gzip, xz-utils and zstd.

   If every read of a tape fails with an I/O error, and tapectl
   crashed or was killed on that machine just before, switch the
   tape drive off and on, then try again. tapectl can leave the
   drive's block-protection check on; a power cycle clears it.
   Nothing on the tape is harmed.

4. Reading File 0 of a tape needs a block size set first, or
   `dd` answers \"Cannot allocate memory\":

       mt -f /dev/nst0 setblk 524288
       dd if=/dev/nst0 bs=512k | tr -d '\\0'

   /dev/nst0 is only an example: `ls -l /dev/tape/by-id/` lists
   the drives you have. Use the non-rewinding device of the
   same drive: /dev/nst0, not /dev/st0, or in
   `ls -l /dev/tape/by-id/` the entry whose name ends -nst.

   \"Permission denied\" on the device means you are not in the
   group that owns it, usually tape. Add yourself to that group,
   then log out and in again:

       sudo usermod -aG tape $USER

   Or run RESTORE.sh under sudo, giving your PATH (sudo replaces
   it) and the device after it:

       sudo env PATH=\"$PATH\" TAPE_DEVICE=/dev/nst0 \\
           bash /path/to/RESTORE.sh ...

   where /path/to/RESTORE.sh is the script you run, by its full
   path (RESTORING THE TAPES, below, says which), and ... are
   its options.

THE ESCROW SECRET -- WRITE IT HERE
----------------------------------
`tapectl init` showed the secret ONCE, when this archive was
created. Whoever ran it copies it into this box by hand, in
CAPITALS, one character per cell, and checks it character by
character. It is 77 characters long and always begins
AGE-SECRET-KEY-PQ-1 (already printed). After that prefix the
letters B, I and O and the digit 1 never occur.

+--------------------------------------------------------------+
|                                                              |
|  AGE-SECRET-KEY-PQ-1 _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ |
|                                                              |
|                      _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ |
|                                                              |
|                      _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _     |
|                                                              |
+--------------------------------------------------------------+

  Written and checked by: ______________________  Date: ________

WITHOUT THE SECRET THIS SHEET OPENS NOTHING. The tapes are
encrypted to it, and so is catalog.db.age in this envelope.

{places}{copy_first}HOW TO CHECK THE PAIR
---------------------
{pair_check}
The first writes the public key that belongs to the secret to
escrow.pub, the line THE ESCROW IDENTITY (near the end of this
sheet) was printed from. The second prints 64 hexadecimal digits
and the file's name: the digits must be the FINGERPRINT printed
there, in the same order (the sheet groups them in fours). If
they are not, either a character was miscopied or this is the
secret of a different archive. age-keygen refuses a miscopied
character: a B, I or O (an 8, 1 or 0 misread) with \"invalid
character data part\", any other with \"invalid checksum\".

RESTORING THE TAPES
-------------------
Run each tape's own RESTORE.sh first: File 2 of that tape, which
reads that tape and every older Layout 3 tape. Copy it off the
loaded tape as its guide (File 1) does, here into a file named
tape-RESTORE.sh, so that it never replaces the kit's, and run
it with the key:

    mt -f /dev/nst0 setblk 524288
    mt -f /dev/nst0 rewind && mt -f /dev/nst0 fsf 2
    dd if=/dev/nst0 bs=512k | tr -d '\\0' > tape-RESTORE.sh
    chmod +x tape-RESTORE.sh
    TAPE_DEVICE=/dev/nst0 ./tape-RESTORE.sh --list \\
        --key escrow.key
    TAPE_DEVICE=/dev/nst0 ./tape-RESTORE.sh --restore \\
        --key escrow.key --all --to ./out

The kit's RESTORE.sh is for a tape whose own does not read: run
it in its place, with the same options, as below.

The same escrow.key is what every recovery tool takes
{recovery_lines}
    tapectl catalog rebuild --from-volume --device /dev/nst0 \\
        --key escrow.key

(TAPE_DEVICE names the tape drive RESTORE.sh reads, as
--device names tapectl's. /dev/nst0 is only the example: list
the drives on the machine you are using with
`ls -l /dev/tape/by-id/` and use yours everywhere.)

One key can open only PART of a tape: a tenant's key opens that
tenant's envelope alone. The escrow key opens every envelope, so
--all with the escrow key is the way to get everything: it
restores every unit. A tape that holds one unit is restored into
./out itself; a tape that holds several gives each unit its own
folder under ./out. Without --all, RESTORE.sh restores the one
unit the key opens if there is only one; if there are several it
refuses and lists the units: name one with --unit NAME, or give
--all. --list first shows what the tape holds.

A restore needs free disk space of about the size of the units
restored, where --to points (all of them together, with --all),
and room for about two slices more in a work directory that
RESTORE.sh makes inside --to; --work DIR puts it on another
disk. --list prints each unit's size. RESTORE.sh measures this
before it reads any slice. It reads one slice at a time, checks
it, decrypts it, decompresses it if the unit was compressed, and
gives it to tar. Do not restore into /tmp, which is RAM on many
systems.

IF RESTORE.sh LISTS FILES IT LEFT OUT
-------------------------------------
A slice that is not on the tape in the drive, or that fails a
check, is left out. Nothing is filled in with zeros: every other
file is restored, and the files left out are written to
.tapectl-damaged-files.txt in the restored folder. A unit that
continues on another cartridge asks for that cartridge at a
prompt: load it and press ENTER; type done if you do not have
it, or quit to stop. The files left out are restored from
another copy of the same unit (another cartridge that holds it),
with that list, by that cartridge's own RESTORE.sh, copied off
it as RESTORING THE TAPES shows:

    TAPE_DEVICE=/dev/nst0 ./tape-RESTORE.sh --restore \\
        --paths-from ./out/UNIT/.tapectl-damaged-files.txt \\
        --key escrow.key --to ./out/UNIT

or, where that one does not read, by the kit's in its place,
with the same options:

    TAPE_DEVICE=/dev/nst0 {restore_cmd} --restore \\
        --paths-from ./out/UNIT/.tapectl-damaged-files.txt \\
        --key escrow.key --to ./out/UNIT

(UNIT is the unit's folder under ./out. For a tape of one unit
the list is ./out/.tapectl-damaged-files.txt and --to is ./out.)

After a restore, RESTORE.sh hashes every restored file against
the unit's file table. That check decides what was restored, not
tar's exit status.

IF YOU HAVE tapectl: THE SAME RECOVERY WITHOUT THE SCRIPT
---------------------------------------------------------
tapectl reads a tape of Layout 3 without RESTORE.sh, and reads
around a damaged chunk of a slice, which the script cannot.

1. Give tapectl a home of its own FIRST, with this archive's
   escrow identity. Every command but `init` stops without one,
   and a plain `tapectl init` would make a NEW escrow identity
   that no tape knows, with a new secret: never run it here
   without --escrow-public-key. Derive the identity from the
   secret (escrow.key, as in HOW TO CHECK THE PAIR) and give
   init that file:

       export TAPECTL_HOME=\"$HOME/tapectl-recovery\"
       age-keygen -y escrow.key > escrow.pub
       tapectl init --operator ANY_NAME \\
           --escrow-public-key escrow.pub

2. Then these two commands need no key and no catalog that knows
   the tape. The first prints File 0 of the loaded tape, the
   second copies a file off the tape as it is, here RESTORE.sh:

       tapectl volume identify --device /dev/nst0
       tapectl restore raw-volume --device /dev/nst0 \\
           --to ./out --only restore_sh

   Without --only it copies every file on the tape: on a full
   cartridge that is terabytes, more than most disks hold.
{program_hint}
With that home, rebuild the catalog from the tape and restore
it:

    tapectl catalog rebuild --from-volume --device /dev/nst0 \\
        --key escrow.key
    tapectl restore volume --device /dev/nst0 --to ./out \\
        --key escrow.key

A tape of Layout 2, written by an earlier tapectl, carries its
own RESTORE.sh and guide with other options: use that tape's
own files (File 0 says which layout it is), not the commands on
this sheet.

WHAT ELSE IS IN THIS ENVELOPE
-----------------------------
  catalog.db.age   An encrypted index of what is on the tapes:
                   which files, on which cartridge, in which
                   location. {bytes} bytes. Decrypt it with the
                   SECRET from the box above (see HOW TO CHECK
                   THE PAIR for the command).
{restore_entry}{age_entry}{program_entry}
THE ESCROW IDENTITY (public half -- says WHICH secret is needed)
----------------------------------------------------------------
This is the PUBLIC half of the escrow key pair. It is safe to
show to anyone and it cannot decrypt anything. It is printed so
that a secret you find can be checked against it (see HOW TO
CHECK THE PAIR) and so that this paper says whom the tapes were
encrypted for. It is a post-quantum age key of 1,959
characters, printed whole on the lines below:

{key_lines}

    FINGERPRINT (its sha256, see HOW TO CHECK THE PAIR)
{fingerprint}

Nobody is expected to type it. A secret is checked against the
fingerprint (HOW TO CHECK THE PAIR), and a rebuilt machine
derives the key from the secret (IF YOU HAVE tapectl, above).
(The HTML version of this sheet also carries it as a QR code.)

{warehouse}CUSTODY -- FOR WHOEVER MAINTAINS THIS
-------------------------------------
  * Store in a tamper-evident envelope.
  * Keep at least TWO copies in independent failure domains --
    not two shelves in one building.
  * Paper: a UL-350 rated safe. If stored together with tape,
    Class-125 (tape is far less heat-tolerant than paper).
  * REFRESH after each writing session, and when a tape moves
    to another place. The secret opens EVERY tape ever written
    -- it is a recipient of all of them, old and new. What goes
    stale is catalog.db.age in this envelope, and the places
    listed above: they show only the volumes and places that
    existed when this kit was made (see GENERATED). For a tape
    written later, rebuild the catalog from that tape (tapectl
    catalog rebuild --from-volume) or generate a fresh kit.
    Running `tapectl audit` warns when this kit has fallen
    behind.

GENERATED
---------
  Sealed cartridges known at generation time: {sealed}

  This escrow identity is permanent. It is never rotated, and
  rotating the day-to-day keys does not change it -- so the
  identity and the secret on this sheet do not go stale as keys
  change. Only the catalog does.

================================================================
",
        key_lines = key_lines(f.escrow_public_key),
        fingerprint = fingerprint_lines(f.escrow_public_key),
        bytes = f.catalog_bytes,
        sealed = f.sealed_volumes,
        warehouse = warehouse_section(f.warehouse_deposits),
        generations = generations_text(f.generations),
        places = places_text(f.places),
        restore_entry = restore_entry(f.restore_sh.as_ref()),
        program_entry = program_entry(f.program.as_ref(), f.static_binary.as_ref()),
        program_hint = program_hint(f.program.as_ref(), f.static_binary.as_ref(), f.age.as_ref()),
        copy_first = copy_first(f.age.as_ref()),
        pair_check = pair_check(f.age.as_ref()),
        recovery_lines = recovery_lines(f.age.as_ref()),
        restore_cmd = match f.age {
            Some(AgeFact::InKit { .. }) => "\"$KIT/RESTORE.sh\"",
            _ => "./RESTORE.sh",
        },
        age_tool_note = age_tool_note(f.age.as_ref()),
        age_entry = age_entry(f.age.as_ref()),
    )
}

/// Before the sheet's first command (HEIR-2, ADR-0012 item 339): copy the
/// kit's folder to the machine's own disk and make its programs runnable
/// there. A FAT or exFAT stick, as a desktop mounts it, keeps no execute
/// bit, so the kit's programs do not run from it ("Permission denied").
fn copy_first(age: Option<&AgeFact>) -> String {
    let (programs, from) = match age {
        Some(AgeFact::InKit { .. }) => (
            "    chmod 755 ~/kit/RESTORE.sh ~/kit/age ~/kit/age-keygen \\\n        ~/kit/tapectl-*",
            "The commands below run that copy, in ~/kit, by its path.",
        ),
        _ => (
            "    chmod 755 ~/kit/RESTORE.sh ~/kit/tapectl-*\n    cd ~/kit",
            "The commands below run that copy, from ~/kit.",
        ),
    };
    format!(
        "\
FIRST, COPY THIS KIT TO THE MACHINE'S OWN DISK
----------------------------------------------
Before you run anything from this kit, copy its folder from the
stick or disc it came on to the computer's own disk, make its
programs runnable there, and run them from that copy. A USB
stick formatted FAT or exFAT does not keep the mark that lets a
program run, so a program run from the stick is refused with
\"Permission denied\". With the kit's folder at
/media/usb/tapectl-heir-kit (only an example: yours is where
the stick is mounted):

    cp -r /media/usb/tapectl-heir-kit ~/kit
{programs}

{from}
Where a program still will not run for want of that mark, bash
runs the script all the same: bash ~/kit/RESTORE.sh, with the
same options.

"
    )
}

/// HOW TO CHECK THE PAIR's commands (item 336), File 1's words exactly
/// (`age-keygen -y escrow.key > escrow.pub`, then `sha256sum escrow.pub`).
/// With age in the kit, the heir first puts the kit's folder first on PATH
/// by its real path, from a working folder of their own: the secret is
/// typed there, never onto the kit's medium (often a USB stick, which
/// travels with the kit). A kit without age (UX4-9) has the heir unpack
/// the release's tarball in ~/kit and put its `age` folder first on PATH,
/// with the same `command -v` check, then type the secret in a folder of
/// their own, as with age in the kit. Otherwise any age 1.3 or newer.
fn pair_check(age: Option<&AgeFact>) -> String {
    match age {
        Some(AgeFact::InKit { version, .. }) => format!(
            "\
Work in a folder of your own on this machine's disk, NOT in the
kit's folder or on its medium: the secret must never be left
beside the kit. Put the kit's folder (the copy in ~/kit, as
above) first on PATH, so that the age and age-keygen in it (age
{version}) run, not an older age the machine may have, which
cannot read this kind of secret:

    KIT=\"$HOME/kit\"
    export PATH=\"$KIT:$PATH\"
    command -v age-keygen

The last command must print the kit's folder followed by
/age-keygen. Then type the secret, alone, on one line of a file
in your own folder (say escrow.key), and there run these two
commands:

    age-keygen -y escrow.key > escrow.pub
    sha256sum escrow.pub
"
        ),
        Some(AgeFact::AtRelease {
            version,
            tarball_name,
            ..
        }) => format!(
            "\
This kit holds no age, and the machine's own may be older than
1.3, which cannot read this kind of secret. Download age
{version} into ~/kit, where the commands above left you, and
check it, as WHAT ELSE IS IN THIS ENVELOPE says. Then unpack it
there and put its folder first on PATH:

    tar -xzf {tarball_name}
    export PATH=\"$HOME/kit/age:$PATH\"
    command -v age-keygen

The last command must print the kit's folder followed by
/age/age-keygen (in a new shell, set PATH again). Then go to a
folder of your own on this machine's disk, NOT the kit's folder
or its medium: the secret must never be left beside the kit.
Type the secret, alone, on one line of a file in that folder
(say escrow.key), and there run these two commands, with age 1.3
or newer (the one just put on PATH):

    age-keygen -y escrow.key > escrow.pub
    sha256sum escrow.pub
"
        ),
        None => "\
Type the secret, alone, on one line of a file (say escrow.key)
and run these two commands, with age 1.3 or newer (an older
age-keygen cannot read this kind of secret; `age --version`
says which you have):

    age-keygen -y escrow.key > escrow.pub
    sha256sum escrow.pub
"
        .to_string(),
    }
}

/// The recovery commands (item 336). With age in the kit they run from
/// the heir's own folder, the kit's folder first on PATH (so RESTORE.sh,
/// which runs `age` from PATH, and the `age -d` line run the kit's age),
/// the kit's RESTORE.sh and catalog.db.age named by their path, and the
/// plaintext catalog written to the heir's folder, not the kit's medium.
fn recovery_lines(age: Option<&AgeFact>) -> String {
    match age {
        Some(AgeFact::InKit { .. }) => "\
as its key. Run these from your own folder, with the kit's
folder first on PATH as above (in a new shell, set KIT and PATH
again): the kit's RESTORE.sh and catalog.db.age are named by
their path.

    TAPE_DEVICE=/dev/nst0 \"$KIT/RESTORE.sh\" --list \\
        --key escrow.key
    TAPE_DEVICE=/dev/nst0 \"$KIT/RESTORE.sh\" --restore \\
        --key escrow.key --all --to ./out
    age -d -i escrow.key -o catalog.db \"$KIT/catalog.db.age\""
            .to_string(),
        _ => "\
as its key:

    TAPE_DEVICE=/dev/nst0 ./RESTORE.sh --list --key escrow.key
    TAPE_DEVICE=/dev/nst0 ./RESTORE.sh --restore \\
        --key escrow.key --all --to ./out
    age -d -i escrow.key -o catalog.db catalog.db.age"
            .to_string(),
    }
}

/// What step 3's tool list adds to its `age` line (item 336).
fn age_tool_note(age: Option<&AgeFact>) -> String {
    match age {
        Some(AgeFact::InKit { version, .. }) => format!(
            "            \
This kit's folder holds age {version}: HOW TO CHECK
            THE PAIR says how to run it.
"
        ),
        Some(AgeFact::AtRelease { .. }) => "            \
THIS KIT HOLDS NO age: WHAT ELSE IS IN THIS
            ENVELOPE says where to get it.
"
        .to_string(),
        None => String::new(),
    }
}

/// The list entries for the age in the kit's folder (item 336), with the
/// sha256 and size an heir checks each program against; or, for a kit
/// without age, the release to download and its tarball's sha256.
fn age_entry(age: Option<&AgeFact>) -> String {
    match age {
        None => String::new(),
        Some(AgeFact::InKit {
            version,
            arch,
            age,
            age_keygen,
        }) => format!(
            "
  age              age {version} (age-encryption.org), the program
                   that decrypts the tapes and catalog.db.age,
                   for Linux on {arch} machines: a file in the
                   same folder as catalog.db.age (it is not on
                   paper). It is static: it needs no library
                   from the machine and no installation. An age
                   older than 1.3 cannot read these tapes' keys,
                   so run this one (HOW TO CHECK THE PAIR says
                   how). Check the copy against this sheet:

    sha256sum age

      sha256  {age_sha}
      size    {age_bytes} bytes

  age-keygen       From the same release of age, static too: the
                   program HOW TO CHECK THE PAIR runs. Check the
                   copy against this sheet:

    sha256sum age-keygen

      sha256  {keygen_sha}
      size    {keygen_bytes} bytes

  age-LICENSE      The licence age is distributed under (BSD
                   3-Clause), which goes with every copy of it.
",
            age_sha = age.0,
            age_bytes = age.1,
            keygen_sha = age_keygen.0,
            keygen_bytes = age_keygen.1,
        ),
        Some(AgeFact::AtRelease {
            version,
            url,
            tarball_name,
            sha256,
        }) => format!(
            "
  age              NOT IN THIS KIT. The tapes and catalog.db.age
                   need age 1.3 or later (age-encryption.org):
                   they are encrypted to post-quantum keys,
                   which an older age cannot read. Its Linux
                   build is static and needs no installation.
                   Download age {version} from

    {url}

                   and check it against this sheet before
                   unpacking it with tar -xzf, which makes a
                   folder age that holds age and age-keygen
                   (HOW TO CHECK THE PAIR puts it on PATH):

    sha256sum {tarball_name}

      sha256  {sha256}
"
        ),
    }
}

/// The characters of one line of the escrow public key on the sheet: with
/// its indent of four, the sheet's 64 columns. A post-quantum key is 1,959
/// characters (3 × 653), so no width that fits gives equal lines: every line
/// is this wide but the last.
const KEY_LINE_WIDTH: usize = 60;

/// The escrow public key printed whole (item 336): [`KEY_LINE_WIDTH`]
/// characters a line, indented four, nothing added or left out.
fn key_lines(key: &str) -> String {
    key.as_bytes()
        .chunks(KEY_LINE_WIDTH)
        .map(|c| format!("    {}", String::from_utf8_lossy(c)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The escrow identity's FINGERPRINT (item 336) as one line of lowercase
/// hex: the sha256 of the line `age-keygen -y` writes for `key`, the key and
/// one newline, which is what `sha256sum escrow.pub` prints and what the
/// sheet prints in groups ([`fingerprint_lines`]).
pub fn fingerprint(key: &str) -> String {
    let line = format!("{key}\n");
    let mut hashing = crate::util::HashingReader::new(line.as_bytes());
    std::io::copy(&mut hashing, &mut std::io::sink()).expect("reading a string cannot fail");
    hashing.finalize_hex()
}

/// The cells of each row of the sheet's box for the escrow secret, after
/// its printed prefix `AGE-SECRET-KEY-PQ-1`: 58 characters, as the box in
/// [`render_cover_text`] draws them.
pub const SECRET_BOX_ROWS: [usize; 3] = [20, 20, 18];

/// The escrow secret as the sheet's box groups it (UX-7, ADR-0012 item
/// 339): its prefix and first row on one line, then the other rows under
/// the first, one character a cell, a space between, so the screen reads as
/// the box is written. A secret of another shape is one line, whole.
pub fn secret_rows(secret: &str) -> Vec<String> {
    const PREFIX: &str = "AGE-SECRET-KEY-PQ-1";
    let rest = match secret.strip_prefix(PREFIX) {
        Some(rest) if rest.len() == SECRET_BOX_ROWS.iter().sum::<usize>() && rest.is_ascii() => {
            rest
        }
        _ => return vec![secret.to_string()],
    };
    let mut rows = Vec::new();
    let mut at = 0;
    for (i, n) in SECRET_BOX_ROWS.iter().enumerate() {
        let cells: Vec<String> = rest[at..at + n].chars().map(String::from).collect();
        let lead = if i == 0 {
            PREFIX.to_string()
        } else {
            " ".repeat(PREFIX.len())
        };
        rows.push(format!("{lead} {}", cells.join(" ")));
        at += n;
    }
    rows
}

/// The characters of a key [`key_for_display`] shows before its `…`.
const DISPLAY_KEY_CHARS: usize = 20;

/// A public key as a line of output shows it (PQ-3, UX-7): a short key
/// whole, a long one (a post-quantum key is 1,959 characters) as its first
/// [`DISPLAY_KEY_CHARS`] characters, `…`, its length and its FINGERPRINT,
/// the sheet's way of telling one key from another.
pub fn key_for_display(key: &str) -> String {
    let n = key.chars().count();
    if n <= 2 * DISPLAY_KEY_CHARS {
        return key.to_string();
    }
    let head: String = key.chars().take(DISPLAY_KEY_CHARS).collect();
    format!("{head}… ({n} characters, FINGERPRINT {})", fingerprint(key))
}

/// The escrow identity's FINGERPRINT (item 336): the sha256 of the line
/// `age-keygen -y` writes for it, the key and one newline (1,960 bytes,
/// measured with age 1.3.2), in lowercase hex as `sha256sum escrow.pub`
/// prints it, as two lines of eight groups of four digits, indented eight.
/// Each line is one half of what `sha256sum` prints.
fn fingerprint_lines(key: &str) -> String {
    fingerprint(key)
        .as_bytes()
        .chunks(32)
        .map(|half| {
            let groups: Vec<&str> = half
                .chunks(4)
                .map(|g| std::str::from_utf8(g).expect("hex is ASCII"))
                .collect();
            format!("        {}", groups.join(" "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The list entry for the RESTORE.sh in the kit's folder (item 317), with the
/// sha256 and size an heir checks it against. Empty when the kit carries none.
fn restore_entry(r: Option<&ScriptFact>) -> String {
    let Some(r) = r else {
        return String::new();
    };
    format!(
        "
  RESTORE.sh       The heir's restore script: the file tapectl
                   {version} writes as File 2 of every tape, in the
                   same folder as catalog.db.age (it is not on
                   paper). It reads every Layout 3 tape written by
                   tapectl {version} or an earlier release, so when a
                   tape's own RESTORE.sh does not read that tape,
                   run this one in its place, with the same options.
                   Check the copy against this sheet:

    sha256sum RESTORE.sh

      sha256  {sha}
      size    {bytes} bytes
",
        version = r.version,
        sha = r.sha256,
        bytes = r.bytes,
    )
}

/// The list entries for the tapectl programs in the kit's folder (#485,
/// #486), with the sha256 and size an heir checks each file against. Empty
/// when the kit carries none. A hash is one unbroken line so it can be
/// searched for. The release's static build, when the kit holds it, comes
/// first; when the kit holds none, its URL follows the program's entry, with
/// no hash: the kit states one only for a file it holds.
fn program_entry(p: Option<&ProgramFact>, s: Option<&StaticFact>) -> String {
    let Some(p) = p else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(StaticFact::InKit(st)) = s {
        out.push_str(&format!(
            "
  {name}
                   The tapectl program to try first: tapectl
                   {version} for Linux on {arch} machines, built
                   static, so it needs no library from the machine
                   and runs on a different Linux from the one that
                   made this kit. A file in the same folder as
                   catalog.db.age. Check the copy against this sheet:

    sha256sum {name}

      sha256  {sha}
      size    {bytes} bytes
",
            name = st.file_name,
            version = st.version,
            arch = st.arch,
            sha = st.sha256,
            bytes = st.bytes,
        ));
    }
    let is_static = if matches!(s, Some(StaticFact::RunningIs)) {
        "
                   It is static: it needs no library from the
                   machine, so it runs on any Linux on {arch}
                   machines."
            .replace("{arch}", p.arch)
    } else {
        String::new()
    };
    out.push_str(&format!(
        "
  {name:<16} The program that made this kit, a file in the same
                   folder as catalog.db.age (it is not on paper). It
                   is tapectl {version} for Linux on {arch} machines,
                   and its source is at
                   https://github.com/mikmorg/tapectl, tag v{version}.{is_static}
                   Check the copy against this sheet:

    sha256sum {name}

      sha256  {sha}
      size    {bytes} bytes
",
        name = p.file_name,
        version = p.version,
        arch = p.arch,
        sha = p.sha256,
        bytes = p.bytes,
    ));
    if let Some(StaticFact::AtRelease { url }) = s {
        out.push_str(&format!(
            "
                   It may need libraries a different Linux lacks.
                   A static build of the same release needs none.
                   It is not in this kit; download it from

    {url}

                   and check it against the SHA256SUMS file of the
                   same release (sha256sum -c SHA256SUMS).
"
        ));
    }
    out
}

/// What step 2 of IF YOU HAVE tapectl adds when the kit carries tapectl.
///
/// HEIR-11 (ADR-0012 item 341): the kit's tapectl is named as it runs from
/// where the sheet puts the heir. With age in the kit, that is a folder of
/// their own with `KIT` set to the kit's copy (HOW TO CHECK THE PAIR), so
/// `"$KIT/<name>"`, as `"$KIT/RESTORE.sh"`; a `./<name>` there names
/// nothing. Without age, the sheet has them `cd ~/kit`, so `./<name>`.
fn program_hint(p: Option<&ProgramFact>, s: Option<&StaticFact>, age: Option<&AgeFact>) -> String {
    let Some(p) = p else {
        return String::new();
    };
    let in_kit = matches!(age, Some(AgeFact::InKit { .. }));
    let run = |name: &str| {
        if in_kit {
            format!("\"$KIT/{name}\"")
        } else {
            format!("./{name}")
        }
    };
    let (first, otherwise) = match s {
        Some(StaticFact::InKit(st)) => (
            st.file_name.as_str(),
            format!(
                "try {}; if neither does, the source link below builds it",
                run(&p.file_name)
            ),
        ),
        Some(StaticFact::AtRelease { .. }) => (
            p.file_name.as_str(),
            "download the static build named below; failing that, the source link below \
             builds it"
                .to_string(),
        ),
        _ => (
            p.file_name.as_str(),
            "the source link below builds it".to_string(),
        ),
    };
    let tail = format!(
        "If it will not run on your machine, {otherwise} (File 1 on every tape, in \
         \"tapectl itself\", says how)."
    );
    if in_kit {
        format!(
            "\n{}\n\n       {} \\\n           volume identify --device /dev/nst0\n\n{}\n",
            wrap_prose(
                "A copy of tapectl is in this kit's folder. From your own folder, with KIT \
                 set as in HOW TO CHECK THE PAIR, run it by its path wherever a command on \
                 this sheet says `tapectl`, as in:",
                3,
                SHEET_WIDTH
            ),
            run(first),
            wrap_prose(&tail, 3, SHEET_WIDTH),
        )
    } else {
        format!(
            "\n{}\n",
            wrap_prose(
                &format!(
                    "A copy of tapectl is in this kit's folder: from ~/kit, run it as {} \
                     wherever a command on this sheet says `tapectl`. {tail}",
                    run(first)
                ),
                3,
                SHEET_WIDTH
            )
        )
    }
}

/// The cover sheet's width in columns.
const SHEET_WIDTH: usize = 64;

/// `text` as lines of at most `width` columns, each indented `indent`; a
/// word longer than a line has one of its own.
fn wrap_prose(text: &str, indent: usize, width: usize) -> String {
    let pad = " ".repeat(indent);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && indent + line.len() + 1 + word.len() > width {
            lines.push(format!("{pad}{line}"));
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(format!("{pad}{line}"));
    }
    lines.join("\n")
}

/// The same cover sheet as a self-contained printable page.
///
/// No external resources of any kind — the QR is an inline SVG, the styling
/// is one inline `<style>`. A page that fetched anything would be a page that
/// renders blank in the situation it exists for.
///
/// The QR and the boxed `age1pq1…` at the top are the escrow IDENTITY (public
/// half) and are captioned as such — a black box around a Bech32 string is
/// exactly what an heir would otherwise take for "the key" (issue #341). The
/// hand-fill box for the secret is the one inside the `<pre>` text, so there
/// is a single place to write it on either rendering.
///
/// The QR (item 336) carries the 1,959-character key as its exact, lowercase
/// text, in byte mode: Go age refuses the upper-cased `AGE1PQ1…` that the
/// smaller alphanumeric mode would carry ("unknown recipient type"), so that
/// would scan to a key nothing takes. That is QR version 37 at the crate's
/// default error correction (M; measured over 40 keys, every one 37), 165
/// modules and 8 of quiet zone; printed 110 mm wide, a module is 110 / 173 =
/// 0.64 mm (0.59 mm even at version 40), and 110 mm fits an A4 or Letter
/// page.
fn render_cover_html(f: &KitFacts) -> Result<String> {
    let qr = qr_svg(f.escrow_public_key)?;
    let text = render_cover_text(f);
    let escaped = html_escape(&text);
    Ok(format!(
        "<!doctype html>
<html lang=\"en\">
<head>
<meta charset=\"utf-8\">
<title>Archive Recovery Kit</title>
<style>
  body {{ font-family: Georgia, 'Times New Roman', serif; margin: 2rem auto;
          max-width: 46rem; line-height: 1.45; }}
  .qr {{ text-align: center; margin: 1.5rem 0; }}
  .qr svg {{ width: 110mm; height: 110mm; }}
  .label {{ text-align: center; font-weight: bold; letter-spacing: .04em;
            margin: .5rem 0 .25rem; }}
  .caption {{ text-align: center; font-size: .9rem; margin: 0 0 .5rem; }}
  .key {{ font-family: ui-monospace, Menlo, Consolas, monospace;
          font-size: 1.05rem; word-break: break-all; text-align: center;
          border: 2px solid #000; padding: .75rem; margin: 1rem 0; }}
  pre {{ font-family: ui-monospace, Menlo, Consolas, monospace;
         font-size: .82rem; white-space: pre-wrap; }}
  @media print {{ body {{ margin: 0; max-width: none; }} }}
</style>
</head>
<body>
<div class=\"label\">ESCROW IDENTITY (public half)</div>
<div class=\"caption\">Says WHICH secret is needed. It is not the secret and \
decrypts nothing by itself. The secret goes in the box marked WRITE IT HERE \
below.</div>
<div class=\"qr\">{qr}</div>
<div class=\"key\">{key}</div>
<pre>{escaped}</pre>
</body>
</html>
",
        qr = qr,
        key = html_escape(f.escrow_public_key),
        escaped = escaped,
    ))
}

/// Encode `data` as a QR code and render it as a standalone SVG fragment.
fn qr_svg(data: &str) -> Result<String> {
    use qrcode::render::svg;
    use qrcode::QrCode;

    let code = QrCode::new(data.as_bytes())
        .map_err(|e| TapectlError::Other(format!("QR encoding failed: {e}")))?;
    Ok(code
        .render()
        .min_dimensions(240, 240)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build())
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// The escrow key the sheet-rendering tests print: a real post-quantum
    /// public key (`age1pq1…`, 1,959 characters), made once per test binary
    /// by the generator `key generate --escrow` and `init` use. The kit is
    /// laid out for this kind of key alone (ADR-0012 item 336).
    fn escrow() -> &'static str {
        static KEY: std::sync::LazyLock<String> =
            std::sync::LazyLock::new(|| crate::crypto::keys::generate_keypair().public_key);
        KEY.as_str()
    }

    /// An X25519 escrow public key, as a 2.0 or 2.1 home holds: the kit
    /// refuses it (item 337).
    const X25519_ESCROW: &str = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p";

    fn conn_with_escrow() -> Connection {
        // Built through the real helpers, not hand-rolled SQL: the escrow key
        // lives on `encryption_keys` (migration 003), not on `tenants`, and a
        // fixture that guessed otherwise would test nothing.
        let conn = crate::db::open_memory().unwrap();
        let op_id = queries::insert_tenant(&conn, "op", None, true).unwrap();
        let escrow = crate::crypto::keys::generate_keypair().public_key;
        queries::insert_escrow_key(&conn, op_id, "op-escrow", &escrow, &escrow, None).unwrap();
        conn
    }

    /// Item 337: a kit is never sealed to an X25519 escrow. Refused by name
    /// before anything is written, the directory included.
    #[test]
    fn an_x25519_escrow_is_refused_before_the_kit_writes_anything() {
        let conn = crate::db::open_memory().unwrap();
        let op_id = queries::insert_tenant(&conn, "op", None, true).unwrap();
        queries::insert_escrow_key(
            &conn,
            op_id,
            "op-escrow",
            X25519_ESCROW,
            X25519_ESCROW,
            None,
        )
        .unwrap();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let program = fake_program();
        let err = generate_with_programs(
            &conn,
            &home_in(&tmp),
            &out,
            program.path(),
            None,
            &|_| Ok(String::new()),
            &opens_ok,
            &KitAge::WITHOUT,
        )
        .unwrap_err();
        assert!(
            matches!(err, TapectlError::X25519Recipient { .. }),
            "{err:?}"
        );
        assert!(!out.exists(), "nothing was written");
    }

    /// A small stand-in for the tapectl binary. `generate` copies the running
    /// program, which under `cargo test` is a test binary of hundreds of
    /// megabytes; these tests name this file to `generate_with_program`.
    fn fake_program() -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        fs::write(f.path(), b"#!/bin/sh\necho a stand-in for tapectl\n").unwrap();
        f
    }

    /// A home for a test kit: its work directory (`<home>/tmp`) is where the
    /// plaintext snapshot is made (S-2). The catalog is `conn`, in memory.
    fn home_in(tmp: &TempDir) -> TapectlPaths {
        TapectlPaths::new(tmp.path().join("home"))
    }

    fn sha256_of(path: &Path) -> String {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(fs::read(path).unwrap()))
    }

    #[test]
    fn refuses_when_no_escrow_recipient_is_registered() {
        let conn = crate::db::open_memory().unwrap();
        let tmp = TempDir::new().unwrap();
        let err = generate_with_program(&conn, &home_in(&tmp), tmp.path(), fake_program().path())
            .expect_err("a kit with nobody to address it to must not be produced");
        let msg = err.to_string();
        assert!(
            msg.contains("key generate --escrow"),
            "the refusal must tell the operator how to fix it; got: {msg}"
        );
        // Item 336, plan step 10: a post-quantum public key is 1,959
        // characters, so the hint names a file, and how to make it.
        assert!(
            msg.contains("`tapectl key import --escrow escrow.pub`")
                && msg.contains("`age-keygen -y escrow.key > escrow.pub`")
                && !msg.contains("<age1"),
            "{msg}"
        );
    }

    #[test]
    fn produces_all_four_artifacts_and_logs_one_event() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");

        let report = generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path())
            .expect("kit generation");

        assert!(report.cover_txt.exists(), "COVER.txt must exist");
        assert!(report.html.exists(), "the HTML page must exist");
        assert!(report.catalog_age.exists(), "the bundle must exist");
        assert!(
            report.catalog_bytes > 0,
            "an empty bundle is a silent failure, not a kit"
        );

        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE action = 'escrow_kit_generated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 1, "generation must leave exactly one audit event");
    }

    /// The plaintext snapshot is an intermediate. If it survives, the kit
    /// directory holds an unencrypted copy of the whole catalog next to the
    /// encrypted one — which would quietly defeat the encryption.
    #[test]
    fn no_plaintext_snapshot_is_left_behind() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap();

        let leftovers: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("catalog-snapshot") || n.ends_with(".db"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "plaintext catalog snapshot left in the kit directory: {leftovers:?}"
        );
    }

    /// S-2: the plaintext snapshot is made in the home's work directory
    /// (`<home>/tmp`, mode 0700, swept), never in the kit's directory, which
    /// is often a USB stick: a crash there would leave every tenant's names
    /// and hashes in the clear. A listing after success cannot see the file,
    /// so the snapshot's path is recorded as it is made.
    #[test]
    fn the_plaintext_snapshot_is_made_in_the_homes_work_dir_not_the_kit_dir() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let out = tmp.path().join("kit");
        SNAPSHOT_MADE_AT.with(|c| *c.borrow_mut() = None);
        generate_with_program(
            &conn,
            &TapectlPaths::new(home.clone()),
            &out,
            fake_program().path(),
        )
        .unwrap();
        let made_at = SNAPSHOT_MADE_AT
            .with(|c| c.borrow().clone())
            .expect("the snapshot was made (positive control)");
        let dir = made_at.parent().unwrap();
        assert_ne!(
            dir,
            out.as_path(),
            "snapshot made in the kit's directory: {made_at:?}"
        );
        assert!(
            !made_at.starts_with(&out),
            "snapshot made under the kit's directory: {made_at:?}"
        );
        assert!(
            made_at.starts_with(home.join("tmp")),
            "snapshot not under the home's work dir: {made_at:?}"
        );
        assert!(!made_at.exists(), "the snapshot is gone after the run");
        assert!(!dir.exists(), "its work directory is gone after the run");
    }

    /// The bundle must actually be age ciphertext addressed to the escrow
    /// recipient — not the plaintext database renamed, which would pass every
    /// existence assertion above.
    #[test]
    fn the_bundle_is_real_age_ciphertext_not_a_renamed_database() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap();

        let bytes = fs::read(out.join("catalog.db.age")).unwrap();
        assert!(
            bytes.starts_with(b"age-encryption.org/"),
            "bundle does not begin with an age header"
        );
        assert!(
            !bytes.starts_with(b"SQLite format 3"),
            "the bundle IS the plaintext database — encryption did not happen"
        );
    }

    /// Item 336, step 2b: the kit's `catalog.db.age` is sealed to the escrow
    /// alone, post-quantum only: one header, at the file's start, of one
    /// `mlkem768x25519` stanza and one grease stanza, nothing else (the
    /// scanner's positive control is `volume::restore::header_scan_tests`).
    #[test]
    fn the_bundle_is_sealed_to_the_escrow_alone_post_quantum_only() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap();
        let headers = crate::crypto::recipient::scan_age_headers(
            &fs::read(out.join("catalog.db.age")).unwrap(),
        );
        assert_eq!(headers.len(), 1, "{headers:?}");
        assert_eq!(headers[0].offset, 0, "{headers:?}");
        assert!(headers[0].is_post_quantum_only(), "{headers:?}");
        assert_eq!(headers[0].recipients(), 1, "{headers:?}");
    }

    /// #485 (ADR-0012 item 109): the kit carries the program that made it, so
    /// the heir's one tool for reading around a damaged slice does not depend
    /// on a repository still existing. The copy is there, it runs (mode 0755),
    /// it is byte for byte the program named, and the cover sheet and the HTML
    /// page name it with the sha256 and size of the file as the kit holds it.
    #[test]
    fn the_kit_carries_the_program_and_both_pages_name_it_with_its_hash() {
        use std::os::unix::fs::PermissionsExt;
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let program = fake_program();

        let report = generate_with_program(&conn, &home_in(&tmp), &out, program.path())
            .expect("kit generation");

        let name = format!("tapectl-{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(report.tapectl_copy, out.join(&name));
        assert!(report.tapectl_copy.is_file(), "the copy is in the kit");
        assert_eq!(
            fs::metadata(&report.tapectl_copy)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "an heir runs it as it lies"
        );
        assert_eq!(
            fs::read(&report.tapectl_copy).unwrap(),
            fs::read(program.path()).unwrap(),
            "the copy is the program, byte for byte"
        );

        // The hash the report and the sheets name is the hash of the file in
        // the kit, computed here independently of the code under test.
        let want = sha256_of(&report.tapectl_copy);
        assert_eq!(report.tapectl_sha256, want);
        assert_eq!(
            report.tapectl_bytes,
            fs::metadata(&report.tapectl_copy).unwrap().len()
        );
        let size_line = format!("size    {} bytes", report.tapectl_bytes);
        for (what, text) in [
            ("COVER.txt", fs::read_to_string(&report.cover_txt).unwrap()),
            ("escrow-kit.html", fs::read_to_string(&report.html).unwrap()),
        ] {
            assert!(text.contains(&name), "{what} names the file {name}");
            assert!(text.contains(&want), "{what} carries the sha256 {want}");
            assert!(text.contains(&size_line), "{what} carries {size_line:?}");
            let flat = flat(&text);
            for needle in [
                "The program that made this kit",
                &format!("for Linux on {} machines", std::env::consts::ARCH),
                "its source is at https://github.com/mikmorg/tapectl",
                &format!("tag v{}", env!("CARGO_PKG_VERSION")),
                &format!("sha256sum {name}"),
                &format!("from ~/kit, run it as ./{name} wherever a command on this sheet says `tapectl`"),
            ] {
                assert!(flat.contains(needle), "{what} lacks {needle:?}:\n{text}");
            }
        }
    }

    /// Item 317's second half: the kit carries this build's RESTORE.sh, the
    /// bytes it writes as File 2 of every tape, mode 0755, and both pages name
    /// it with the sha256 and size of the file as the kit holds it. A
    /// RESTORE.sh reads every Layout 3 tape of its own release or an earlier
    /// one (`tests/recorded_tape.rs` for an older tape),
    /// so an heir whose tape's own File 2 does not read can use this one. A
    /// kit made again over an older one replaces the script, mode and all.
    #[test]
    fn the_kit_carries_restore_sh_and_both_pages_name_it_with_its_hash() {
        use sha2::Digest;
        use std::os::unix::fs::PermissionsExt;
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let script = out.join("RESTORE.sh");
        // An older kit's script, not executable: the new one replaces it.
        fs::create_dir_all(&out).unwrap();
        fs::write(&script, b"#!/bin/sh\necho an older RESTORE.sh\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();

        let report = generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path())
            .expect("kit generation");

        let file_2 = crate::volume::heir::RESTORE_SH.as_bytes();
        assert_eq!(report.restore_sh, script);
        assert!(script.is_file(), "the kit holds RESTORE.sh");
        assert_eq!(
            fs::read(&script).unwrap(),
            file_2,
            "the kit's RESTORE.sh is File 2, byte for byte"
        );
        assert_eq!(
            fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755,
            "an heir runs it as it lies"
        );
        // The hash the sheets name, computed here from the constant the
        // volume builder writes, independently of the code under test.
        let want = format!("{:x}", sha2::Sha256::digest(file_2));
        assert_eq!(sha256_of(&script), want);
        assert_eq!(report.restore_sh_sha256, want);
        assert_eq!(report.restore_sh_bytes, file_2.len() as u64);
        let size_line = format!("size    {} bytes", file_2.len());
        for (what, text) in [
            (
                "COVER.txt",
                fs::read_to_string(out.join("COVER.txt")).unwrap(),
            ),
            (
                "escrow-kit.html",
                fs::read_to_string(out.join("escrow-kit.html")).unwrap(),
            ),
        ] {
            // The sha256 and size stand right under the script's own check
            // line, not under another file's.
            let at = text
                .find("sha256sum RESTORE.sh")
                .unwrap_or_else(|| panic!("{what} lacks `sha256sum RESTORE.sh`:\n{text}"));
            let entry: String = text[at..].lines().take(4).collect::<Vec<_>>().join("\n");
            assert!(
                entry.contains(&want),
                "{what} carries the sha256 {want}: {entry}"
            );
            assert!(
                entry.contains(&size_line),
                "{what} carries {size_line:?}: {entry}"
            );
            let flat = flat(&text);
            for needle in [
                "RESTORE.sh The heir's restore script",
                "File 2 of every tape",
                &format!(
                    "reads every Layout 3 tape written by tapectl {} or an earlier release",
                    env!("CARGO_PKG_VERSION")
                ),
                "run this one in its place",
            ] {
                assert!(flat.contains(needle), "{what} lacks {needle:?}:\n{text}");
            }
        }
    }

    /// A stand-in ELF64 (little-endian) with two program headers: a PT_LOAD,
    /// and a PT_INTERP when `interp` (a dynamically linked program) or a
    /// PT_NOTE when not (a static one). It does not run; the tests that need a
    /// version pass `version_of`.
    fn elf_stand_in(interp: bool, machine: u16) -> tempfile::NamedTempFile {
        let mut b = vec![0u8; 64 + 2 * 56];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2; // ELFCLASS64
        b[5] = 1; // little-endian
        b[6] = 1; // EV_CURRENT
        b[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN, as static-pie is
        b[18..20].copy_from_slice(&machine.to_le_bytes());
        b[20..24].copy_from_slice(&1u32.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        b[52..54].copy_from_slice(&64u16.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        b[56..58].copy_from_slice(&2u16.to_le_bytes()); // e_phnum
        b[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        let second: u32 = if interp { 3 } else { 4 };
        b[120..124].copy_from_slice(&second.to_le_bytes());
        b.extend_from_slice(b"the rest of a program");
        let f = tempfile::NamedTempFile::new().unwrap();
        fs::write(f.path(), &b).unwrap();
        f
    }

    const X86_64: u16 = 62;

    fn this_version(_: &Path) -> Result<String> {
        Ok(env!("CARGO_PKG_VERSION").to_string())
    }

    /// The tests' stand-in ELF headers do not run: they open a catalog.
    fn opens_ok(_: &Path) -> Result<()> {
        Ok(())
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// T3-5: a table that does not fit the file is refused before it is
    /// sized into an allocation.
    #[test]
    fn a_program_table_past_the_end_of_the_file_is_refused_unallocated() {
        assert_eq!(program_table_len(64, 56, 2, 4096), Some(112));
        assert_eq!(program_table_len(64, 56, 2, 64 + 112), Some(112));
        assert_eq!(program_table_len(64, 56, 2, 64 + 111), None);
        assert_eq!(program_table_len(64, 0xFFFF, 0xFFFF, 4096), None);
        assert_eq!(program_table_len(u64::MAX, 56, 1, u64::MAX), None);
    }

    /// #486: the ELF reader tells a static program (no PT_INTERP) from a
    /// dynamic one, and a script from either. The positive control is a real
    /// ELF: this test binary, dynamically linked on a gnu target.
    #[test]
    fn elf_facts_tell_static_from_dynamic_and_a_script_from_both() {
        let st = elf_facts(elf_stand_in(false, X86_64).path()).unwrap();
        assert_eq!(
            st,
            Some(ElfFacts {
                is_static: true,
                x86_64: true
            })
        );
        let dy = elf_facts(elf_stand_in(true, X86_64).path()).unwrap();
        assert_eq!(dy.map(|f| f.is_static), Some(false));
        let arm = elf_facts(elf_stand_in(false, 183).path()).unwrap();
        assert_eq!(arm.map(|f| f.x86_64), Some(false));
        assert_eq!(elf_facts(fake_program().path()).unwrap(), None);
        let me = elf_facts(&std::env::current_exe().unwrap())
            .unwrap()
            .expect("this test binary is an ELF");
        if cfg!(target_env = "gnu") {
            assert!(!me.is_static, "a gnu test binary has an interpreter");
        }
    }

    /// #486 (ADR-0012 item 234): `--static-binary` with the release's static
    /// build. It is copied in beside the running program's copy as
    /// `tapectl-<version>-x86_64-linux-musl`, mode 0755, and both pages name it
    /// FIRST with the sha256 and size of the file in the kit.
    #[test]
    fn a_static_binary_is_copied_in_and_named_first() {
        use std::os::unix::fs::PermissionsExt;
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let program = fake_program();
        let st = elf_stand_in(false, X86_64);
        let report = generate_with_programs(
            &conn,
            &home_in(&tmp),
            &out,
            program.path(),
            Some(st.path()),
            &this_version,
            &opens_ok,
            &KitAge::WITHOUT,
        )
        .expect("kit generation");

        let name = format!("tapectl-{}-x86_64-linux-musl", env!("CARGO_PKG_VERSION"));
        let running = format!("tapectl-{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            files_in(&out),
            [
                "COVER.txt",
                "RESTORE.sh",
                "catalog.db.age",
                "escrow-kit.html",
                running.as_str(),
                name.as_str()
            ]
        );
        let copy = report.static_copy.as_ref().expect("a static copy");
        assert_eq!(copy.path, out.join(&name));
        assert_eq!(fs::read(&copy.path).unwrap(), fs::read(st.path()).unwrap());
        assert_eq!(
            fs::metadata(&copy.path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let want = sha256_of(&copy.path);
        assert_eq!(copy.sha256, want);
        assert!(!report.program_is_static);
        assert_eq!(report.static_url, None, "the kit holds it: no URL");
        assert_eq!(
            report.tapectl_sha256,
            sha256_of(&out.join(&running)),
            "the running program's copy is still there, named as before"
        );
        for (what, text) in [
            ("COVER.txt", fs::read_to_string(&report.cover_txt).unwrap()),
            ("escrow-kit.html", fs::read_to_string(&report.html).unwrap()),
        ] {
            let flat = flat(&text);
            assert!(flat.contains(&want), "{what} carries the sha256 {want}");
            assert!(
                flat.contains(&format!("size {} bytes", copy.bytes)),
                "{what}"
            );
            assert!(flat.contains(&format!("sha256sum {name}")), "{what}");
            assert!(flat.contains("The tapectl program to try first"), "{what}");
            assert!(flat.contains("runs on a different Linux"), "{what}");
            assert!(
                flat.contains(&format!(
                    "from ~/kit, run it as ./{name} wherever a command on this sheet says `tapectl`"
                )),
                "{what}: {text}"
            );
            let first = text.find(&format!("sha256sum {name}")).unwrap();
            let second = text.find(&format!("sha256sum {running}\n")).unwrap();
            assert!(first < second, "{what} names the static build first");
            // (A kit without age names age's release; never tapectl's.)
            assert!(
                !flat.contains("mikmorg/tapectl/releases/download"),
                "{what}: no URL"
            );
        }
    }

    /// #486: a `--static-binary` that is not static (it asks for a program
    /// interpreter), or not an ELF at all, is refused before anything is
    /// written.
    #[test]
    fn a_dynamic_or_non_elf_static_binary_is_refused() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let dynamic = elf_stand_in(true, X86_64);
        let script = fake_program();
        for (file, said) in [
            (dynamic.path(), "is not static"),
            (script.path(), "is not a Linux program"),
        ] {
            let err = generate_with_programs(
                &conn,
                &home_in(&tmp),
                &out,
                fake_program().path(),
                Some(file),
                &this_version,
                &opens_ok,
                &KitAge::WITHOUT,
            )
            .expect_err("refused");
            let msg = err.to_string();
            assert!(msg.contains(said), "{msg}");
            assert!(msg.contains(&static_asset_url()), "names the asset: {msg}");
            assert!(!out.exists(), "nothing written");
        }
    }

    /// #486: a `--static-binary` of another release is refused: a kit names
    /// one release.
    #[test]
    fn a_static_binary_of_another_version_is_refused() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let st = elf_stand_in(false, X86_64);
        let err = generate_with_programs(
            &conn,
            &home_in(&tmp),
            &out,
            fake_program().path(),
            Some(st.path()),
            &|_: &Path| Ok("1.0.0".to_string()),
            &opens_ok,
            &KitAge::WITHOUT,
        )
        .expect_err("refused");
        let msg = err.to_string();
        assert!(
            msg.contains(&format!(
                "is tapectl 1.0.0, not {}",
                env!("CARGO_PKG_VERSION")
            )),
            "{msg}"
        );
        assert!(!out.exists(), "nothing written");
    }

    /// #486: the running program is not static and no `--static-binary` was
    /// given. The sheet names the release asset's URL and that release's
    /// SHA256SUMS, and states a sha256 only for the file the kit holds.
    #[test]
    fn without_a_static_binary_the_sheet_names_the_release_asset() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let report =
            generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap();
        let url = format!(
            "https://github.com/mikmorg/tapectl/releases/download/v{0}/tapectl-{0}-x86_64-linux-musl",
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(report.static_url.as_deref(), Some(url.as_str()));
        assert!(report.static_copy.is_none() && !report.program_is_static);
        let text = fs::read_to_string(&report.cover_txt).unwrap();
        assert!(
            text.lines().any(|l| l.trim() == url),
            "the URL is one unbroken line: {text}"
        );
        let flat = flat(&text);
        assert!(
            flat.contains("SHA256SUMS file of the same release"),
            "{text}"
        );
        assert!(
            flat.contains("download the static build named below"),
            "{text}"
        );
        // The third is the pinned age release's tarball, which this kit
        // (`--without-age`) does not hold: its sha256 is a pin, known
        // without the file (item 336), unlike a release's static build.
        assert_eq!(
            text.matches("sha256  ").count(),
            3,
            "a sha256 for each file the kit holds (RESTORE.sh, item 317, and the \
             program's copy) and age's pinned tarball, none for the download: {text}"
        );
        assert_eq!(
            text.matches(&format!("sha256  {}", HEIR_AGE.tarball_sha256))
                .count(),
            1,
            "{text}"
        );
        assert!(fs::read_to_string(&report.html).unwrap().contains(&url));
    }

    /// #486: the running program is static. Its copy IS the static binary:
    /// one program file, the sheet says it is static, and no URL; a
    /// `--static-binary` given anyway is not copied.
    #[test]
    fn a_static_running_program_is_the_static_binary_and_one_file() {
        let conn = conn_with_escrow();
        let running = elf_stand_in(false, X86_64);
        let st = elf_stand_in(false, X86_64);
        for given in [None, Some(st.path())] {
            let tmp = TempDir::new().unwrap();
            let out = tmp.path().join("kit");
            let report = generate_with_programs(
                &conn,
                &home_in(&tmp),
                &out,
                running.path(),
                given,
                &this_version,
                &opens_ok,
                &KitAge::WITHOUT,
            )
            .unwrap();
            assert!(report.program_is_static);
            assert!(report.static_copy.is_none() && report.static_url.is_none());
            let name = format!("tapectl-{}", env!("CARGO_PKG_VERSION"));
            assert_eq!(
                files_in(&out),
                [
                    "COVER.txt",
                    "RESTORE.sh",
                    "catalog.db.age",
                    "escrow-kit.html",
                    name.as_str()
                ],
                "{given:?}"
            );
            let flat = flat(&fs::read_to_string(&report.cover_txt).unwrap());
            assert!(
                flat.contains(&format!(
                    "It is static: it needs no library from the machine, so it runs on any \
                     Linux on {} machines.",
                    std::env::consts::ARCH
                )),
                "{flat}"
            );
            assert!(
                !flat.contains("mikmorg/tapectl/releases/download"),
                "{flat}"
            );
            assert!(!flat.contains("try first"), "{flat}");
        }
    }

    /// `version_by_running` reads `tapectl X.Y.Z (...)`'s second word, and
    /// refuses output that names no tapectl version.
    #[test]
    fn version_by_running_reads_the_second_word() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let run = |body: &str| {
            let p = tmp.path().join(format!("v{}", body.len()));
            fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            // A script written by one thread can be busy to exec while another
            // test thread forks (ETXTBSY): try again a few times.
            let mut last = None;
            for _ in 0..20 {
                match version_by_running(&p) {
                    Err(e) if e.to_string().contains("Text file busy") => {
                        last = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    r => return r,
                }
            }
            Err(last.unwrap())
        };
        assert_eq!(
            run("echo 'tapectl 9.8.7 (v9.8.7, 2026-11-10)'").unwrap(),
            "9.8.7"
        );
        let err = run("echo 'something else'").unwrap_err().to_string();
        assert!(err.contains("did not name a tapectl version"), "{err}");
    }

    /// A candidate script for [`opens_a_catalog`]: `--version` names this
    /// release, and `init` runs `body` (with `$2` the `--home` it was given).
    fn candidate(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        fs::write(
            &p,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'tapectl {v} (v{v})'; exit 0; fi\n{body}\n",
                v = env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// `f(program)`, tried again while exec says the script is busy (ETXTBSY:
    /// another test thread forked while it was being written).
    fn retry_busy<T>(f: impl Fn() -> Result<T>) -> Result<T> {
        let mut last = None;
        for _ in 0..20 {
            match f() {
                Err(e) if e.to_string().contains("Text file busy") => {
                    last = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                r => return r,
            }
        }
        Err(last.unwrap())
    }

    /// Item 339, RV-1: a candidate whose `--version` is right but whose
    /// `init` dies of SIGILL (exit 132, as a shell reports it) is refused,
    /// naming the status and the missing instruction; one that exits 0
    /// without a catalog is refused too; one that makes `tapectl.db` in the
    /// home it was given, with HOME and the pointer away from the real ones,
    /// passes, and its throwaway home is gone after.
    #[test]
    fn a_static_candidate_must_open_a_catalog() {
        let tmp = TempDir::new().unwrap();
        let paths = home_in(&tmp);
        let ill = candidate(tmp.path(), "ill", "exit 132");
        let err = retry_busy(|| opens_a_catalog(&ill, &paths))
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not open a catalog"), "{err}");
        assert!(err.contains("132"), "names the status: {err}");
        assert!(err.contains("SIGILL"), "{err}");
        assert!(err.contains("instruction this CPU lacks"), "{err}");
        assert!(err.contains("need AVX"), "{err}");

        let empty = candidate(tmp.path(), "empty", "exit 0");
        let err = retry_busy(|| opens_a_catalog(&empty, &paths))
            .unwrap_err()
            .to_string();
        assert!(err.contains("left no tapectl.db"), "{err}");
        assert!(!err.contains("SIGILL"), "{err}");

        let seen = tmp.path().join("seen");
        let good = candidate(
            tmp.path(),
            "good",
            &format!(
                "[ \"$1\" = --home ] && [ \"$3 $4 $5 $6\" = 'init --operator probe --no-escrow' ] || exit 9\n\
                 echo \"$HOME $TAPECTL_HOME_POINTER\" > {seen}\n\
                 mkdir -p \"$2\" && : > \"$2/tapectl.db\"",
                seen = seen.display()
            ),
        );
        retry_busy(|| opens_a_catalog(&good, &paths)).expect("a candidate that opens a catalog");
        let env = fs::read_to_string(&seen).unwrap();
        let (home, pointer) = env.trim().split_once(' ').unwrap();
        assert_eq!(pointer, "/nonexistent");
        assert!(
            Path::new(home).starts_with(paths.home.join("tmp")),
            "HOME is the throwaway work directory: {home}"
        );
        assert!(!Path::new(home).exists(), "the probe's home is removed");
    }

    /// Item 339, RV-1: `generate` refuses such a candidate before anything
    /// is written: the probe runs after the ELF and version checks pass.
    #[test]
    fn a_static_binary_that_cannot_open_a_catalog_is_refused_before_the_kit() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let paths = home_in(&tmp);
        let st = elf_stand_in(false, X86_64);
        let ill = candidate(tmp.path(), "ill", "exit 132");
        let err = retry_busy(|| {
            generate_with_programs(
                &conn,
                &paths,
                &out,
                fake_program().path(),
                Some(st.path()),
                &this_version,
                // The stand-in ELF does not run; the script stands in for it.
                &|_: &Path| opens_a_catalog(&ill, &paths),
                &KitAge::WITHOUT,
            )
        })
        .expect_err("refused");
        let msg = err.to_string();
        assert!(msg.contains("does not open a catalog"), "{msg}");
        assert!(msg.contains("SIGILL"), "{msg}");
        assert!(!out.exists(), "nothing written");
    }

    /// The copy is the RUNNING program: `generate` takes no program argument.
    /// (The one test that copies a test binary; every other test names a small
    /// file to `generate_with_program`.)
    #[test]
    fn generate_copies_the_running_program() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let report = generate(&conn, &home_in(&tmp), &out, None, AgeSource::Without)
            .expect("kit generation");
        let exe = std::env::current_exe().unwrap();
        assert_eq!(report.tapectl_sha256, sha256_of(&exe));
        assert_eq!(report.tapectl_bytes, fs::metadata(&exe).unwrap().len());
    }

    /// A program that cannot be copied is an error that names it, and leaves
    /// no half-written file behind that a sheet could be taken to describe.
    #[test]
    fn a_program_that_cannot_be_copied_refuses_the_kit_by_name() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let missing = tmp.path().join("no-such-program");
        let err = generate_with_program(&conn, &home_in(&tmp), &out, &missing)
            .expect_err("a kit without the program it names must not be produced");
        let msg = err.to_string();
        assert!(msg.contains("could not copy the tapectl program"), "{msg}");
        assert!(msg.contains("no-such-program"), "{msg}");
        assert!(
            !out.join(format!("tapectl-{}", env!("CARGO_PKG_VERSION")))
                .exists(),
            "no partial copy"
        );
        assert!(
            !out.join("COVER.txt").exists(),
            "no cover sheet that names a program that is not there"
        );
    }

    /// A folder with a COVER.txt holds the kit it describes: an earlier kit's
    /// sheets are gone as soon as its other files may be, and a sheet that
    /// could not be written whole is not there.
    #[test]
    fn a_kit_that_stops_partway_leaves_no_sheet_an_older_one_s_included() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        fs::create_dir(&out).unwrap();
        for name in ["COVER.txt", "escrow-kit.html", "tapectl-1.9.2"] {
            fs::write(out.join(name), "an older kit's").unwrap();
        }
        let missing = tmp.path().join("no-such-program");
        generate_with_program(&conn, &home_in(&tmp), &out, &missing).unwrap_err();
        assert!(!out.join("tapectl-1.9.2").exists(), "positive control");
        assert!(!out.join("COVER.txt").exists());
        assert!(!out.join("escrow-kit.html").exists());

        // The one write that fails is the last sheet's.
        fs::create_dir(out.join(".COVER.txt.partial")).unwrap();
        let err =
            generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap_err();
        assert!(err.to_string().contains("COVER.txt"), "{err}");
        assert!(out.join("escrow-kit.html").exists(), "positive control");
        assert!(!out.join("COVER.txt").exists());

        fs::remove_dir(out.join(".COVER.txt.partial")).unwrap();
        generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap();
        assert!(files_in(&out)
            .iter()
            .all(|name| !name.ends_with(".partial")));
        assert!(out.join("COVER.txt").exists());
    }

    /// With no program to name (the other tests' facts) the sheet says nothing
    /// of one: no file name, no hash, no source line.
    #[test]
    fn a_sheet_with_no_program_says_nothing_of_one() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        assert!(!txt.contains("The program that made this kit"), "{txt}");
        assert!(!txt.contains("sha256sum tapectl-"), "{txt}");
        assert!(!txt.contains("github.com/mikmorg/tapectl"), "{txt}");
        assert!(!txt.contains("A copy of tapectl is in this kit"), "{txt}");
        assert!(!txt.contains("sha256sum RESTORE.sh"), "{txt}");
    }

    /// Renamed from `the_cover_sheet_carries_the_key_and_the_custody_rules`
    /// for issue #341: the sheet never carried "the key" — it carries the
    /// escrow PUBLIC key, which decrypts nothing, and until #341 said the
    /// opposite. It now carries the identity, a hand-fill box for the secret,
    /// and the custody rules; the old name would have pinned the false claim.
    #[test]
    fn the_cover_sheet_carries_the_identity_the_secret_box_and_the_custody_rules() {
        let f = KitFacts {
            escrow_public_key: escrow(),
            sealed_volumes: 3,
            catalog_bytes: 4096,
            warehouse_deposits: 0,
            generations: &[],
            places: &[],
            restore_sh: None,
            program: None,
            static_binary: None,
            age: None,
        };
        let txt = render_cover_text(&f);
        assert_eq!(
            printed_key(&txt).0,
            escrow(),
            "the escrow public key must be on the sheet, whole — it is how a found secret is checked"
        );
        for required in [
            "ESCROW IDENTITY",
            "public half",
            "WRITE IT HERE",
            "AGE-SECRET-KEY-PQ-1",
            "age-keygen -y escrow.key > escrow.pub",
            "sha256sum escrow.pub",
            "FINGERPRINT",
            "tamper-evident",
            "TWO copies",
            "RESTORE.sh",
            "restore raw-volume",
        ] {
            assert!(
                txt.contains(required),
                "the cover sheet must mention {required:?}"
            );
        }
    }

    /// The exact phrases issue #341 found: each told an heir that the printed
    /// `age1…` was the thing that decrypts the tapes. A blanket ban on "the
    /// key" would be wrong — the sheet legitimately says "the key to the
    /// tapes" about itself once the box is filled — so the pins are the
    /// specific false sentences, with the positive controls in the test above.
    #[test]
    fn the_cover_sheet_never_calls_the_public_key_the_key_that_decrypts() {
        let f = KitFacts {
            escrow_public_key: escrow(),
            sealed_volumes: 3,
            catalog_bytes: 4096,
            warehouse_deposits: 0,
            generations: &[],
            places: &[],
            restore_sh: None,
            program: None,
            static_binary: None,
            age: None,
        };
        let txt = render_cover_text(&f);
        for forbidden in [
            "it is the key.",
            "THE RECOVERY KEY",
            "Without the key printed below",
            "key above",
        ] {
            assert!(
                !txt.contains(forbidden),
                "the cover sheet still says {forbidden:?} about the escrow PUBLIC key (issue #341)"
            );
        }
        assert!(
            txt.contains("opens nothing by itself"),
            "the sheet must say plainly that the printed identity decrypts nothing"
        );
    }

    /// HEIR-11 (item 341): with age in the kit, the sheet puts the heir in a
    /// folder of their own, with `KIT` set to the kit's copy; a
    /// `./tapectl-<v>` there names nothing (rc 127). Each way the sheet
    /// names a kit's tapectl is then `"$KIT/<name>"`, as RESTORE.sh is. A
    /// kit without age has the heir `cd ~/kit`, where `./<name>` is right.
    /// The HTML page carries the same text.
    #[test]
    fn every_kit_program_the_sheet_names_runs_from_where_it_puts_the_heir() {
        let program = ProgramFact {
            file_name: program_file_name(),
            version: env!("CARGO_PKG_VERSION"),
            arch: std::env::consts::ARCH,
            sha256: "a".repeat(64),
            bytes: 1,
        };
        let st = ProgramFact {
            file_name: static_asset_name(),
            arch: "x86_64",
            ..program.clone()
        };
        let in_kit = AgeFact::InKit {
            version: "1.3.2".into(),
            arch: "amd64".into(),
            age: ("b".repeat(64), 1),
            age_keygen: ("c".repeat(64), 1),
        };
        let at_release = AgeFact::AtRelease {
            version: "1.3.2".into(),
            url: "https://example.invalid/age.tar.gz".into(),
            tarball_name: "age.tar.gz".into(),
            sha256: "d".repeat(64),
        };
        for statics in [
            StaticFact::InKit(st.clone()),
            StaticFact::AtRelease {
                url: static_asset_url(),
            },
            StaticFact::RunningIs,
        ] {
            for age in [&in_kit, &at_release] {
                let mut f = facts_for(&[], &[]);
                f.program = Some(program.clone());
                f.static_binary = Some(statics.clone());
                f.age = Some(age.clone());
                let txt = render_cover_text(&f);
                let html = render_cover_html(&f).unwrap();
                let mut names = vec![program.file_name.clone()];
                if matches!(statics, StaticFact::InKit(_)) {
                    names.push(st.file_name.clone());
                }
                for (what, text) in [("COVER.txt", &txt), ("escrow-kit.html", &html)] {
                    let flat = flat(text);
                    for name in &names {
                        if matches!(age, AgeFact::InKit { .. }) {
                            assert!(
                                !text.contains("./tapectl-"),
                                "{what} ({statics:?}): no ./tapectl- where the heir is not \
                                 in the kit's folder:\n{text}"
                            );
                            assert!(
                                flat.contains(&format!("\"$KIT/{name}\"")),
                                "{what} ({statics:?}) names \"$KIT/{name}\":\n{text}"
                            );
                            assert!(
                                text.find("KIT=\"$HOME/kit\"").unwrap()
                                    < text.find(&format!("\"$KIT/{name}\"")).unwrap(),
                                "{what}: KIT is set before it is used"
                            );
                        } else {
                            assert!(
                                flat.contains(&format!("./{name}")),
                                "{what} ({statics:?}) names ./{name}:\n{text}"
                            );
                            assert!(
                                text.find("cd ~/kit").unwrap()
                                    < text.find(&format!("./{name}")).unwrap(),
                                "{what}: the heir is in ~/kit before ./{name}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// PROOF-A (item 341): age 1.3.2 refuses a miscopied secret character
    /// two ways: B, I and O (what 8, 1 and 0 are miscopied as) with
    /// "invalid character data part", any other with "invalid checksum"
    /// (measured with `age-keygen -y` on a `-pq` key). The sheet names both.
    #[test]
    fn the_sheet_names_both_of_ages_refusals_of_a_miscopied_secret() {
        let flat = flat(&render_cover_text(&facts_for(&[], &[])));
        assert!(flat.contains("\"invalid checksum\""), "{flat}");
        assert!(flat.contains("\"invalid character data part\""), "{flat}");
    }

    /// The hand-fill box must hold exactly one age post-quantum secret
    /// (ADR-0012 item 336): 77 characters, of which the 19-character prefix
    /// `AGE-SECRET-KEY-PQ-1` (the Bech32 part before the data, up to its last
    /// `1`) is pre-printed, leaving 58 cells to write. Measured, not assumed:
    /// the numbers are read off a secret the generator `init` uses makes,
    /// and pinned (age-keygen 1.3.2 `-pq` makes the same 77; it refuses a
    /// one-character-altered copy with "invalid checksum" and a lowercased one
    /// as "unknown identity type": that refusal means an age older than 1.3,
    /// or a key line not typed as the paper shows it, in capitals, starting
    /// AGE-SECRET-KEY-PQ-1; HEIR-4, item 339). A box with the wrong cell count would have
    /// the writer run out of room or leave a gap, and either invites the
    /// transcription error the checksum then catches only at recovery time.
    /// The secret itself is never printed by this test.
    #[test]
    fn the_secret_box_has_exactly_one_cell_per_secret_character() {
        let secret = crate::crypto::keys::generate_keypair().secret_key;
        let prefix_len = secret.rfind('1').expect("a Bech32 separator") + 1;
        let prefix = &secret[..prefix_len];
        assert_eq!(
            prefix, "AGE-SECRET-KEY-PQ-1",
            "the prefix of a post-quantum secret"
        );
        assert_eq!(
            (secret.len(), prefix_len, secret.len() - prefix_len),
            (77, 19, 58),
            "a post-quantum secret is 77 characters: a 19-character prefix and 58 to write"
        );

        let f = KitFacts {
            escrow_public_key: escrow(),
            sealed_volumes: 0,
            catalog_bytes: 1,
            warehouse_deposits: 0,
            generations: &[],
            places: &[],
            restore_sh: None,
            program: None,
            static_binary: None,
            age: None,
        };
        let txt = render_cover_text(&f);
        let start = txt
            .find("WRITE IT HERE")
            .expect("the secret section exists");
        let end = txt[start..]
            .find("Written and checked by")
            .expect("the box is closed by the signature line")
            + start;
        let box_lines: Vec<&str> = txt[start..end]
            .lines()
            .filter(|l| l.trim_start().starts_with('|') || l.trim_start().starts_with('+'))
            .collect();
        assert!(
            box_lines.len() >= 5,
            "expected a bordered box of at least two borders and three rows, got {box_lines:?}"
        );
        let widths: std::collections::BTreeSet<usize> =
            box_lines.iter().map(|l| l.chars().count()).collect();
        assert_eq!(
            widths.len(),
            1,
            "every box line must be the same width or the border is ragged: {box_lines:#?}"
        );
        assert!(
            widths.iter().all(|w| *w <= 64),
            "the box must fit the sheet's 64 columns: {box_lines:#?}"
        );
        let cells = box_lines
            .iter()
            .map(|l| l.matches('_').count())
            .sum::<usize>();
        assert_eq!(
            cells,
            secret.len() - prefix_len,
            "the box must have one cell per secret character after the printed prefix"
        );
        assert!(
            box_lines.iter().any(|l| l.contains(prefix)),
            "the prefix must be pre-printed inside the box"
        );
        let section = &txt[start..end];
        assert!(
            !section.replace(prefix, "").contains("AGE-SECRET-KEY-1"),
            "the X25519 prefix is not the secret this kit needs"
        );
        let prose = flat(section);
        assert!(
            prose.contains("It is 77 characters long and always begins AGE-SECRET-KEY-PQ-1"),
            "{prose}"
        );
        // The note's letters are the ones Bech32's alphabet leaves out, and
        // the real secret's data part has none of them.
        assert!(
            prose.contains("the letters B, I and O and the digit 1 never occur"),
            "{prose}"
        );
        assert!(
            !secret[prefix_len..].contains(['B', 'I', 'O', '1']),
            "a post-quantum secret's data part holds B, I, O or 1 after all"
        );
    }

    /// The printed escrow public key, reassembled from the sheet: the run of
    /// lines under the identity heading that starts `    age1pq1` and holds
    /// nothing but Bech32 characters, and those lines.
    fn printed_key(txt: &str) -> (String, Vec<&str>) {
        let from = txt
            .find("THE ESCROW IDENTITY")
            .expect("the identity section");
        let lines: Vec<&str> = txt[from..]
            .lines()
            .skip_while(|l| !l.starts_with("    age1pq1"))
            .take_while(|l| {
                l.starts_with("    ")
                    && l.len() > 4
                    && l[4..]
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            })
            .collect();
        (lines.iter().map(|l| &l[4..]).collect(), lines)
    }

    /// Item 336: a post-quantum public key is 1,959 characters, which no line
    /// of the sheet holds. It is printed whole, wrapped on lines of one width
    /// (1,959 is 3 × 653, so no width that fits gives equal lines: the last
    /// is shorter), and reassembles to the key.
    #[test]
    fn the_sheet_prints_the_whole_public_key_on_lines_of_one_width() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        assert_eq!(escrow().len(), 1959, "a post-quantum public key's length");
        let (key, lines) = printed_key(&txt);
        assert_eq!(key, escrow(), "the key reassembled from the sheet");
        let (last, full) = lines.split_last().expect("at least one line");
        let widths: std::collections::BTreeSet<usize> = full.iter().map(|l| l.len()).collect();
        assert_eq!(
            widths.len(),
            1,
            "the key's lines are not one width: {lines:#?}"
        );
        let width = *widths.iter().next().unwrap();
        assert!(width <= 64, "a key line is wider than the sheet: {width}");
        assert!(
            last.len() <= width,
            "the last line is the longest: {lines:#?}"
        );
    }

    /// Every line of the sheet fits its 64 columns, the key's included.
    #[test]
    fn every_line_of_the_cover_sheet_fits_its_64_columns() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let wide: Vec<(usize, usize, String)> = txt
            .lines()
            .enumerate()
            .filter(|(_, l)| l.chars().count() > 64)
            .map(|(n, l)| (n + 1, l.chars().count(), l.chars().take(80).collect()))
            .collect();
        assert!(
            wide.is_empty(),
            "lines wider than 64 columns (line, width, text): {wide:#?}"
        );
    }

    /// Item 336: the 1,959-character key is checked by its FINGERPRINT, the
    /// sha256 of the line `age-keygen -y` writes (the key and its newline:
    /// 1,960 bytes, measured with age 1.3.2), printed as the sheet's command
    /// `sha256sum escrow.pub` prints it, in groups of four. Computed here
    /// apart from the sheet's own code.
    #[test]
    fn the_fingerprint_is_what_the_printed_check_command_prints() {
        use sha2::Digest;
        let txt = render_cover_text(&facts_for(&[], &[]));
        let want: String = sha2::Sha256::digest(format!("{}\n", escrow()).as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        // The block under THE ESCROW IDENTITY; HOW TO CHECK THE PAIR, above
        // it, names the FINGERPRINT in its prose.
        let identity = txt
            .find("THE ESCROW IDENTITY (public half")
            .expect("the identity section");
        let at = identity
            + txt[identity..]
                .find("FINGERPRINT")
                .expect("the sheet prints a fingerprint");
        let groups: Vec<&str> = txt[at..]
            .lines()
            .skip(1)
            .take_while(|l| !l.trim().is_empty())
            .flat_map(str::split_whitespace)
            .collect();
        assert!(
            groups.iter().all(|g| g.len() == 4),
            "the fingerprint is printed in groups of four: {groups:?}"
        );
        assert_eq!(groups.concat(), want, "the printed fingerprint");
        let check = txt
            .find("HOW TO CHECK THE PAIR")
            .expect("the check section");
        let check = &txt[check..];
        let keygen = check
            .find("    age-keygen -y escrow.key > escrow.pub\n")
            .expect("the check derives escrow.pub from the secret");
        let sum = check
            .find("    sha256sum escrow.pub\n")
            .expect("the check hashes escrow.pub");
        assert!(keygen < sum, "the key is derived before it is hashed");
        assert!(
            flat(check).contains("age 1.3 or newer"),
            "the check names the age that reads a post-quantum secret"
        );
    }

    /// Item 336: nobody retypes 1,959 characters. The sheet no longer offers
    /// the key's checksum as help for typing it, and a rebuilt machine derives
    /// it from the secret.
    #[test]
    fn the_sheet_never_asks_anyone_to_type_the_public_key() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let prose = flat(&txt);
        for forbidden in [
            "case-insensitive",
            "a mistyped character is rejected",
            "typed whole",
        ] {
            assert!(
                !prose.contains(forbidden),
                "the sheet still says {forbidden:?}"
            );
        }
        assert!(
            prose.contains("Nobody is expected to type it"),
            "the sheet says the key is not for typing"
        );
        // The one place a key is given to tapectl takes the derived file.
        assert_eq!(
            txt.matches(escrow()).count() + txt.matches(&escrow()[..64]).count(),
            0,
            "the key appears unwrapped somewhere (a command line?)"
        );
    }

    /// `docs/operator-guide.md` records an obligation on this kit: an heir
    /// meeting a cloud copy "with no context at all" must be told the two
    /// things that are not obvious about it — that it is deleted when the
    /// bills stop, and that retrieval is slow and costs money.
    #[test]
    fn the_cover_sheet_warns_about_cloud_copies_when_deposits_exist() {
        let f = KitFacts {
            escrow_public_key: escrow(),
            sealed_volumes: 2,
            catalog_bytes: 4096,
            warehouse_deposits: 2,
            generations: &[],
            places: &[],
            restore_sh: None,
            program: None,
            static_binary: None,
            age: None,
        };
        let txt = render_cover_text(&f);
        assert!(
            txt.contains("IF NOBODY PAYS"),
            "an heir must be told the cloud copy dies when billing stops"
        );
        assert!(
            txt.contains("NOT INSTANT"),
            "an heir must be told cold-storage retrieval is slow"
        );
    }

    /// ...and says nothing at all when there are none. A tape-only archive
    /// does not need a paragraph about cloud billing on a one-page emergency
    /// sheet, where every unnecessary line costs attention.
    #[test]
    fn the_cover_sheet_is_silent_about_cloud_copies_when_there_are_none() {
        let f = KitFacts {
            escrow_public_key: escrow(),
            sealed_volumes: 2,
            catalog_bytes: 4096,
            warehouse_deposits: 0,
            generations: &[],
            places: &[],
            restore_sh: None,
            program: None,
            static_binary: None,
            age: None,
        };
        let txt = render_cover_text(&f);
        assert!(
            !txt.contains("CLOUD"),
            "a tape-only archive must not get a cloud section"
        );
    }

    /// Issue #351: the CUSTODY section told the kit's keeper that a kit made
    /// before newer tapes were written "still opens the older ones and
    /// silently misses the new". False — the escrow identity is a recipient
    /// of every write (ADR-0005), so the secret in the box opens every tape
    /// ever written. What falls behind is only `catalog.db.age`, which the
    /// GENERATED section of the same sheet already said ("Only the catalog
    /// does"). The printed sheet contradicted itself on the one page an heir
    /// relies on; this pins CUSTODY to the truth and to GENERATED.
    #[test]
    fn the_custody_section_says_the_secret_opens_every_tape_and_only_the_catalog_goes_stale() {
        let f = KitFacts {
            escrow_public_key: escrow(),
            sealed_volumes: 3,
            catalog_bytes: 4096,
            warehouse_deposits: 0,
            generations: &[],
            places: &[],
            restore_sh: None,
            program: None,
            static_binary: None,
            age: None,
        };
        let txt = render_cover_text(&f);
        let start = txt
            .find("CUSTODY -- FOR WHOEVER MAINTAINS THIS")
            .expect("the sheet must have a CUSTODY section");
        let end = txt[start..]
            .find("\nGENERATED\n")
            .map(|i| start + i)
            .expect("CUSTODY must be followed by GENERATED");
        let custody_raw = &txt[start..end];
        // The sheet is wrapped at 64 columns; compare prose, not line breaks.
        let custody = custody_raw.split_whitespace().collect::<Vec<_>>().join(" ");

        for required in [
            "opens EVERY tape ever written",
            "catalog.db.age",
            "catalog rebuild --from-volume",
            "generate a fresh kit",
            "tapectl audit",
        ] {
            assert!(
                custody.contains(required),
                "CUSTODY must say {required:?} (issue #351); it says: {custody}"
            );
        }
        for forbidden in ["silently misses", "opens the older ones", "misses the new"] {
            assert!(
                !txt.contains(forbidden),
                "the sheet still says {forbidden:?} — the escrow secret opens every tape; \
                 only the catalog goes stale (issue #351)"
            );
        }
        // Consistent with GENERATED, which must keep saying the same thing.
        assert!(
            txt[end..].contains("Only the catalog does."),
            "GENERATED must still say only the catalog goes stale"
        );
        // The sheet's own width: every CUSTODY line fits the 64-column rule.
        for line in custody_raw.lines() {
            assert!(
                line.chars().count() <= 64,
                "CUSTODY line wider than the sheet's 64 columns: {line:?}"
            );
        }
    }

    /// The sheet's one prose line for a collapsed-whitespace comparison: it
    /// is wrapped at 64 columns, so a phrase can span a line break.
    fn flat(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn facts_for<'a>(generations: &'a [GenerationFact], places: &'a [PlaceFact]) -> KitFacts<'a> {
        KitFacts {
            escrow_public_key: escrow(),
            sealed_volumes: 2,
            catalog_bytes: 4096,
            warehouse_deposits: 0,
            generations,
            places,
            restore_sh: None,
            program: None,
            static_binary: None,
            age: None,
        }
    }

    /// Issue #448 item 1: the only RESTORE.sh example on the sheet used to
    /// restore with no `--all`. RESTORE.sh stops at the first envelope the key
    /// opens, so on a tape with several tenants an heir following the sheet
    /// could stop with one tenant's one unit. The example lists first, then
    /// restores everything, and the sheet says why.
    #[test]
    fn the_example_lists_first_then_restores_everything_with_all() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let list = txt
            .find("./RESTORE.sh --list --key escrow.key")
            .expect("the example lists the tape first");
        let all = txt
            .find("./RESTORE.sh --restore \\\n        --key escrow.key --all --to ./out")
            .expect("the example restores everything with --all");
        assert!(list < all, "--list comes before the restore");
        assert!(
            !txt.contains("--key escrow.key --to ./out\n"),
            "the bare restore example (no --all) is the defect"
        );
        let prose = flat(&txt);
        for required in [
            "One key can open only PART of a tape",
            "a tenant's key opens that tenant's envelope alone",
            "--all with the escrow key is the way to get everything",
        ] {
            assert!(prose.contains(required), "missing {required:?}");
        }
    }

    /// UX-7 (item 339): the secret on the screen is grouped as the box
    /// groups it: the prefix and the first row on one line, the next rows
    /// under it, the same cells per row as the box draws, each cell one
    /// character at the column its `_` is in. Nothing is lost or added.
    #[test]
    fn the_secret_on_the_screen_is_grouped_as_the_box_is() {
        let secret = crate::crypto::keys::generate_keypair().secret_key;
        let rows = secret_rows(&secret);
        assert_eq!(rows.len(), 3, "{rows:#?}");
        let joined: String = rows.concat().chars().filter(|c| *c != ' ').collect();
        assert_eq!(joined, secret);
        let txt = render_cover_text(&facts_for(&[], &[]));
        let boxed: Vec<&str> = txt.lines().filter(|l| l.contains("_ _")).collect();
        assert_eq!(boxed.len(), 3, "{boxed:#?}");
        for (row, (line, n)) in boxed.iter().zip(SECRET_BOX_ROWS).enumerate() {
            assert_eq!(line.matches('_').count(), n, "row {row}");
            // The box line is `|  ` then the row: the cells sit where the
            // screen's characters sit.
            let cells = line.trim_start_matches('|').trim_end_matches('|');
            let cells = &cells[2..];
            let screen = &rows[row];
            for (i, c) in cells.char_indices() {
                if c == '_' {
                    let s = screen.as_bytes()[i] as char;
                    assert!(s.is_ascii_alphanumeric(), "row {row} col {i}: {s:?}");
                }
            }
        }
        assert!(rows[0].starts_with("AGE-SECRET-KEY-PQ-1 "));
        assert_eq!(secret_rows("AGE-SECRET-KEY-1ABC"), ["AGE-SECRET-KEY-1ABC"]);
    }

    /// UX-6 (item 339): every RESTORE.sh command line on the sheet names
    /// the drive, as RESTORE.sh reads it (TAPE_DEVICE, /dev/nst0 when it is
    /// not set), and one sentence says what TAPE_DEVICE is and that
    /// /dev/nst0 is only the example. With age in the kit and without.
    #[test]
    fn every_restore_sh_line_on_the_sheet_names_tape_device() {
        let in_kit = AgeFact::InKit {
            version: "1.3.2".into(),
            arch: "x86_64".into(),
            age: (HEIR_AGE.age_sha256.into(), HEIR_AGE.age_bytes),
            age_keygen: (HEIR_AGE.keygen_sha256.into(), HEIR_AGE.keygen_bytes),
        };
        assert!(
            crate::volume::heir::RESTORE_SH.contains("DEVICE=\"${TAPE_DEVICE:-/dev/nst0}\""),
            "the variable the sheet names is the script's"
        );
        for age in [None, Some(in_kit)] {
            let mut f = facts_for(&[], &[]);
            f.age = age;
            let txt = render_cover_text(&f);
            let runs: Vec<&str> = txt
                .lines()
                .filter(|l| l.contains("RESTORE.sh --") || l.contains("RESTORE.sh\" --"))
                .collect();
            assert!(runs.len() >= 3, "{runs:#?}");
            for l in &runs {
                assert!(
                    l.trim_start().starts_with("TAPE_DEVICE=/dev/nst0 "),
                    "{l:?}"
                );
            }
            let flat = flat(&txt);
            assert!(
                flat.contains("TAPE_DEVICE names the tape drive RESTORE.sh reads")
                    && flat.contains("/dev/nst0 is only the example"),
                "{txt}"
            );
        }
    }

    /// #596 6-7: the sheet stated Layout 2's choice of unit, a folder per unit
    /// even for one unit, a repair line naming a list that is not there for a
    /// one-unit tape, and a tool the script never runs. Layout 3's
    /// RESTORE.sh (`choose_units`, `restore_all`) refuses several units
    /// without --all or --unit, restores one unit into --to itself and
    /// several into --to/NAME, and runs no `truncate`.
    #[test]
    fn the_sheet_states_what_restore_sh_does_with_units_and_tools() {
        let prose = flat(&render_cover_text(&facts_for(&[], &[])));
        assert!(
            !prose.contains("uses the first envelope the key opens"),
            "Layout 2's choice of unit"
        );
        assert!(
            !prose.contains("nothing is said of the rest of the tape"),
            "Layout 2's silence"
        );
        for required in [
            "refuses and lists the units",
            "tape that holds one unit is restored into ./out itself",
        ] {
            assert!(prose.contains(required), "missing {required:?}");
        }
        assert!(
            !prose.contains("each into its own folder under ./out"),
            "true only of a tape of several units"
        );
        assert!(
            !prose.contains("truncate"),
            "RESTORE.sh never runs truncate"
        );
        assert!(prose.contains("dd, head, tail, tar, sha256sum"));
    }

    /// Layout 3's restore, as the sheet tells it (T4.14): a slice that fails a
    /// check or is not on the tape is left out and listed, nothing is zero
    /// filled, the one repair is `--paths-from` from another copy, and the
    /// per-file check decides. None of dar's words, nor a spelling the script
    /// no longer has, remains.
    #[test]
    fn the_cover_sheet_tells_layout_3s_damage_handling() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let prose = flat(&txt);
        for required in [
            "IF RESTORE.sh LISTS FILES IT LEFT OUT",
            "Nothing is filled in with zeros",
            ".tapectl-damaged-files.txt",
            "asks for that cartridge at a prompt",
            "type done if you do not have it, or quit to stop",
            "another copy of the same unit",
            "That check decides what was restored, not tar's exit status",
            "A tape of Layout 2",
            "IF YOU HAVE tapectl: THE SAME RECOVERY WITHOUT THE SCRIPT",
        ] {
            assert!(prose.contains(required), "missing {required:?}");
        }
        assert!(
            txt.contains(
                "./RESTORE.sh --restore \\\n        \
                 --paths-from ./out/UNIT/.tapectl-damaged-files.txt \\\n        \
                 --key escrow.key --to ./out/UNIT"
            ),
            "the repair is the one RESTORE.sh has"
        );
        for command in [
            "tapectl catalog rebuild --from-volume --device /dev/nst0 \\\n        --key escrow.key",
            "tapectl restore volume --device /dev/nst0 --to ./out \\\n        --key escrow.key",
        ] {
            assert!(txt.contains(command), "missing {command:?}");
        }
        for gone in [
            "--slices-from",
            "--swap-tapes",
            "--fill-from",
            "--stream-tapes",
            "--scratch",
            "--spool",
            "Bad CRC",
        ] {
            assert!(!prose.contains(gone), "{gone:?} is not in Layout 3's sheet");
        }
        assert!(
            !prose
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w.eq_ignore_ascii_case("dar")),
            "dar is not in Layout 3's sheet"
        );
    }

    /// ADR-0012 item 365 (kit residuals of review 15): step 4 names the
    /// non-rewinding `-nst` device and the tape group's remedy as RESTORE.sh
    /// words it, and the sheet runs a tape's own RESTORE.sh (File 2) first,
    /// the kit's when that one does not read (ADR-0017).
    #[test]
    fn the_cover_sheet_names_the_nst_device_the_tape_group_and_the_scripts_order() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let prose = flat(&txt);
        for required in [
            "Use the non-rewinding device of the same drive: /dev/nst0, not /dev/st0",
            "the entry whose name ends -nst",
            "Add yourself to that group, then log out and in again: sudo usermod -aG tape $USER",
            "Or run RESTORE.sh under sudo, giving your PATH (sudo replaces it) and the device \
             after it: sudo env PATH=\"$PATH\" TAPE_DEVICE=/dev/nst0",
            "Run each tape's own RESTORE.sh first: File 2 of that tape, which reads that tape \
             and every older Layout 3 tape",
            "The kit's RESTORE.sh is for a tape whose own does not read",
        ] {
            assert!(prose.contains(required), "missing {required:?}\n{prose}");
        }
        let own = txt.find("Run each tape's own RESTORE.sh first").unwrap();
        let kit = txt.find("The kit's RESTORE.sh is for a tape").unwrap();
        assert!(own < kit, "the tape's own first");
    }

    /// r24-delta cartridge-cli-2 and -3 (review 15, ADR-0017): step 4's sudo
    /// line uses no `$KIT`, which the sheet sets only later, whatever the kit
    /// holds; and the sheet's commands follow its order: the tape's own
    /// RESTORE.sh is copied off (File 1's four lines) and run first, the
    /// kit's after it as the fallback, for a restore and for the repair.
    #[test]
    fn the_sheets_commands_run_the_tapes_own_restore_sh_first_and_step_4_needs_no_kit() {
        let in_kit = AgeFact::InKit {
            version: "1.3.2".into(),
            arch: "amd64".into(),
            age: ("b".repeat(64), 1),
            age_keygen: ("c".repeat(64), 1),
        };
        let at_release = AgeFact::AtRelease {
            version: "1.3.2".into(),
            url: "https://example.invalid/age.tar.gz".into(),
            tarball_name: "age.tar.gz".into(),
            sha256: "d".repeat(64),
        };
        for age in [None, Some(in_kit), Some(at_release)] {
            let mut f = facts_for(&[], &[]);
            let what = format!("{age:?}");
            f.age = age;
            let txt = render_cover_text(&f);
            let secret = txt.find("THE ESCROW SECRET -- WRITE IT HERE").unwrap();
            let step4 = &txt[txt.find("\n4. Reading File 0").unwrap()..secret];
            assert!(
                !step4.contains("$KIT"),
                "{what}: step 4 uses $KIT:\n{step4}"
            );
            assert!(
                step4.contains("sudo env PATH=\"$PATH\" TAPE_DEVICE=/dev/nst0 \\\n           bash /path/to/RESTORE.sh ..."),
                "{what}:\n{step4}"
            );
            let restoring = txt.find("RESTORING THE TAPES").unwrap();
            let read = txt[restoring..]
                .find(
                    "    mt -f /dev/nst0 setblk 524288\n\
                     \x20   mt -f /dev/nst0 rewind && mt -f /dev/nst0 fsf 2\n\
                     \x20   dd if=/dev/nst0 bs=512k | tr -d '\\0' > tape-RESTORE.sh\n\
                     \x20   chmod +x tape-RESTORE.sh\n",
                )
                .map(|n| restoring + n)
                .unwrap_or_else(|| panic!("{what}: File 2 is not copied off:\n{txt}"));
            let own = txt
                .find("TAPE_DEVICE=/dev/nst0 ./tape-RESTORE.sh --restore \\\n        --key escrow.key --all --to ./out")
                .unwrap_or_else(|| panic!("{what}:\n{txt}"));
            let kit_cmd = if matches!(f.age, Some(AgeFact::InKit { .. })) {
                "\"$KIT/RESTORE.sh\" --restore"
            } else {
                " ./RESTORE.sh --restore"
            };
            let kit = restoring
                + txt[restoring..]
                    .find(kit_cmd)
                    .unwrap_or_else(|| panic!("{what}:\n{txt}"));
            assert!(
                read < own && own < kit,
                "{what}: the tape's own first:\n{txt}"
            );
            let own_repair = txt
                .find("./tape-RESTORE.sh --restore \\\n        --paths-from")
                .unwrap_or_else(|| panic!("{what}:\n{txt}"));
            let kit_repair = txt
                .find(&format!("{kit_cmd} \\\n        --paths-from"))
                .unwrap_or_else(|| panic!("{what}:\n{txt}"));
            assert!(own_repair < kit_repair, "{what}: the repair too:\n{txt}");
        }
    }

    /// #524: step 4 gives File 0's two commands (the block size, then `dd`
    /// at 512 KiB); the tapectl step starts with `init --operator NAME
    /// --escrow-public-key ...` with this archive's identity, says what a
    /// plain `init` would mint, and no longer says any command works "with
    /// no database at all". Item 336: the identity is the file `age-keygen
    /// -y` derives from the secret, never the 1,959-character key typed in.
    #[test]
    fn the_cover_sheet_reads_file_0_and_starts_tapectl_with_the_identity() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let prose = flat(&txt);
        assert!(txt.contains("mt -f /dev/nst0 setblk 524288"), "{txt}");
        assert!(txt.contains("dd if=/dev/nst0 bs=512k"), "{txt}");
        assert!(prose.contains("Cannot allocate memory"));
        assert!(!prose.contains("no database at all"), "the false claim");
        let init = txt
            .find(
                "tapectl init --operator ANY_NAME \\\n           --escrow-public-key escrow.pub\n",
            )
            .expect("the first tapectl command is init with the identity, from escrow.pub");
        let raw = txt.find("restore raw-volume").unwrap();
        assert!(init < raw, "init comes before every other tapectl command");
        let step5 = txt
            .find("1. Give tapectl a home of its own FIRST")
            .expect("the tapectl section's step 1");
        let derive = txt[step5..]
            .find("age-keygen -y escrow.key > escrow.pub\n")
            .expect("the tapectl section's step 1 derives escrow.pub from the secret")
            + step5;
        assert!(derive < init, "escrow.pub is made before init reads it");
        for required in [
            "a plain `tapectl init` would make a NEW escrow identity that no tape knows",
            "never run it here without --escrow-public-key",
        ] {
            assert!(prose.contains(required), "missing {required:?}");
        }
    }

    /// Review 15 #19 (UX4-2): the preconditions come first. WHAT TO DO
    /// FIRST follows WHAT THIS IS, before the secret box, the copy of the
    /// kit and any command that reads a tape; the printed identity is near
    /// the end, under the restore commands and the file list; the tapectl
    /// home is the tapectl section's step 1, so nothing points forward to
    /// a "step 5".
    #[test]
    fn the_cover_sheet_puts_what_to_do_first_before_any_command() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let at = |heading: &str| {
            txt.find(&format!("{heading}\n---"))
                .unwrap_or_else(|| panic!("no section {heading:?}:\n{txt}"))
        };
        let order = [
            "WHAT THIS IS",
            "WHAT TO DO FIRST",
            "THE ESCROW SECRET -- WRITE IT HERE",
            "HOW TO CHECK THE PAIR",
            "RESTORING THE TAPES",
            "IF RESTORE.sh LISTS FILES IT LEFT OUT",
            "IF YOU HAVE tapectl: THE SAME RECOVERY WITHOUT THE SCRIPT",
            "WHAT ELSE IS IN THIS ENVELOPE",
            "THE ESCROW IDENTITY (public half -- says WHICH secret is needed)",
            "CUSTODY -- FOR WHOEVER MAINTAINS THIS",
        ];
        for pair in order.windows(2) {
            assert!(
                at(pair[0]) < at(pair[1]),
                "{:?} comes before {:?}",
                pair[0],
                pair[1]
            );
        }
        let first = at("WHAT TO DO FIRST");
        for command in ["RESTORE.sh --", "tapectl ", "age-keygen -y"] {
            let used = txt.find(command).unwrap();
            assert!(first < used, "WHAT TO DO FIRST precedes {command:?}");
        }
        let prose = flat(&txt);
        assert!(!prose.contains("step 5"), "no pointer to a step 5: {prose}");
        assert!(
            !prose.contains("5. If you do have tapectl"),
            "the tapectl home moved out of WHAT TO DO FIRST"
        );
    }

    /// Review 15 #19 (UX4-6): the sheet that holds the escrow secret warns,
    /// where it names a data-recovery firm, not to give the firm the sheet,
    /// and says what to ask the firm for instead, as File 1 does.
    #[test]
    fn the_cover_sheet_warns_not_to_give_a_firm_the_sheet() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let prose = flat(&txt);
        let firm = prose.find("a data-recovery firm does").expect("the firm");
        let warning = prose
            .find("Do NOT give a firm this sheet, or this envelope")
            .expect("the warning");
        assert!(firm < warning, "{prose}");
        for required in [
            "opens every tape for every person whose files are on them",
            "Ask the firm for a raw copy of each tape file and decrypt the copies yourself",
        ] {
            assert!(prose.contains(required), "missing {required:?}");
        }
    }

    /// Review 15 #19 (UX4-8): the example home is one an heir without root
    /// can make, and the raw copy is RESTORE.sh alone, with the size of a
    /// copy of every file said beside it.
    #[test]
    fn the_cover_sheets_home_needs_no_root_and_its_raw_copy_is_one_file() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        assert!(
            txt.contains("       export TAPECTL_HOME=\"$HOME/tapectl-recovery\"\n"),
            "{txt}"
        );
        assert!(!txt.contains("/recovery/home"), "{txt}");
        assert!(
            txt.contains(
                "       tapectl restore raw-volume --device /dev/nst0 \\\n           \
                 --to ./out --only restore_sh\n"
            ),
            "{txt}"
        );
        assert!(
            flat(&txt).contains(
                "Without --only it copies every file on the tape: on a full cartridge that \
                 is terabytes"
            ),
            "{txt}"
        );
    }

    /// Review 15 #19 (UX4-9): a kit made `--without-age` has the heir unpack
    /// the release in ~/kit and put its `age` folder first on PATH, checked
    /// with `command -v`, before the pair check runs `age-keygen`.
    #[test]
    fn a_kit_without_age_puts_the_downloaded_age_on_path_before_the_check() {
        let mut f = facts_for(&[], &[]);
        f.age = Some(AgeFact::AtRelease {
            version: "1.3.2".into(),
            url: HEIR_AGE.tarball_url.into(),
            tarball_name: heir_age::tarball_name(&HEIR_AGE),
            sha256: HEIR_AGE.tarball_sha256.into(),
        });
        let txt = render_cover_text(&f);
        let check = txt.find("HOW TO CHECK THE PAIR\n---").unwrap();
        let check = &txt[check..];
        let unpack = check
            .find(&format!(
                "    tar -xzf {}\n",
                heir_age::tarball_name(&HEIR_AGE)
            ))
            .expect("the unpack");
        let path = check
            .find("    export PATH=\"$HOME/kit/age:$PATH\"\n")
            .expect("the PATH line");
        let which = check
            .find("    command -v age-keygen\n")
            .expect("the check of which age-keygen runs");
        let keygen = check
            .find("    age-keygen -y escrow.key > escrow.pub\n")
            .unwrap();
        assert!(unpack < path && path < which && which < keygen, "{check}");
        assert!(flat(check).contains("/age/age-keygen"), "{check}");
        // Review 15 delta w1-setup-4: the secret is typed in a folder of the
        // heir's own, as the InKit text says, never in ~/kit beside the kit.
        let own = check
            .find("Then go to a\nfolder of your own on this machine's disk, NOT the kit's folder")
            .expect("the heir leaves ~/kit before typing the secret");
        assert!(which < own && own < keygen, "{check}");
        for line in check[..keygen].lines() {
            assert!(line.chars().count() <= 64, "wider than the sheet: {line:?}");
        }
    }

    /// Layout 3's disk space: the units' size and a work directory inside
    /// `--to` for about two slices, `--work DIR` for another disk; no
    /// `--scratch`, no dar.
    #[test]
    fn the_disk_space_paragraph_is_layout_3s() {
        let prose = flat(&render_cover_text(&facts_for(&[], &[])));
        for required in [
            "about the size of the units restored",
            "room for about two slices more in a work directory",
            "--work DIR puts it on another disk",
            "decompresses it if the unit was compressed",
        ] {
            assert!(prose.contains(required), "missing {required:?}: {prose}");
        }
    }

    /// #388 (ADR-0012 item 164, build plan F10): a tapectl killed while the
    /// drive's Logical Block Protection page was armed leaves it armed, and
    /// until tapectl runs again every plain read of that drive fails with an
    /// I/O error. The heir's sheet says what clears it without tapectl: a
    /// power cycle. File 1 stays as it is (a re-pin item 164 excludes).
    #[test]
    fn the_cover_sheet_says_a_power_cycle_clears_a_drive_whose_reads_all_fail() {
        let txt = render_cover_text(&facts_for(&[], &[]));
        let prose = flat(&txt);
        for required in [
            "If every read of a tape fails with an I/O error",
            "tapectl crashed or was killed on that machine just before",
            "switch the tape drive off and on, then try again",
            "Nothing on the tape is harmed",
        ] {
            assert!(prose.contains(required), "missing {required:?}");
        }
        let start = txt.find("If every read of a tape fails").unwrap();
        let end = start + txt[start..].find("4. Reading File 0").unwrap();
        let step3 = txt.find("3. Every cartridge is SELF-DESCRIBING").unwrap();
        assert!(step3 < start, "the line belongs with step 3, before step 4");
        for line in txt[start..end].lines() {
            assert!(
                line.chars().count() <= 64,
                "wider than the sheet's 64 columns: {line:?}"
            );
        }
    }

    /// Issue #448 item 4: one tool list, from RESTORE.sh's own prerequisite
    /// table. The test READS the table out of the script (File 2, one file in
    /// the tree), so a tool added to it and not to the sheet fails here.
    #[test]
    fn the_tool_list_covers_every_tool_restore_sh_checks_for() {
        // Each RESTORE.sh mode checks its own tools; the set `--restore`
        // checks is the one list this sheet must cover.
        let script = crate::volume::heir::RESTORE_SH;
        let line = script
            .lines()
            .find(|l| l.starts_with("TOOLS_RESTORE=("))
            .expect("RESTORE.sh has a --restore prerequisite set");
        let tools: Vec<&str> = line
            .trim_start_matches("TOOLS_RESTORE=(")
            .split(')')
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        assert!(
            tools.contains(&"age") && tools.contains(&"tar") && tools.contains(&"sha256sum"),
            "parsed the wrong line: {line:?}"
        );
        for tool in &tools {
            assert!(
                crate::volume::layout::restore_sh_tools().contains(tool),
                "the script checks for {tool:?}, which the tool table behind File 1 does not name"
            );
        }
        let txt = render_cover_text(&facts_for(&[], &[]));
        for tool in &tools {
            assert!(
                txt.contains(tool),
                "the cover sheet's tool list lacks {tool:?}, which RESTORE.sh requires"
            );
        }
        let prose = flat(&txt);
        for required in [
            "mt package mt-st",
            "age-encryption.org, version 1.3 or newer.",
            "encrypted to post-quantum keys, which an older age cannot read.",
            "only for a unit that was stored compressed",
            "packages gzip, xz-utils and zstd",
            "Any tar reads the tape",
        ] {
            assert!(prose.contains(required), "missing {required:?}");
        }
        assert!(
            !prose.contains("(tar, age, dar)") && !prose.contains("mkfifo"),
            "the old tool lists were the drift"
        );
    }

    /// Issue #448 item 2: "a matching generation" was wrong in the direction
    /// that matters. An LTO-6 cartridge reads in an LTO-6 or LTO-7 drive and
    /// in nothing newer; the sheet renders `Generation::can_read` for each
    /// generation among the sealed volumes, and names the interface.
    #[test]
    fn an_lto6_volume_names_lto6_and_lto7_drives_and_the_interface() {
        let conn = conn_with_escrow();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES ('L6-0001', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed'),
                    ('L6-0002', 'lto', 'lto0', 'LTO6', 2500000000000, 'sealed'),
                    ('L6-GONE', 'lto', 'lto0', 'LTO-8', 12000000000000, 'retired')",
            [],
        )
        .unwrap();
        let tmp = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        generate_with_program(&conn, &home_in(&home), tmp.path(), fake_program().path()).unwrap();
        let prose = flat(&fs::read_to_string(tmp.path().join("COVER.txt")).unwrap());

        assert!(
            prose.contains("LTO-6 (2 volume(s)): an LTO-6 or LTO-7 drive"),
            "an LTO-6 cartridge reads in an LTO-6 or LTO-7 drive; two spellings are one \
             group: {prose}"
        );
        assert!(
            !prose.contains("LTO-8 ("),
            "a retired volume's generation is not the kit's business: {prose}"
        );
        assert!(!prose.contains("matching generation"));
        for required in [
            "SAS",
            "host adapter (HBA)",
            "A NEWER drive often cannot read an OLDER cartridge",
        ] {
            assert!(prose.contains(required), "missing {required:?}");
        }
    }

    /// The read-compatibility the sheet prints is `Generation::can_read`'s,
    /// listed in release order, and an LTO-8 drive is named only for the
    /// media it reads.
    #[test]
    fn drives_that_read_follow_the_compatibility_table() {
        use Generation::*;
        assert_eq!(drives_that_read(Lto6), [Lto6, Lto7]);
        assert_eq!(drives_that_read(Lto5), [Lto5, Lto6, Lto7]);
        assert_eq!(drives_that_read(Lto7), [Lto7, Lto8]);
        assert_eq!(drives_that_read(Lto7M8), [Lto8]);
        assert_eq!(drives_that_read(Lto8), [Lto8, Lto9]);
        assert_eq!(drives_that_read(Lto10), [Lto10]);
        assert_eq!(drive_phrase(&[Lto6, Lto7]), "an LTO-6 or LTO-7 drive");
        assert_eq!(
            drive_phrase(&[Lto5, Lto6, Lto7]),
            "an LTO-5, LTO-6 or LTO-7 drive"
        );
        assert_eq!(drive_phrase(&[Lto8]), "an LTO-8 drive");
    }

    /// `DRIVE_GENERATIONS` lists every drive generation: a new `Generation`
    /// variant makes this `match` fail to compile, which is the prompt to
    /// decide whether it is a drive and extend the list.
    #[test]
    fn a_new_generation_must_be_considered_here() {
        for g in [
            Generation::Lto1,
            Generation::Lto2,
            Generation::Lto3,
            Generation::Lto4,
            Generation::Lto5,
            Generation::Lto6,
            Generation::Lto7,
            Generation::Lto7M8,
            Generation::Lto8,
            Generation::Lto9,
            Generation::Lto10,
        ] {
            let is_a_drive = match g {
                Generation::Lto1
                | Generation::Lto2
                | Generation::Lto3
                | Generation::Lto4
                | Generation::Lto5
                | Generation::Lto6
                | Generation::Lto7
                | Generation::Lto8
                | Generation::Lto9
                | Generation::Lto10 => true,
                Generation::Lto7M8 => false,
            };
            assert_eq!(DRIVE_GENERATIONS.contains(&g), is_a_drive, "{g}");
        }
        let mut orders: Vec<usize> = DRIVE_GENERATIONS
            .iter()
            .copied()
            .chain([Generation::Lto7M8])
            .map(release_order)
            .collect();
        orders.sort_unstable();
        orders.dedup();
        assert_eq!(orders.len(), 11, "release_order is one-to-one");
    }

    /// With no sealed cartridge (or one whose generation this sheet cannot
    /// read) the sheet says to look the generation up, never nothing.
    #[test]
    fn the_generation_line_falls_back_to_the_makers_table() {
        let prose = flat(&render_cover_text(&facts_for(&[], &[])));
        assert!(prose.contains("look up which drives read it in the maker's compatibility table"));
        let odd = [GenerationFact {
            generation: None,
            stored: "DLT-IV".into(),
            volumes: 1,
        }];
        let prose = flat(&render_cover_text(&facts_for(&odd, &[])));
        assert!(prose.contains("DLT-IV (1 volume(s)): not a generation this sheet knows"));
    }

    /// Issue #448 item 5: "Tapes are at:" is a hand-fill box beside the
    /// secret box, with the places the catalog knows printed above it as a
    /// starting point; the box is as ragged-proof as the secret's.
    #[test]
    fn the_sheet_has_a_tapes_are_at_box_and_lists_the_places_the_catalog_knows() {
        let places = [
            PlaceFact {
                place: Some("home-rack".into()),
                volumes: vec![
                    ("L6-0001".into(), Some("BC0001L6".into())),
                    ("L6-0002".into(), None),
                ],
            },
            PlaceFact {
                place: None,
                volumes: vec![("L6-0003".into(), Some("BC0003L6".into()))],
            },
        ];
        let txt = render_cover_text(&facts_for(&[], &places));
        assert!(txt.contains("WHERE THE TAPES ARE -- FILL THIS IN"));
        assert!(
            txt.contains("home-rack: L6-0001 (BC0001L6), L6-0002"),
            "{txt}"
        );
        assert!(
            txt.contains("(no place recorded): L6-0003 (BC0003L6)"),
            "{txt}"
        );
        let start = txt.find("WHERE THE TAPES ARE").unwrap();
        let end = start + txt[start..].find("Written by:").unwrap();
        let section = &txt[start..end];
        assert!(section.contains("Tapes are at:"));
        let box_lines: Vec<&str> = section
            .lines()
            .filter(|l| l.trim_start().starts_with('|') || l.trim_start().starts_with('+'))
            .collect();
        assert!(box_lines.len() >= 5, "{box_lines:?}");
        let widths: std::collections::BTreeSet<usize> =
            box_lines.iter().map(|l| l.chars().count()).collect();
        assert_eq!(widths.len(), 1, "ragged box: {box_lines:#?}");
        assert!(
            box_lines.iter().any(|l| l.contains("____")),
            "the box has lines to write on"
        );
        // The secret's box is untouched by the second one.
        let secret_at = txt.find("WRITE IT HERE").unwrap();
        let tapes_heading = txt.find("WHERE THE TAPES ARE -- FILL THIS IN").unwrap();
        assert!(
            secret_at < tapes_heading,
            "the secret box comes first, the tapes box beside it"
        );
        assert_eq!(txt.matches("WRITE IT HERE").count(), 1);
    }

    /// The places come from the catalog: sealed volumes, grouped by their
    /// place, the cartridge's barcode beside the label, and a volume no
    /// longer sealed is not listed.
    #[test]
    fn generate_prints_the_places_from_the_catalog() {
        let conn = conn_with_escrow();
        conn.execute_batch(
            "INSERT INTO locations (name) VALUES ('home-rack'), ('offsite');
             INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
                 VALUES ('BC0001L6', 'LTO-6', 2500000000000, 'in_use'),
                        ('BC0002L6', 'LTO-6', 2500000000000, 'in_use');
             INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status, location_id)
                 VALUES ('L6-0001', 'lto', 'lto0', 'LTO-6', 1, 'sealed',
                         (SELECT id FROM locations WHERE name = 'home-rack')),
                        ('L6-0002', 'lto', 'lto0', 'LTO-6', 1, 'sealed',
                         (SELECT id FROM locations WHERE name = 'offsite')),
                        ('L6-0003', 'lto', 'lto0', 'LTO-6', 1, 'retired',
                         (SELECT id FROM locations WHERE name = 'offsite'));
             INSERT INTO cartridge_volumes (cartridge_id, volume_id)
                 VALUES ((SELECT id FROM cartridges WHERE barcode = 'BC0001L6'),
                         (SELECT id FROM volumes WHERE label = 'L6-0001')),
                        ((SELECT id FROM cartridges WHERE barcode = 'BC0002L6'),
                         (SELECT id FROM volumes WHERE label = 'L6-0002'));",
        )
        .unwrap();
        let tmp = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        generate_with_program(&conn, &home_in(&home), tmp.path(), fake_program().path()).unwrap();
        let txt = fs::read_to_string(tmp.path().join("COVER.txt")).unwrap();
        assert!(txt.contains("home-rack: L6-0001 (BC0001L6)"), "{txt}");
        assert!(txt.contains("offsite: L6-0002 (BC0002L6)"), "{txt}");
        assert!(!txt.contains("L6-0003"), "a retired volume is not listed");
        let html = fs::read_to_string(tmp.path().join("escrow-kit.html")).unwrap();
        assert!(html.contains("home-rack: L6-0001 (BC0001L6)"));
    }

    /// Long lists wrap inside the sheet's 64 columns without splitting a
    /// volume, and so does every line of the new generation and places
    /// sections.
    #[test]
    fn a_long_place_list_wraps_within_the_sheets_columns() {
        let volumes = (1..=14)
            .map(|n| (format!("L6-{n:04}"), Some(format!("BC{n:04}L6"))))
            .collect();
        let places = [PlaceFact {
            place: Some("offsite".into()),
            volumes,
        }];
        let gens = [GenerationFact {
            generation: Some(Generation::Lto5),
            stored: "LTO-5".into(),
            volumes: 14,
        }];
        let txt = render_cover_text(&facts_for(&gens, &places));
        let section_start = txt.find("WHERE THE TAPES ARE -- FILL").unwrap();
        let section_end = section_start + txt[section_start..].find("Written by:").unwrap();
        let gens_start = txt.find("2. You need an LTO tape drive").unwrap();
        let gens_end = gens_start + txt[gens_start..].find("3. Every cartridge").unwrap();
        for part in [&txt[section_start..section_end], &txt[gens_start..gens_end]] {
            for line in part.lines() {
                assert!(
                    line.chars().count() <= 64,
                    "wider than the sheet's 64 columns: {line:?}"
                );
            }
        }
        let flat_places = flat(&txt);
        for n in 1..=14 {
            assert!(
                flat_places.contains(&format!("L6-{n:04} (BC{n:04}L6)")),
                "volume {n} was lost or split by the wrap"
            );
        }
    }

    /// The page has to render with no network and no filesystem beyond
    /// itself — that is the entire point of printing it.
    #[test]
    fn the_html_page_is_self_contained() {
        let f = KitFacts {
            escrow_public_key: escrow(),
            sealed_volumes: 0,
            catalog_bytes: 1,
            warehouse_deposits: 0,
            generations: &[],
            places: &[],
            restore_sh: None,
            program: None,
            static_binary: None,
            age: None,
        };
        let html = render_cover_html(&f).unwrap();
        assert!(html.contains("<svg"), "the QR must be inlined as SVG");
        assert!(
            html.contains(escrow()),
            "the escrow public key must be printed as text too"
        );
        // Issue #341: the QR and the boxed age1… are the identity, and the
        // page must say so, and must carry the same hand-fill box as the text.
        assert!(
            html.contains("ESCROW IDENTITY (public half)"),
            "the QR/key block must be captioned as the identity, not the key"
        );
        assert!(
            html.contains("WRITE IT HERE"),
            "the HTML page must carry the hand-fill box for the secret"
        );
        assert!(
            !html.contains("THE RECOVERY KEY"),
            "the HTML page must not call the public key the recovery key"
        );

        // What matters is that nothing is FETCHED. The SVG legitimately
        // carries `xmlns="http://www.w3.org/2000/svg"`, which is an XML
        // namespace identifier and never retrieved — so a blanket ban on
        // "http://" fails on a page that is in fact perfectly offline.
        // Strip the namespace declarations, then forbid the constructs that
        // actually load something.
        let without_ns = html.replace("http://www.w3.org/2000/svg", "");
        for forbidden in ["http://", "https://", "<script", "<link", "src=", "@import"] {
            assert!(
                !without_ns.contains(forbidden),
                "the page must not reference {forbidden:?} — it has to render offline"
            );
        }
    }

    /// Item 336: the QR holds the whole 1,959-character key, as its exact
    /// text (Go age refuses an upper-cased `AGE1PQ1…` as "unknown recipient
    /// type", so the alphanumeric mode's upper case would scan to a key
    /// nothing takes), and is printed at half a millimetre a module or more:
    /// the SVG's width is given in millimetres, divided by the modules across
    /// with the quiet zone, and fits an A4 or Letter page's printable width.
    #[test]
    fn the_qr_holds_the_whole_key_at_half_a_millimetre_a_module() {
        let html = render_cover_html(&facts_for(&[], &[])).unwrap();
        let rule = html
            .lines()
            .find(|l| l.contains(".qr svg"))
            .expect("the QR's size rule");
        let mm: f64 = rule
            .split("width:")
            .nth(1)
            .and_then(|w| w.trim().split("mm").next())
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or_else(|| panic!("the QR's printed width is not given in mm: {rule}"));
        for _ in 0..8 {
            let key = crate::crypto::keys::generate_keypair().public_key;
            let code = qrcode::QrCode::new(key.as_bytes()).expect("one QR holds the key");
            let qrcode::Version::Normal(v) = code.version() else {
                panic!("a micro QR for 1,959 characters?")
            };
            let across = code.width() + 8;
            assert_eq!(across, 17 + 4 * v as usize + 8);
            let module = mm / across as f64;
            assert!(
                module >= 0.5,
                "version {v}: {across} modules in {mm} mm is {module:.2} mm a module"
            );
        }
        assert!(
            mm <= 170.0,
            "{mm} mm does not fit an A4 or Letter page's printable width"
        );
    }

    // ---- Item 336, step 7b: the kit carries the pinned static age ----

    /// Small stand-ins for age 1.3.2's `age` and `age-keygen`, and pins
    /// made from their own hashes: the tests never need the real programs
    /// (CI has no age). `dir` holds them, mode 0755.
    struct FakeAge {
        dir: TempDir,
        age_sha256: String,
        keygen_sha256: String,
    }

    impl FakeAge {
        fn new() -> FakeAge {
            use std::os::unix::fs::PermissionsExt;
            let dir = TempDir::new().unwrap();
            for (name, body) in [
                ("age", "#!/bin/sh\necho v1.3.2 stand-in age\n"),
                ("age-keygen", "#!/bin/sh\necho v1.3.2 stand-in age-keygen\n"),
            ] {
                let p = dir.path().join(name);
                fs::write(&p, body).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            FakeAge {
                age_sha256: sha256_of(&dir.path().join("age")),
                keygen_sha256: sha256_of(&dir.path().join("age-keygen")),
                dir,
            }
        }

        fn pins(&self) -> AgePins<'_> {
            AgePins {
                age_sha256: &self.age_sha256,
                age_bytes: fs::metadata(self.dir.path().join("age")).unwrap().len(),
                keygen_sha256: &self.keygen_sha256,
                keygen_bytes: fs::metadata(self.dir.path().join("age-keygen"))
                    .unwrap()
                    .len(),
                ..HEIR_AGE
            }
        }
    }

    fn kit_with(
        conn: &Connection,
        tmp: &TempDir,
        out: &Path,
        source: AgeSource,
        pins: &AgePins,
    ) -> Result<KitReport> {
        generate_with_programs(
            conn,
            &home_in(tmp),
            out,
            fake_program().path(),
            None,
            &this_version,
            &opens_ok,
            &KitAge { source, pins },
        )
    }

    /// The three age files are in the kit, byte for byte, at their modes,
    /// the report's hashes read back from the disk, and both pages name
    /// them and tell the heir to run the kit's own.
    fn assert_kit_carries_age(out: &Path, report: &KitReport, fake: &FakeAge) {
        use std::os::unix::fs::PermissionsExt;
        let running = format!("tapectl-{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            files_in(out),
            [
                "COVER.txt",
                "RESTORE.sh",
                "age",
                "age-LICENSE",
                "age-keygen",
                "catalog.db.age",
                "escrow-kit.html",
                running.as_str(),
            ]
        );
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let copy = report.age_copy.as_ref().expect("the kit carries age");
        assert_eq!(copy.tag, "v1.3.2");
        for (name, kf, want_sha, want_mode) in [
            ("age", &copy.age, &fake.age_sha256, 0o755),
            ("age-keygen", &copy.age_keygen, &fake.keygen_sha256, 0o755),
            (
                "age-LICENSE",
                &copy.license,
                &HEIR_AGE.license_sha256.to_string(),
                0o644,
            ),
        ] {
            let p = out.join(name);
            assert_eq!(kf.path, p);
            assert_eq!(mode(&p), want_mode, "{name}");
            assert_eq!(&sha256_of(&p), want_sha, "{name} read back");
            assert_eq!(&kf.sha256, want_sha, "{name}");
            assert_eq!(kf.bytes, fs::metadata(&p).unwrap().len(), "{name}");
        }
        assert_eq!(
            fs::read(out.join("age")).unwrap(),
            fs::read(fake.dir.path().join("age")).unwrap()
        );
        assert_eq!(fs::read(out.join("age-LICENSE")).unwrap(), HEIR_AGE.license);
        assert!(report.age_release.is_none());
        let html = fs::read_to_string(&report.html)
            .unwrap()
            .replace("&gt;", ">")
            .replace("&lt;", "<")
            .replace("&amp;", "&");
        for (what, text) in [
            ("COVER.txt", fs::read_to_string(&report.cover_txt).unwrap()),
            ("escrow-kit.html", html),
        ] {
            for (check, sha, bytes) in [
                ("sha256sum age\n", &copy.age.sha256, copy.age.bytes),
                (
                    "sha256sum age-keygen\n",
                    &copy.age_keygen.sha256,
                    copy.age_keygen.bytes,
                ),
            ] {
                let at = text
                    .find(check)
                    .unwrap_or_else(|| panic!("{what} lacks {check:?}:\n{text}"));
                let entry: String = text[at..].lines().take(4).collect::<Vec<_>>().join("\n");
                assert!(entry.contains(sha.as_str()), "{what}: {entry}");
                assert!(
                    entry.contains(&format!("size    {bytes} bytes")),
                    "{what}: {entry}"
                );
            }
            assert!(!text.contains("./age-keygen"), "{what}:\n{text}");
            assert!(!text.contains("./RESTORE.sh"), "{what}:\n{text}");
            let kit_path = text
                .find("    KIT=\"$HOME/kit\"\n    export PATH=\"$KIT:$PATH\"\n")
                .unwrap_or_else(|| panic!("{what}: the kit's folder goes first on PATH:\n{text}"));
            let check = text
                .find(&file1_pair_check())
                .unwrap_or_else(|| panic!("{what}: File 1's check:\n{text}"));
            assert!(kit_path < check, "{what}: PATH is set before the check");
            for line in [
                "    TAPE_DEVICE=/dev/nst0 \"$KIT/RESTORE.sh\" --list \\\n        --key escrow.key\n",
                "    TAPE_DEVICE=/dev/nst0 \"$KIT/RESTORE.sh\" --restore \\\n        --key escrow.key --all --to ./out\n",
                "    age -d -i escrow.key -o catalog.db \"$KIT/catalog.db.age\"\n",
                "    TAPE_DEVICE=/dev/nst0 \"$KIT/RESTORE.sh\" --restore \\\n        --paths-from",
            ] {
                assert!(text.contains(line), "{what} lacks {line:?}:\n{text}");
            }
            let flat = flat(&text);
            for needle in [
                "age 1.3.2 (age-encryption.org), the program that decrypts the tapes",
                "It is static: it needs no library from the machine and no installation.",
                "so that the age and age-keygen in it (age 1.3.2) run",
                "Work in a folder of your own on this machine's disk, NOT in the kit's folder or on its medium",
                "Put the kit's folder (the copy in ~/kit, as above) first on PATH",
                "type the secret, alone, on one line of a file in your own folder",
                "age-LICENSE The licence age is distributed under (BSD 3-Clause)",
                "This kit's folder holds age 1.3.2",
            ] {
                assert!(flat.contains(needle), "{what} lacks {needle:?}:\n{text}");
            }
            assert!(!flat.contains("NOT IN THIS KIT"), "{what}");
        }
    }

    /// Item 336: `age` and `age-keygen` found on PATH as `command -v` finds
    /// them (the first executable of each name; a symlink followed, its
    /// target hashed and copied) and matching their pins are carried.
    #[test]
    fn age_found_on_path_is_carried_and_named_on_both_pages() {
        let conn = conn_with_escrow();
        let fake = FakeAge::new();
        let pins = fake.pins();
        // An earlier PATH entry with no age at all, then one whose age and
        // age-keygen are symlinks to the stand-ins.
        let links = TempDir::new().unwrap();
        let empty = TempDir::new().unwrap();
        for name in ["age", "age-keygen"] {
            std::os::unix::fs::symlink(fake.dir.path().join(name), links.path().join(name))
                .unwrap();
        }
        let path = std::env::join_paths([empty.path(), links.path()]).unwrap();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let report = kit_with(&conn, &tmp, &out, AgeSource::Path(Some(&path)), &pins)
            .expect("kit generation");
        assert_kit_carries_age(&out, &report, &fake);
        assert!(
            !fs::symlink_metadata(out.join("age"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "the kit holds the program, not a link to it"
        );
    }

    /// Item 336: `--age-dir DIR` (the unpacked release's `age` directory).
    #[test]
    fn age_from_age_dir_is_carried_and_named_on_both_pages() {
        let conn = conn_with_escrow();
        let fake = FakeAge::new();
        let pins = fake.pins();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let report = kit_with(&conn, &tmp, &out, AgeSource::Dir(fake.dir.path()), &pins)
            .expect("kit generation");
        assert_kit_carries_age(&out, &report, &fake);
    }

    /// Item 336: a pair whose sha256 is not the pin is refused before
    /// anything is written (an absent kit directory stays absent; an empty
    /// one stays empty), naming the path, the sha256 found and the pin.
    #[test]
    fn an_age_that_is_not_the_pin_is_refused_before_anything_is_written() {
        let conn = conn_with_escrow();
        for bad in ["age", "age-keygen"] {
            let fake = FakeAge::new();
            let pins = fake.pins();
            // One byte changed.
            let p = fake.dir.path().join(bad);
            let mut bytes = fs::read(&p).unwrap();
            let last = bytes.len() - 2;
            bytes[last] ^= 1;
            fs::write(&p, &bytes).unwrap();
            let found = sha256_of(&p);
            let pin = if bad == "age" {
                fake.age_sha256.clone()
            } else {
                fake.keygen_sha256.clone()
            };
            for existed in [false, true] {
                let tmp = TempDir::new().unwrap();
                let out = tmp.path().join("kit");
                if existed {
                    fs::create_dir(&out).unwrap();
                }
                let msg = kit_with(&conn, &tmp, &out, AgeSource::Dir(fake.dir.path()), &pins)
                    .expect_err("refused")
                    .to_string();
                assert!(
                    msg.contains(&format!(
                        "{} has sha256 {found}, not the pin {pin}",
                        p.display()
                    )),
                    "{bad}: {msg}"
                );
                assert!(msg.contains(&format!("in --age-dir {}", fake.dir.path().display())));
                assert!(msg.contains("--without-age"), "{msg}");
                assert!(msg.contains(HEIR_AGE.tarball_url), "{msg}");
                assert!(msg.contains(HEIR_AGE.tarball_sha256), "{msg}");
                if existed {
                    assert!(
                        files_in(&out).is_empty(),
                        "nothing written: {:?}",
                        files_in(&out)
                    );
                } else {
                    assert!(!out.exists(), "nothing written");
                }
                assert_eq!(
                    conn.query_row(
                        "SELECT COUNT(*) FROM events WHERE action = 'escrow_kit_generated'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap(),
                    0,
                    "no kit, no event"
                );
            }
        }
    }

    /// Item 336: no age on PATH is refused, naming "not found" for each and
    /// the remedy (the release tarball, `--age-dir`, PATH, `--without-age`).
    #[test]
    fn no_age_on_path_is_refused_naming_not_found_and_the_remedy() {
        let conn = conn_with_escrow();
        let fake = FakeAge::new();
        let pins = fake.pins();
        let empty = TempDir::new().unwrap();
        let path = std::env::join_paths([empty.path()]).unwrap();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let msg = kit_with(&conn, &tmp, &out, AgeSource::Path(Some(&path)), &pins)
            .expect_err("refused")
            .to_string();
        assert!(
            msg.contains(&format!(
                "age         not found on PATH; the pin is sha256 {}",
                fake.age_sha256
            )),
            "{msg}"
        );
        assert!(
            msg.contains(&format!(
                "age-keygen  not found on PATH; the pin is sha256 {}",
                fake.keygen_sha256
            )),
            "{msg}"
        );
        for needle in [
            "the Heir Kit carries age v1.3.2",
            HEIR_AGE.tarball_url,
            HEIR_AGE.tarball_sha256,
            "give --age-dir the age directory it unpacks to",
            "put that directory first on PATH",
            "give --without-age to make a kit without age",
        ] {
            assert!(msg.contains(needle), "lacks {needle:?}: {msg}");
        }
        assert!(!out.exists(), "nothing written");
    }

    /// Item 336: `--without-age` makes the kit without the three files; both
    /// pages say plainly that it carries no age, that the tapes need 1.3 or
    /// later, and name the release tarball by URL and sha256.
    #[test]
    fn without_age_the_kit_holds_none_and_names_the_release() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let report = kit_with(&conn, &tmp, &out, AgeSource::Without, &HEIR_AGE).unwrap();
        let running = format!("tapectl-{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            files_in(&out),
            [
                "COVER.txt",
                "RESTORE.sh",
                "catalog.db.age",
                "escrow-kit.html",
                running.as_str()
            ]
        );
        assert!(report.age_copy.is_none());
        assert_eq!(
            report.age_release,
            Some(AgeRelease {
                tag: "v1.3.2".into(),
                tarball_url: HEIR_AGE.tarball_url.into(),
                tarball_sha256: HEIR_AGE.tarball_sha256.into(),
            })
        );
        for (what, text) in [
            ("COVER.txt", fs::read_to_string(&report.cover_txt).unwrap()),
            ("escrow-kit.html", fs::read_to_string(&report.html).unwrap()),
        ] {
            assert!(
                text.lines().any(|l| l.trim() == HEIR_AGE.tarball_url),
                "{what}: the URL is one unbroken line:\n{text}"
            );
            let at = text
                .find("sha256sum age-v1.3.2-linux-amd64.tar.gz\n")
                .unwrap_or_else(|| panic!("{what}:\n{text}"));
            assert!(
                text[at..]
                    .lines()
                    .take(3)
                    .any(|l| l.trim() == format!("sha256  {}", HEIR_AGE.tarball_sha256)),
                "{what}"
            );
            let flat = flat(&text);
            for needle in [
                "age NOT IN THIS KIT.",
                "need age 1.3 or later (age-encryption.org)",
                "Download age 1.3.2 from",
                "THIS KIT HOLDS NO age",
                // The general check, any age 1.3 or newer.
                "with age 1.3 or newer",
            ] {
                assert!(flat.contains(needle), "{what} lacks {needle:?}:\n{text}");
            }
            assert!(!text.contains("./age-keygen"), "{what}");
            // Review 15 #19 (UX4-9): the downloaded age's folder, not the
            // kit's, goes first on PATH.
            assert!(
                text.contains("export PATH=\"$HOME/kit/age:$PATH\""),
                "{what}"
            );
            assert!(!text.contains("export PATH=\"$KIT"), "{what}");
            assert!(!text.contains("sha256sum age\n"), "{what}");
        }
    }

    /// Item 336: `copy_into` held to the pins on read-back. A pair that does
    /// not match (here `age-keygen`) leaves none of the three files behind,
    /// the `age` already copied included.
    #[test]
    fn a_failed_age_copy_leaves_none_of_the_three_files() {
        let fake = FakeAge::new();
        let mut pins = fake.pins();
        let wrong = "0".repeat(64);
        pins.keygen_sha256 = &wrong;
        let out = TempDir::new().unwrap();
        let found = heir_age::AgeFound {
            age: fake.dir.path().join("age"),
            age_keygen: fake.dir.path().join("age-keygen"),
        };
        let msg = heir_age::copy_into(&found, out.path(), &pins)
            .expect_err("held to the pin")
            .to_string();
        assert!(msg.contains(&format!("not the pin {wrong}")), "{msg}");
        assert!(
            files_in(out.path()).is_empty(),
            "{:?}",
            files_in(out.path())
        );
    }

    /// Item 336: a pair already in the kit's folder (`--age-dir` naming the
    /// kit itself) is kept, not truncated by a copy onto itself.
    #[test]
    fn an_age_dir_that_is_the_kit_itself_keeps_its_programs() {
        let conn = conn_with_escrow();
        let fake = FakeAge::new();
        let pins = fake.pins();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        kit_with(&conn, &tmp, &out, AgeSource::Dir(fake.dir.path()), &pins).unwrap();
        let report = kit_with(&conn, &tmp, &out, AgeSource::Dir(&out), &pins).unwrap();
        assert_kit_carries_age(&out, &report, &fake);
    }

    /// Item 336: both age sheets keep to the sheet's 64 columns, but for
    /// the lines that hold a sha256 or a URL whole (each one unbroken line,
    /// so it can be searched for, as the program entries' are).
    #[test]
    fn the_age_passages_fit_the_sheets_64_columns() {
        let in_kit = AgeFact::InKit {
            version: "1.3.2".into(),
            arch: "x86_64".into(),
            age: (HEIR_AGE.age_sha256.into(), HEIR_AGE.age_bytes),
            age_keygen: (HEIR_AGE.keygen_sha256.into(), HEIR_AGE.keygen_bytes),
        };
        let at_release = AgeFact::AtRelease {
            version: "1.3.2".into(),
            url: HEIR_AGE.tarball_url.into(),
            tarball_name: heir_age::tarball_name(&HEIR_AGE),
            sha256: HEIR_AGE.tarball_sha256.into(),
        };
        for age in [in_kit, at_release] {
            let mut f = facts_for(&[], &[]);
            f.age = Some(age.clone());
            let txt = render_cover_text(&f);
            let wide: Vec<&str> = txt
                .lines()
                .filter(|l| l.chars().count() > 64)
                .filter(|l| {
                    !l.contains("https://")
                        && !l
                            .split_whitespace()
                            .any(|w| w.len() == 64 && w.chars().all(|c| c.is_ascii_hexdigit()))
                })
                .collect();
            assert!(wide.is_empty(), "{age:?}: wider than 64: {wide:#?}");
        }
    }

    /// The pair check as File 1 (`layout::generate_recovery_guide`, the
    /// guide on every tape) words it: its two backquoted commands, as the
    /// sheet's two indented command lines.
    fn file1_pair_check() -> String {
        let guide = crate::volume::layout::generate_recovery_guide("L6-0001", 4);
        let guide = flat(&guide);
        let span = |from: usize, start: &str| -> (String, usize) {
            let at = guide[from..]
                .find(&format!("`{start}"))
                .unwrap_or_else(|| panic!("File 1 has `{start}"))
                + from
                + 1;
            let end = at + guide[at..].find('`').unwrap();
            (guide[at..end].to_string(), end)
        };
        let (keygen, end) = span(0, "age-keygen -y escrow.key");
        let (sum, _) = span(end, "sha256sum ");
        assert_eq!(
            (keygen.as_str(), sum.as_str()),
            (
                "age-keygen -y escrow.key > escrow.pub",
                "sha256sum escrow.pub"
            ),
            "the File 1 wording this sheet follows"
        );
        format!("\n    {keygen}\n    {sum}\n")
    }

    /// Item 336: the sheet's pair check is File 1's word for word, with age
    /// in the kit, without it, and in the general text; no `./age-keygen`.
    #[test]
    fn the_pair_check_is_file_1s_word_for_word() {
        let want = file1_pair_check();
        let mut variants = vec![("general", None)];
        variants.push((
            "in the kit",
            Some(AgeFact::InKit {
                version: "1.3.2".into(),
                arch: "x86_64".into(),
                age: (HEIR_AGE.age_sha256.into(), HEIR_AGE.age_bytes),
                age_keygen: (HEIR_AGE.keygen_sha256.into(), HEIR_AGE.keygen_bytes),
            }),
        ));
        variants.push((
            "at its release",
            Some(AgeFact::AtRelease {
                version: "1.3.2".into(),
                url: HEIR_AGE.tarball_url.into(),
                tarball_name: heir_age::tarball_name(&HEIR_AGE),
                sha256: HEIR_AGE.tarball_sha256.into(),
            }),
        ));
        for (what, age) in variants {
            let mut f = facts_for(&[], &[]);
            f.age = age;
            let txt = render_cover_text(&f);
            let section = txt.find("HOW TO CHECK THE PAIR\n---").unwrap();
            let next = section + txt[section..].find("\nThe first writes").unwrap();
            assert!(
                txt[section..next].contains(&want),
                "{what}: the check is File 1's {want:?}:\n{}",
                &txt[section..next]
            );
            assert!(!txt.contains("./age-keygen"), "{what}");
            // The tapectl section's step 1 derives escrow.pub with the
            // same command.
            let step5 = txt.find("1. Give tapectl a home of its own FIRST").unwrap();
            assert!(
                txt[step5..].contains("       age-keygen -y escrow.key > escrow.pub\n"),
                "{what}"
            );
        }
    }

    /// HEIR-2 (item 339): a program runs for anyone only with all three
    /// execute bits, as the kit's 0755 sets them. A medium that cannot keep
    /// a mode cannot be made here (set_permissions succeeds on every disk a
    /// test has), so the judge is tested on modes, and the read-back on
    /// files whose modes the test sets, with the kit's own on a disk that
    /// keeps them as the positive control.
    #[test]
    fn a_program_whose_execute_bits_did_not_stick_is_named() {
        use std::os::unix::fs::PermissionsExt;
        assert!(runs_as_a_program(0o100755));
        assert!(runs_as_a_program(0o100777), "a umask=000 mount runs it");
        for mode in [0o100644, 0o100600, 0o100700, 0o100744] {
            assert!(!runs_as_a_program(mode), "{mode:o}");
        }
        let tmp = TempDir::new().unwrap();
        let kept = tmp.path().join("kept");
        let lost = tmp.path().join("lost");
        for (f, mode) in [(&kept, 0o755), (&lost, 0o644)] {
            fs::write(f, b"x").unwrap();
            fs::set_permissions(f, fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(not_executable(&[kept, lost.clone()]).unwrap(), [lost]);
        assert!(not_executable(&[tmp.path().join("gone")]).is_err());

        // The positive control: a kit on this disk keeps every 0755.
        let conn = conn_with_escrow();
        let out = tmp.path().join("kit");
        let report = generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path())
            .expect("kit generation");
        assert!(report.not_executable.is_empty(), "{report:?}");
    }

    /// HEIR-2 (item 339): before its first command the sheet tells the
    /// heir to copy the kit's folder to the machine's own disk, chmod its
    /// programs there (age and age-keygen too when the kit holds them), and
    /// that `bash RESTORE.sh` runs where the execute bit is missing. The
    /// pair check then puts that copy first on PATH.
    #[test]
    fn the_sheet_says_copy_the_kit_to_a_disk_and_chmod_it_first() {
        let in_kit = AgeFact::InKit {
            version: "1.3.2".into(),
            arch: "x86_64".into(),
            age: (HEIR_AGE.age_sha256.into(), HEIR_AGE.age_bytes),
            age_keygen: (HEIR_AGE.keygen_sha256.into(), HEIR_AGE.keygen_bytes),
        };
        for (age, chmod) in [
            (
                Some(in_kit),
                "    chmod 755 ~/kit/RESTORE.sh ~/kit/age ~/kit/age-keygen \\\n        ~/kit/tapectl-*\n",
            ),
            (
                None,
                "    chmod 755 ~/kit/RESTORE.sh ~/kit/tapectl-*\n    cd ~/kit\n",
            ),
        ] {
            let mut f = facts_for(&[], &[]);
            f.age = age;
            let txt = render_cover_text(&f);
            let first = txt
                .find("FIRST, COPY THIS KIT TO THE MACHINE'S OWN DISK")
                .expect("the section");
            let copy = txt
                .find("    cp -r /media/usb/tapectl-heir-kit ~/kit\n")
                .expect("the copy");
            let at = txt.find(chmod).unwrap_or_else(|| panic!("{chmod:?}:\n{txt}"));
            let pair = txt.find("HOW TO CHECK THE PAIR\n---").unwrap();
            assert!(first < copy && copy < at && at < pair, "{txt}");
            // Before every other command on the sheet that runs a file of the
            // kit. WHAT TO DO FIRST, at the top (review 15, UX4-2), shows the
            // File 0 read, which reads the tape and nothing of the kit: the
            // tape commands are held from the end of that section on.
            let after_first = txt.find("THE ESCROW SECRET -- WRITE IT HERE").unwrap();
            for later in [
                "    age-keygen -y",
                "RESTORE.sh --list",
                "RESTORE.sh\" --list",
                "    tapectl catalog rebuild",
                "    mt -f",
                "    KIT=",
            ] {
                if let Some(n) = txt[after_first..].find(later) {
                    let n = after_first + n;
                    assert!(copy < n, "{later:?} comes after the copy:\n{txt}");
                }
            }
            assert!(
                !txt[..after_first].contains("    age-keygen -y")
                    && !txt[..after_first].contains("RESTORE.sh --list")
                    && !txt[..after_first].contains("    KIT="),
                "WHAT TO DO FIRST runs no file of the kit:\n{txt}"
            );
            let flat = flat(&txt);
            assert!(flat.contains("FAT or exFAT"), "{txt}");
            assert!(flat.contains("\"Permission denied\""), "{txt}");
            assert!(
                flat.contains("bash runs the script all the same: bash ~/kit/RESTORE.sh,"),
                "{txt}"
            );
        }
    }

    /// UX-4 (item 339): a kit made over an earlier kit of another release
    /// removes that kit's `tapectl-<version>` and static build, which its
    /// sheet does not name; another file (`RECOVERY-old.txt`) and a
    /// directory named `tapectl-*` are named and left as they are.
    #[test]
    fn a_kit_over_an_older_release_removes_its_programs_and_names_the_rest() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        fs::create_dir_all(out.join("tapectl-notes")).unwrap();
        for name in [
            "tapectl-1.9.2",
            "tapectl-1.9.2-x86_64-linux-musl",
            "RECOVERY-old.txt",
            "COVER.txt",
        ] {
            fs::write(out.join(name), name).unwrap();
        }
        let report = generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path())
            .expect("kit generation");
        let running = format!("tapectl-{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            files_in(&out),
            [
                "COVER.txt",
                "RECOVERY-old.txt",
                "RESTORE.sh",
                "catalog.db.age",
                "escrow-kit.html",
                running.as_str(),
                "tapectl-notes",
            ]
        );
        assert_eq!(
            report.programs_removed,
            [
                out.join("tapectl-1.9.2"),
                out.join("tapectl-1.9.2-x86_64-linux-musl")
            ]
        );
        assert_eq!(
            report.other_files,
            [out.join("RECOVERY-old.txt"), out.join("tapectl-notes")]
        );
        assert_eq!(
            fs::read(out.join("RECOVERY-old.txt")).unwrap(),
            b"RECOVERY-old.txt"
        );
    }

    /// UX-4 (item 339), as KIT-3 (item 341) amends it: regenerated without
    /// `--static-binary`, a kit drops the static build of its own release
    /// that the earlier kit carried when it fails the check a
    /// `--static-binary` is held to (here: the stand-in ELF does not run, so
    /// `--version` names no version), and says why; its sheet then says the
    /// kit holds none. With `--static-binary`, it is written again and
    /// nothing is removed.
    #[test]
    fn a_kit_without_a_static_binary_drops_one_that_fails_the_check() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let st = elf_stand_in(false, X86_64);
        let program = fake_program();
        let with_static = || {
            generate_with_programs(
                &conn,
                &home_in(&tmp),
                &out,
                program.path(),
                Some(st.path()),
                &this_version,
                &opens_ok,
                &KitAge::WITHOUT,
            )
            .expect("kit generation")
        };
        let first = with_static();
        assert!(first.programs_removed.is_empty(), "{first:?}");
        let again = with_static();
        assert!(again.programs_removed.is_empty(), "{again:?}");
        assert!(again.other_files.is_empty(), "{again:?}");
        assert!(out.join(static_asset_name()).exists());

        let report = generate_with_program(&conn, &home_in(&tmp), &out, program.path())
            .expect("kit generation");
        assert!(report.programs_removed.is_empty(), "{report:?}");
        let dropped = report.static_dropped.as_ref().expect("dropped, with why");
        assert_eq!(dropped.path, out.join(static_asset_name()));
        assert!(dropped.reason.contains("--version"), "{dropped:?}");
        assert!(!out.join(static_asset_name()).exists());
        assert!(report.static_copy.is_none());
        assert_eq!(report.static_url, Some(static_asset_url()));
        assert!(report.other_files.is_empty(), "{report:?}");
        let txt = fs::read_to_string(&report.cover_txt).unwrap();
        assert!(flat(&txt).contains("It is not in this kit"), "{txt}");
    }

    /// The kit's programs, made with the stand-in version reader and the
    /// catalog check named (KIT-1 to KIT-3, item 341).
    fn kit_of(
        conn: &Connection,
        tmp: &TempDir,
        out: &Path,
        program: &Path,
        static_binary: Option<&Path>,
        opens_catalog: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<KitReport> {
        generate_with_programs(
            conn,
            &home_in(tmp),
            out,
            program,
            static_binary,
            &this_version,
            opens_catalog,
            &KitAge::WITHOUT,
        )
    }

    /// `file` copied to `dest` with its mode, for a program that lives in
    /// the kit's folder.
    fn place(file: &Path, dest: &Path) -> Vec<u8> {
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(file, dest).unwrap();
        fs::read(dest).unwrap()
    }

    /// KIT-3 (item 341): regenerated without `--static-binary` (as step 13
    /// and audit's action do), a kit keeps the static build of its own
    /// release already in its folder when it passes the check a
    /// `--static-binary` is held to, and the sheet names it as before.
    #[test]
    fn a_kit_without_a_static_binary_keeps_a_present_one_that_passes_the_check() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let st = elf_stand_in(false, X86_64);
        let program = fake_program();
        let first = kit_of(
            &conn,
            &tmp,
            &out,
            program.path(),
            Some(st.path()),
            &opens_ok,
        )
        .unwrap();
        let before = first.static_copy.expect("a static copy");

        let checked = std::cell::RefCell::new(Vec::new());
        let opens = |f: &Path| {
            checked.borrow_mut().push(f.to_path_buf());
            Ok(())
        };
        let report = kit_of(&conn, &tmp, &out, program.path(), None, &opens).unwrap();
        assert_eq!(checked.borrow().as_slice(), [out.join(static_asset_name())]);
        assert!(report.programs_removed.is_empty(), "{report:?}");
        assert!(report.static_dropped.is_none(), "{report:?}");
        let copy = report.static_copy.as_ref().expect("kept and named");
        assert_eq!(copy.path, out.join(static_asset_name()));
        assert_eq!(copy.sha256, before.sha256);
        assert_eq!(copy.sha256, sha256_of(&copy.path));
        assert_eq!(fs::read(&copy.path).unwrap(), fs::read(st.path()).unwrap());
        assert_eq!(report.static_url, None);
        let txt = fs::read_to_string(&report.cover_txt).unwrap();
        assert!(
            flat(&txt).contains(&format!("sha256sum {}", static_asset_name())),
            "{txt}"
        );
        assert!(flat(&txt).contains(&copy.sha256), "{txt}");
        assert!(!flat(&txt).contains("It is not in this kit"), "{txt}");
    }

    /// KIT-3 (item 341): one that fails the check because it does not open
    /// a catalog here is dropped, and the reason is the check's own words.
    #[test]
    fn a_present_static_build_that_opens_no_catalog_is_dropped_with_why() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let st = elf_stand_in(false, X86_64);
        place(st.path(), &out.join(static_asset_name()));
        let refuse = |_: &Path| Err(TapectlError::Other("it exited 132 (SIGILL)".into()));
        let report = kit_of(&conn, &tmp, &out, fake_program().path(), None, &refuse).unwrap();
        let dropped = report.static_dropped.as_ref().expect("dropped");
        assert_eq!(dropped.path, out.join(static_asset_name()));
        assert!(dropped.reason.contains("SIGILL"), "{dropped:?}");
        assert!(!out.join(static_asset_name()).exists());
        assert!(report.static_copy.is_none());
    }

    /// KIT-1 (item 341): a `--static-binary` that lies in the kit's folder
    /// under a name of its own (the download folder used as the kit's) is
    /// copied in as the kit's static build and left where it is; the
    /// folder's tidy never removes a program the kit is made from.
    #[test]
    fn a_static_binary_in_the_kits_folder_survives_the_kit() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let st = elf_stand_in(false, X86_64);
        let given = out.join("tapectl-static");
        let bytes = place(st.path(), &given);
        let report = kit_of(
            &conn,
            &tmp,
            &out,
            fake_program().path(),
            Some(&given),
            &opens_ok,
        )
        .expect("kit generation");
        assert_eq!(fs::read(&given).unwrap(), bytes, "the input survives");
        let copy = report.static_copy.as_ref().expect("copied in");
        assert_eq!(copy.path, out.join(static_asset_name()));
        assert_eq!(fs::read(&copy.path).unwrap(), bytes);
        assert!(report.programs_removed.is_empty(), "{report:?}");
        assert_eq!(report.other_files, [given]);
    }

    /// KIT-2 (item 341): a `--static-binary` that IS the kit's static build
    /// (`KIT/tapectl-<v>-x86_64-linux-musl`) is used in place: hashed where
    /// it lies, never copied onto itself (which truncates it).
    #[test]
    fn a_static_binary_that_is_the_kits_own_is_used_in_place() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let st = elf_stand_in(false, X86_64);
        let given = out.join(static_asset_name());
        let bytes = place(st.path(), &given);
        let report = kit_of(
            &conn,
            &tmp,
            &out,
            fake_program().path(),
            Some(&given),
            &opens_ok,
        )
        .expect("kit generation");
        assert_eq!(fs::read(&given).unwrap(), bytes, "not truncated");
        let copy = report.static_copy.as_ref().expect("named");
        assert_eq!(copy.path, given);
        assert_eq!(copy.bytes, bytes.len() as u64);
        assert_eq!(copy.sha256, sha256_of(&given));
        assert!(report.programs_removed.is_empty() && report.other_files.is_empty());
    }

    /// KIT-2 (item 341): the kit's own `tapectl-<v>`, run on its folder, is
    /// used in place: not copied onto itself (ETXTBSY for a running
    /// program, truncation otherwise), not removed, and the sheet names its
    /// bytes.
    #[test]
    fn the_kits_own_program_run_on_its_folder_is_used_in_place() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let program = out.join(program_file_name());
        let bytes = place(fake_program().path(), &program);
        let report =
            generate_with_program(&conn, &home_in(&tmp), &out, &program).expect("kit generation");
        assert_eq!(fs::read(&program).unwrap(), bytes, "not truncated");
        assert_eq!(report.tapectl_copy, program);
        assert_eq!(report.tapectl_bytes, bytes.len() as u64);
        assert_eq!(report.tapectl_sha256, sha256_of(&program));
        let txt = fs::read_to_string(&report.cover_txt).unwrap();
        assert!(txt.contains(&report.tapectl_sha256), "{txt}");
    }

    /// KIT-1 (item 341): a static tapectl run from inside its kit's folder,
    /// under the release asset's name, does not delete itself: it is copied
    /// in as `tapectl-<v>` and left where it is.
    #[test]
    fn a_static_program_run_from_the_kits_folder_does_not_delete_itself() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let program = out.join(static_asset_name());
        let bytes = place(elf_stand_in(false, X86_64).path(), &program);
        let report = kit_of(&conn, &tmp, &out, &program, None, &opens_ok).expect("kit generation");
        assert!(report.program_is_static);
        assert_eq!(
            fs::read(&program).unwrap(),
            bytes,
            "the running program survives"
        );
        assert_eq!(fs::read(&report.tapectl_copy).unwrap(), bytes);
        assert!(report.programs_removed.is_empty(), "{report:?}");
        assert!(report.static_dropped.is_none(), "{report:?}");
        assert_eq!(report.other_files, [program]);
    }

    /// KIT-2 (item 341): a `--static-binary` at the name the kit gives the
    /// running program's copy would be overwritten by that copy; refused
    /// before anything is written, and left as it is.
    #[test]
    fn a_static_binary_at_the_running_programs_kit_name_is_refused() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let given = out.join(program_file_name());
        let bytes = place(elf_stand_in(false, X86_64).path(), &given);
        let msg = kit_of(
            &conn,
            &tmp,
            &out,
            fake_program().path(),
            Some(&given),
            &opens_ok,
        )
        .expect_err("refused")
        .to_string();
        assert!(
            msg.contains(&static_asset_name()),
            "names the right name: {msg}"
        );
        assert_eq!(fs::read(&given).unwrap(), bytes);
        assert_eq!(files_in(&out), [program_file_name()], "nothing written");
    }

    /// KIT-1 (item 341): the tidy removes only names a kit writes
    /// (`tapectl-<semver>`, `tapectl-<semver>-x86_64-linux-musl`): an
    /// operator's own `tapectl-notes` file is named and left.
    #[test]
    fn an_operators_own_tapectl_file_survives_the_tidy() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("tapectl-notes"), b"mine").unwrap();
        fs::write(out.join("tapectl-1.9.2"), b"old").unwrap();
        let report = generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path())
            .expect("kit generation");
        assert_eq!(fs::read(out.join("tapectl-notes")).unwrap(), b"mine");
        assert_eq!(report.programs_removed, [out.join("tapectl-1.9.2")]);
        assert_eq!(report.other_files, [out.join("tapectl-notes")]);
    }

    /// KIT-2 (item 341): a step that fails after the running program was
    /// used in place (here the static copy, which cannot be written) does
    /// not remove it: a cleanup removes only what this run wrote.
    #[test]
    fn a_failed_later_step_keeps_a_program_used_in_place() {
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let program = out.join(program_file_name());
        let bytes = place(fake_program().path(), &program);
        // A directory at the static build's name: the copy cannot be made.
        fs::create_dir_all(out.join(static_asset_name())).unwrap();
        let st = elf_stand_in(false, X86_64);
        kit_of(&conn, &tmp, &out, &program, Some(st.path()), &opens_ok)
            .expect_err("the static copy fails");
        assert_eq!(fs::read(&program).unwrap(), bytes, "kept");
    }

    /// An existing folder the kit makes 0700 is a change the operator is
    /// told of (KIT-1, item 341); a folder the kit creates, or one already
    /// 0700, is not.
    #[test]
    fn an_existing_folders_mode_change_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let conn = conn_with_escrow();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        let first =
            generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap();
        assert_eq!(first.folder_mode_was, None, "a new folder");
        fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
        let again =
            generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap();
        assert_eq!(again.folder_mode_was, Some(0o755));
        assert_eq!(
            fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let third =
            generate_with_program(&conn, &home_in(&tmp), &out, fake_program().path()).unwrap();
        assert_eq!(third.folder_mode_was, None, "already 0700");
    }

    /// Item 336: a kit without age made over an earlier kit that carried
    /// one removes that kit's age, age-keygen and age-LICENSE, and nothing
    /// else, so the folder holds what its sheet says. A refused kit removes
    /// nothing.
    #[test]
    fn without_age_over_an_earlier_kit_removes_its_age_files_only() {
        let conn = conn_with_escrow();
        let fake = FakeAge::new();
        let pins = fake.pins();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("kit");
        kit_with(&conn, &tmp, &out, AgeSource::Dir(fake.dir.path()), &pins).unwrap();
        fs::write(out.join("age-notes.txt"), b"the operator's own").unwrap();

        // A refused kit (no age on an empty PATH) leaves the earlier kit's
        // age where it is.
        let empty = TempDir::new().unwrap();
        let path = std::env::join_paths([empty.path()]).unwrap();
        kit_with(&conn, &tmp, &out, AgeSource::Path(Some(&path)), &pins).unwrap_err();
        assert!(out.join("age").exists() && out.join("age-LICENSE").exists());

        let report = kit_with(&conn, &tmp, &out, AgeSource::Without, &HEIR_AGE).unwrap();
        assert_eq!(
            report.age_removed,
            vec![
                out.join("age"),
                out.join("age-keygen"),
                out.join("age-LICENSE")
            ]
        );
        let running = format!("tapectl-{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            files_in(&out),
            [
                "COVER.txt",
                "RESTORE.sh",
                "age-notes.txt",
                "catalog.db.age",
                "escrow-kit.html",
                running.as_str()
            ]
        );
        // Again, with nothing left to remove.
        let report = kit_with(&conn, &tmp, &out, AgeSource::Without, &HEIR_AGE).unwrap();
        assert!(report.age_removed.is_empty());
    }
}
