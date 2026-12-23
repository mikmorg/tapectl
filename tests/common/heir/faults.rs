//! Named fault adapters for the heir's script (ADR-0012 item 343, candidate 3).
//!
//! A test that needs RESTORE.sh to meet a fault at one step of its run names
//! that fault here: the disk fills as the plain cut is written, a slice's
//! decryption fails, the list of the paths that pass is lost as BusyBox awk
//! loses it. Only this file knows how that step looks from outside the
//! script: the names of its work directory and of the files in it ([`work`]),
//! the text of the awk program that writes a list and how many times a tool
//! is called before the one that counts ([`site`]), whether a call writes a
//! list or counts it ([`when`]), the arguments it gives a tool. A refactor of
//! RESTORE.sh that keeps its behaviour changes this file, never a test.
//!
//! Plain stand-ins for a tool (no `age` on the PATH, a `df` that fails, an
//! `xz` that cuts every output) stay in the tests: they key on nothing of the
//! script's.
//!
//! Every adapter leaves a mark when it acts: a line in
//! `$FAKE_TAPE/fired.<name>` ([`Fault::name`], read by [`Heir::fired`] and
//! [`Heir::assert_fired`]), written on the fault's branch alone, before the
//! fault itself. An adapter that stops matching the script leaves none, and
//! the test that asserts it fired fails rather than checking nothing.

use std::path::Path;

use super::{heir_age_binary, host_tool, Heir, UNIT_B};

/// A fault: the stand-ins that make it (each `(tool, script)`), and the name
/// of the mark it leaves when it acts.
#[derive(Clone, Debug)]
pub struct Fault {
    name: String,
    tools: Vec<(&'static str, String)>,
}

impl Fault {
    fn new(name: impl Into<String>, tools: Vec<(&'static str, String)>) -> Fault {
        Fault {
            name: name.into(),
            tools,
        }
    }

    /// The name of its mark: `$FAKE_TAPE/fired.<name>`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The tool it stands in for (the first, where it is two).
    pub fn tool(&self) -> &'static str {
        self.tools[0].0
    }

    /// The stand-in's script (the first tool's).
    pub fn body(&self) -> &str {
        &self.tools[0].1
    }
}

/// The shell line that leaves `name`'s mark; nothing where `$FAKE_TAPE` is
/// not set (a script part run alone, outside a [`Heir`]).
fn fire(name: &str) -> String {
    format!("[ -z \"${{FAKE_TAPE:-}}\" ] || echo 1 >>\"$FAKE_TAPE/fired.{name}\"")
}

impl Heir {
    /// Put the fault's stand-ins on the PATH.
    pub fn inject(&self, f: &Fault) {
        for (tool, body) in &f.tools {
            self.put_tool(tool, body);
        }
    }

    /// How many times the fault named `name` acted.
    pub fn fired(&self, name: &str) -> usize {
        std::fs::read_to_string(self.root.path().join("state").join(format!("fired.{name}")))
            .map(|t| t.lines().count())
            .unwrap_or(0)
    }

    /// The names of the faults that acted at least once.
    pub fn fired_any(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.root.path().join("state"))
            .unwrap()
            .filter_map(|e| {
                e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .strip_prefix("fired.")
                    .map(str::to_string)
            })
            .collect();
        out.sort();
        out
    }

    /// The fault acted (its positive control).
    pub fn assert_fired(&self, f: &Fault, what: &str) {
        assert!(
            self.fired(f.name()) > 0,
            "{what}: the fault {:?} never acted: it no longer matches the script",
            f.name()
        );
    }
}

// ---- the script's internals the adapters key on ----

/// The work directory's name and the files RESTORE.sh keeps in it.
pub mod work {
    /// The work directory's name (`<--to>/.tapectl-work.XXXXXX`).
    pub const DIR: &str = ".tapectl-work";
    /// A slice's encrypted copy, as it comes off the tape.
    pub const SLICE: &str = "slice.enc";
    /// A slice's plain cut, decrypted and decompressed.
    pub const PLAIN_CUT: &str = "slice.plain";
    /// The next slice's copy, read ahead while one decrypts.
    pub const READ_AHEAD: &str = "slice.enc.next";
    /// The per-file check's lists.
    pub const CHECK_FAST: &str = "check.fast";
    pub const CHECK_SLOW: &str = "check.slow";
    pub const CHECK_OUT: &str = "check.out";
    /// The split check's own files, each family alone.
    pub const CHECK_PIECE_FAMILIES: [&str; 5] = [
        "check.fast.1 check.fast.2 check.fast.3 check.fast.4",
        "check.out.1 check.out.2 check.out.3 check.out.4",
        "check.rc.1 check.rc.2 check.rc.3 check.rc.4",
        "check.piece",
        "check.size",
    ];
    /// The paths in the slices left out, and the slices' numbers.
    pub const LEFT_OUT: &str = "left.out";
    pub const BAD_NUMBERS: &str = "bad.numbers";
    /// The paths a continuation's damaged-file list names.
    pub const LISTED_PATHS: &str = "listed.paths";
    /// The paths `--paths-from` reads.
    pub const WANT_PATHS: &str = "want.paths";
    /// The slices not on this cartridge.
    pub const ABSENT_SLICES: &str = "absent.slices";
    /// A continuation's folders, links and special files.
    pub const OTHER_ROWS: &str = "other.rows";
    /// The three lists of the damaged-file list's merge.
    pub const LIST_OLD: &str = "list.old";
    pub const LIST_KEPT: &str = "list.kept";
    pub const LIST_NEW: &str = "list.new";
}

/// The environment names by which an awk program of the script is told the
/// files it writes with `print >`.
pub mod out {
    pub const ROWS: &str = "ROWS_OUT";
    pub const MISSING: &str = "MISSING_OUT";
    pub const BROUGHT: &str = "BROUGHT_OUT";
    pub const ABSENT: &str = "ABSENT_OUT";
}

/// A call the script makes: its tool and a shell `case` pattern over `"$*"`
/// that picks it (most often the text of its awk program).
#[derive(Clone, Copy, Debug)]
pub struct Site {
    pub tool: &'static str,
    pub args: &'static str,
}

/// The `n`-th call of a [`Site`] in one run.
#[derive(Clone, Copy, Debug)]
pub struct Nth {
    pub site: Site,
    pub n: usize,
}

/// The calls the adapters pick, by what the script does there.
pub mod site {
    use super::{Nth, Site};

    const fn awk(args: &'static str) -> Site {
        Site { tool: "awk", args }
    }

    /// The guard on a file table's paths (`function refused(`).
    pub const TABLE_PATH_GUARD: Site = awk("*'function refused('*");
    /// The list of the units in an envelope's MANIFEST, one call per envelope.
    pub const UNITS_LIST: Site = awk("*'snapshot_version = /'*");
    /// The maps of the front index and of the seal marker.
    pub const MAPS: Site = awk("*'sha256_encrypted = /'*");
    /// The per-file check's three list-writing awks: the fast list, the slow
    /// list, and the append of the fast rows sha256sum failed.
    pub const CHECK_FAST: Site = awk(r#"*'"  ./" $7'*"#);
    pub const CHECK_SLOW: Site = awk(r#"*'print $6 "\t" $7'*"#);
    pub const CHECK_APPEND: Site = awk("*'ok[FNR] != 1'*");
    /// The members of the slices left out, written and counted.
    pub const LEFT_OUT_MEMBERS: Site = awk(r#"*'bad[$1 ""] = 1'*"#);
    /// The report of the slices left out (`slice %s: %s`).
    pub const LEFT_OUT_REPORT: Site = awk("*'slice %s: %s'*");
    /// The append of a member whose slice is bad to `left.out`.
    pub const LEFT_OUT_APPEND: Site = awk("*'exit f ? 0 : 1'*/bad.slices");
    /// The numbers of the slices left out (`cut`).
    pub const LEFT_OUT_NUMBERS: Site = Site {
        tool: "cut",
        args: "*'-f1 '*/bad.slices",
    };
    /// A continuation's other rows (folders, links, special files).
    pub const OTHER_ROWS: Site = awk(r#"*'$1 != "f" && $1 != "h" { print $1 "\t" $7 }'*"#);
    /// A continuation's listed paths that now pass.
    pub const PATHS_THAT_PASS: Site = awk(r#"*'no[$0 ""] = 1'*"#);
    /// The paths a damaged-file list keeps.
    pub const KEPT_PATHS: Site = awk(r#"*'drop[$0 ""] = 1'*"#);
    /// A path restore's three lists of the named paths (`resolve_paths`).
    pub const NAMED_PATHS: Site = awk(r#"*'rows = ENVIRON["ROWS_OUT"]'*"#);
    /// A path restore's list of the named paths (`want.canon`).
    pub const WANT_CANON: Site = awk("*'canon[vis($7)] = $7'*");
    /// A continuation's rows to feed (`wanted.rows.new`).
    pub const ROWS_TO_FEED: Site = awk("*'skip[$0] = 1'*");
    /// The repair's unit chosen (`chosen.txt`).
    pub const CHOSEN: Site = awk("*'!n++ || ($5 + 0) > best'*");
    /// The slices on a cartridge taken at the prompt (`slices.here`).
    pub const SLICES_HERE: Site = awk(r#"*'key = $3 "|" $2'*"#);
    /// The tapes the index names (`holders.txt`).
    pub const HOLDERS: Site = awk("*'cartridge_serial'*");
    /// The slices not on this cartridge (`absent.other`).
    pub const ABSENT_OTHER: Site = awk("*'!(($1 + 0) in o)'*");
    /// The hard-linked names whose first name was not read.
    pub const HARDLINKS_ABSENT: Site = awk(r#"*'out = ENVIRON["ABSENT_OUT"]'*"#);
    /// The paths not read, less the names made from their first name.
    pub const NOT_READ: Site = awk("*'made[$0] = 1'*");
    /// A grep that drops a list's empty lines, any call of it.
    pub const NONEMPTY: Site = Site {
        tool: "grep",
        args: "*'-v ^$'*",
    };
    /// The same grep, called with those arguments alone (a list on its input).
    pub const NONEMPTY_PIPED: Site = Site {
        tool: "grep",
        args: "'-v ^$'",
    };
    /// The read of a damaged-file list's paths (`sed -n '2,$p'`), any list.
    pub const LIST_PATHS: Site = Site {
        tool: "sed",
        args: "*'2,$p '*",
    };
    /// The same read of a unit directory's damaged-file list.
    pub const UNIT_LIST_PATHS: Site = Site {
        tool: "sed",
        args: "*'2,$p '*/.tapectl-damaged-files.txt",
    };
    /// The same read of the later twin unit's list.
    pub const LATER_UNIT_LIST_PATHS: Site = Site {
        tool: "sed",
        args: "*'2,$p '*/bravo-unit/.tapectl-damaged-files.txt",
    };
    /// The test of a slice against the slices not on this cartridge.
    pub const ABSENT_SLICES_TEST: Site = Site {
        tool: "grep",
        args: "'-x '*/absent.slices",
    };

    // The calls of the twins' continuation, by count in the run: the later
    // unit's turn. Each list is written once and counted once for each unit
    // (write_held).

    const fn rm(args: &'static str) -> Site {
        Site { tool: "rm", args }
    }
    /// The removal of `list.old`, `list.kept`, `list.new` before the later
    /// unit's merge writes it.
    pub const LATER_RM_LIST_OLD: Nth = Nth {
        site: rm("*/list.old"),
        n: 2,
    };
    pub const LATER_RM_LIST_KEPT: Nth = Nth {
        site: rm("*/list.kept"),
        n: 2,
    };
    pub const LATER_RM_LIST_NEW: Nth = Nth {
        site: rm("*/list.new"),
        n: 2,
    };
    /// The later unit's read of its list before tar runs (the first `sed` on
    /// it; the second counts it, write_held).
    pub const LATER_MERGE_SED: Nth = Nth {
        site: LATER_UNIT_LIST_PATHS,
        n: 1,
    };
    /// The same read's grep: the fourth of the run, three for each unit.
    pub const LATER_MERGE_GREP: Nth = Nth {
        site: NONEMPTY_PIPED,
        n: 4,
    };
    /// The count of what the later unit's merged list names.
    pub const LATER_LEFT_SED: Nth = Nth {
        site: LATER_UNIT_LIST_PATHS,
        n: 3,
    };
    pub const LATER_LEFT_GREP: Nth = Nth {
        site: NONEMPTY_PIPED,
        n: 6,
    };
    /// The later unit's `cat` of `list.old`.
    pub const LATER_CAT_LIST_OLD: Nth = Nth {
        site: Site {
            tool: "cat",
            args: "*/list.old",
        },
        n: 3,
    };
    /// The later unit's `sort` of `list.kept`.
    pub const LATER_SORT_LIST_KEPT: Nth = Nth {
        site: Site {
            tool: "sort",
            args: "*/list.kept*",
        },
        n: 2,
    };
    /// The later unit's write of the paths its list keeps.
    pub const LATER_KEPT_PATHS: Nth = Nth {
        site: KEPT_PATHS,
        n: 3,
    };
    /// The first read of the later unit's list (a continuation under
    /// `--no-file-check`, or the merge's first).
    pub const LATER_FIRST_SED: Nth = Nth {
        site: LATER_UNIT_LIST_PATHS,
        n: 1,
    };
    /// Under `--no-file-check`, the later unit's read of its list (the fourth
    /// such grep of the run).
    pub const LATER_NFC_GREP: Nth = Nth {
        site: NONEMPTY_PIPED,
        n: 4,
    };
    /// The repair's read of its list (`--paths-from`), by sed and by grep.
    pub const REPAIR_SED: Nth = Nth {
        site: LIST_PATHS,
        n: 1,
    };
    pub const REPAIR_GREP: Nth = Nth {
        site: NONEMPTY_PIPED,
        n: 1,
    };
    /// The first append to `left.out`.
    pub const FIRST_LEFT_OUT_APPEND: Nth = Nth {
        site: LEFT_OUT_APPEND,
        n: 1,
    };
}

/// Shell tests that pick one call of a [`Site`] from the others.
pub mod when {
    /// Any call.
    pub const ALWAYS: &str = "true";
    /// The write of a list (its standard output is a file).
    pub const WRITE: &str = "[ ! -p /dev/stdout ]";
    /// The count of a list (its standard output is a pipe).
    pub const COUNT: &str = "[ -p /dev/stdout ]";
    /// The count of the paths in the slices left out, once they are listed.
    pub const LEFT_OUT_COUNT: &str = r#"[ -p /dev/stdout ] && [ -s "$TMPDIR/bad.slices" ]"#;
    /// A write of the units list once the first envelope's is in it.
    pub const LATER_ENVELOPE_WRITE: &str = r#"[ ! -p /dev/stdout ] && [ -s "$TMPDIR/units.txt" ]"#;
    /// The call on the first envelope's manifest, in each pass.
    pub const FIRST_ENVELOPE: &str = r#"m=${@: -1}; [ -f "$FAKE_TAPE/first.manifest" ] || echo "$m" >"$FAKE_TAPE/first.manifest"; [ "$m" = "$(cat "$FAKE_TAPE/first.manifest")" ]"#;
    /// The write of the front index's map, and of the seal marker's.
    pub const INDEX_MAP_WRITE: &str =
        r#"[ ! -p /dev/stdout ] && case "$*" in *index.toml) true ;; *) false ;; esac"#;
    pub const SEAL_MAP_WRITE: &str =
        r#"[ ! -p /dev/stdout ] && case "$*" in *seal.toml) true ;; *) false ;; esac"#;
    /// `resolve_paths`' write of its lists, and their count.
    pub const NAMED_WRITE: &str = r#"case "$*" in *count=1*) false ;; *) true ;; esac"#;
    pub const NAMED_COUNT: &str = r#"case "$*" in *count=1*) true ;; *) false ;; esac"#;
    /// Once the members of the slices left out are listed, the first time.
    pub const LEFT_OUT_LISTED_ONCE: &str =
        r#"[ -s "$TMPDIR/bad.slices" ] && [ ! -e "$FAKE_TAPE/awk.cut" ]"#;
}

/// What a stand-in does at the call it picked (`$real` the host's tool).
pub mod act {
    /// BusyBox after a refused write: the program runs, nothing it prints to
    /// its standard output reaches the list, and it ends 0.
    pub const LOST_WRITE: &str = "    \"$real\" \"$@\" >/dev/null\n    exit 0";

    /// The program runs whole, then the file it writes by `print >` to the
    /// output named `out` ([`super::out`]) is emptied, and it ends 0.
    pub fn lose_output(out: &str) -> String {
        format!("    \"$real\" \"$@\"\n    : >\"${out}\"\n    exit 0")
    }

    /// The same, ending with the program's own status.
    pub fn lose_output_keep_status(out: &str) -> String {
        format!("    \"$real\" \"$@\"\n    rc=$?\n    : >\"${out}\"\n    exit $rc")
    }

    /// The file written to the output named `out` is removed (between its
    /// write and its count).
    pub fn remove_output(out: &str) -> String {
        format!("    rm -f \"${out}\"")
    }

    /// The work directory's file `name` is removed.
    pub fn remove_work_file(name: &str) -> String {
        format!("    rm -f \"$TMPDIR/{name}\"")
    }
}

// ---- F1: a disk that fills ----

/// tar into `under` (`--to`) says the destination is full: it reads its
/// input, writes nothing, ends 2. tar's other calls (its version, the
/// envelopes unpacked in the work directory) are the host's.
pub fn destination_full(under: &Path) -> Fault {
    let real = host_tool("tar").unwrap();
    Fault::new(
        "destination-full",
        vec![(
            "tar",
            format!(
                "#!/bin/bash\nfor a; do case \"$a\" in --version) exec {real} \"$a\" ;; esac; done\n\
                 case \"$*\" in\n  *\"-C {under}/{work}\"*) exec {real} \"$@\" ;;\n  *\"-C {under}\"*)\n    \
                 {fire}\n    \
                 cat >/dev/null\n    echo 'tar: big.bin: Cannot write: No space left on device' >&2\n    \
                 echo 'tar: Exiting with failure status due to previous errors' >&2\n    exit 2 ;;\nesac\n\
                 exec {real} \"$@\"\n",
                real = real.display(),
                under = under.display(),
                work = work::DIR,
                fire = fire("destination-full")
            ),
        )],
    )
}

/// tar into `under` behaves as GNU tar on a disk that has just filled, where
/// the work directory is too (the default: inside `--to`): it reads its
/// input, writes nothing, says `words` and ends 2. `words_lost`: where its
/// standard error is a FILE (on that disk) the words cannot be written (they
/// go to `/dev/full`); a pipe takes them. `status_lost`: the file
/// tar's status is written to in the work directory (`tar.rc.new`, moved to
/// `tar.rc`) is left made, empty and read-only, so the status written after it
/// is lost as a full disk loses it.
pub fn destination_filling(
    under: &Path,
    words: &str,
    status_lost: bool,
    words_lost: bool,
) -> Fault {
    let real = host_tool("tar").unwrap();
    let full = if words_lost {
        "    if [ -f /proc/$$/fd/2 ]; then exec 2>/dev/full; fi\n"
    } else {
        ""
    };
    let lose = if status_lost {
        "  : >\"$TMPDIR/tar.rc.new\"; chmod 444 \"$TMPDIR/tar.rc.new\"\n"
    } else {
        ""
    };
    Fault::new(
        "destination-filling",
        vec![(
            "tar",
            format!(
                "#!/bin/bash\nfor a; do case \"$a\" in --version) exec {real} \"$a\" ;; esac; done\n\
                 case \"$*\" in\n  *\"-C {under}/{work}\"*) exec {real} \"$@\" ;;\n  *\"-C {under}\"*)\n    \
                 {fire}\n    \
                 cat >/dev/null\n{full}    \
                 printf '%b\\n' {words:?} >&2 2>/dev/null\n{lose}    exit 2 ;;\nesac\n\
                 exec {real} \"$@\"\n",
                real = real.display(),
                under = under.display(),
                work = work::DIR,
                fire = fire("destination-filling")
            ),
        )],
    )
}

/// The work directory fills as a tape file is copied into it (`head -c` of
/// the file's size): the copy of the file of `size` bytes, or with `None`
/// of any file of five digits of bytes or more.
pub fn tape_copy_full(size: Option<usize>) -> Fault {
    let real = host_tool("head").unwrap();
    let pattern = match size {
        Some(n) => format!("\"-c {n}\""),
        None => "\"-c \"[0-9][0-9][0-9][0-9][0-9]*".to_string(),
    };
    Fault::new(
        "tape-copy-full",
        vec![(
            "head",
            format!(
                "#!/bin/bash\ncase \"$*\" in\n  {pattern})\n    {fire}\n    cat >/dev/null\n    echo \"head: error writing 'standard output': No space left on device\" >&2\n    exit 1 ;;\nesac\nexec {real} \"$@\"\n",
                fire = fire("tape-copy-full"),
                real = real.display()
            ),
        )],
    )
}

/// A work file's write by `tee` meets a full disk: it reads its input,
/// writes nothing, says so, ends 1. `file` is one of [`work::PLAIN_CUT`],
/// [`work::READ_AHEAD`].
pub fn copy_full(file: &str) -> Fault {
    let real = host_tool("tee").unwrap();
    Fault::new(
        "copy-full",
        vec![(
            "tee",
            format!(
                "#!/bin/bash\ncase \"$1\" in\n  *{file}) ;;\n  *) exec {real} \"$@\" ;;\nesac\n{fire}\ncat >/dev/null\necho \"tee: $1: No space left on device\" >&2\nexit 1\n",
                fire = fire("copy-full"),
                real = real.display()
            ),
        )],
    )
}

/// `tee`'s copy into the work file `file` is cut to its first 1000 bytes
/// while every byte is passed on, as a disk that fills mid-file leaves GNU
/// tee doing. `loud`: it says so as a full disk does and ends 1; silent, it
/// ends 0. It leaves `tee.cut` in `$FAKE_TAPE` when it cut a copy.
pub fn copy_cut_short(file: &str, loud: bool) -> Fault {
    let real = host_tool("tee").unwrap();
    let end = if loud {
        "echo \"tee: $1: No space left on device\" >&2\nexit 1"
    } else {
        "exit 0"
    };
    Fault::new(
        "copy-cut-short",
        vec![(
            "tee",
            format!(
                "#!/bin/bash\ncase \"$1\" in\n  *{file}) ;;\n  *) exec {real} \"$@\" ;;\nesac\n{fire}\n: >\"$FAKE_TAPE/tee.cut\"\ncat >\"$FAKE_TAPE/tee.all\"\nhead -c 1000 \"$FAKE_TAPE/tee.all\" >\"$1\"\ncat \"$FAKE_TAPE/tee.all\"\nrm -f \"$FAKE_TAPE/tee.all\"\n{end}\n",
                fire = fire("copy-cut-short"),
                real = real.display()
            ),
        )],
    )
}

/// The plain cut's write is refused part way as too large: the copy keeps
/// its first 100 bytes, `tee` says "File too large" and ends 1.
pub fn plain_cut_too_large() -> Fault {
    let real = host_tool("tee").unwrap();
    Fault::new(
        "plain-cut-too-large",
        vec![(
            "tee",
            format!(
                "#!/bin/bash\n\
                 case \"${{1:-}}\" in\n\
                 */{file})\n\
                   {fire}\n\
                   \"{real}\" \"$1.whole\" || exit 1\n\
                   head -c 100 \"$1.whole\" >\"$1\"\n\
                   echo \"tee: $1: File too large\" >&2\n\
                   exit 1\n\
                   ;;\n\
                 esac\n\
                 exec \"{real}\" \"$@\"\n",
                file = work::PLAIN_CUT,
                fire = fire("plain-cut-too-large"),
                real = real.display()
            ),
        )],
    )
}

/// A write into the work directory that the full disk refuses before tar
/// ever runs (`tr` making File 0's text): `tr` fails as a full disk does,
/// and from then on `df` says 0 KiB free.
pub fn disk_full_making_text() -> Fault {
    let real_tr = host_tool("tr").unwrap();
    let real_df = host_tool("df").unwrap();
    Fault::new(
        "disk-full-making-text",
        vec![
            (
                "tr",
                format!(
                    "#!/bin/bash\ncase \"$1 $2\" in\n  '-d \\0')\n    {fire}\n    cat >/dev/null\n    : >\"$FAKE_TAPE/full\"\n    \
                     echo 'tr: write error: No space left on device' >&2\n    exit 1 ;;\nesac\nexec {} \"$@\"\n",
                    real_tr.display(),
                    fire = fire("disk-full-making-text")
                ),
            ),
            (
                "df",
                format!(
                    "#!/bin/bash\nif [ -e \"$FAKE_TAPE/full\" ]; then {real} \"$@\" | awk 'NR == 2 {{ $4 = 0 }} {{ print }}'; exit 0; fi\nexec {real} \"$@\"\n",
                    real = real_df.display()
                ),
            ),
        ],
    )
}

/// The disk of the slice files: only what the restore has put there counts
/// (the slice files in the work directory and, with `work` unset, the files
/// restored under `dest`); until the envelopes are unpacked it has room to
/// spare. `df` reports `phys` and one tape block more (the script's margin);
/// `tee` holds the disk to `phys`: a slice file that leaves more than that in
/// use fails as a full disk does (and is noted in `$FAKE_TAPE/overfull`).
/// With `work` set, the work directory under it is that disk, and every
/// other path has room to spare. It acts each time `df` sizes that disk.
pub fn slice_disk(dest: &Path, work: Option<&Path>, phys: u64) -> Fault {
    let root = work.unwrap_or(dest).display().to_string();
    let wd = work::DIR;
    let files = if work.is_some() {
        String::new()
    } else {
        format!(
            "  f=$(find \"{d}\" -path '*/{wd}*' -prune -o -type f -printf '%s\\n' 2>/dev/null | awk '{{ s += $1 }} END {{ printf \"%d\", s }}')\n  s=$((s + f))\n",
            d = dest.display()
        )
    };
    let used = format!(
        "used() {{\n  s=$(find \"{root}\" -path '*/{wd}*/slice.*' -type f -printf '%s\\n' 2>/dev/null | awk '{{ s += $1 }} END {{ printf \"%d\", s }}')\n{files}  echo \"$s\"\n}}\n"
    );
    let fire = fire("slice-disk");
    let real = host_tool("tee").unwrap();
    Fault::new(
        "slice-disk",
        vec![
            (
                "df",
                format!(
                    "#!/bin/bash\n{used}for a; do last=$a; done\navail=999999999\ndev=/dev/other\ncase \"$last\" in\n  {root}*)\n    dev=/dev/slices\n    if [ -n \"$(find \"{root}\" -path '*/{wd}*/env.*' -print -quit 2>/dev/null)\" ]; then\n      {fire}\n      avail=$(( ({phys} + 524288 - $(used)) / 1024 ))\n    fi ;;\nesac\necho 'Filesystem 1024-blocks Used Available Capacity Mounted on'\necho \"$dev 999999999 0 $avail 0% /\"\n"
                ),
            ),
            (
                "tee",
                format!(
                    "#!/bin/bash\n{used}case \"$1\" in\n  *slice.*) ;;\n  *) exec {real} \"$@\" ;;\nesac\nrc=0\n{real} \"$@\" || rc=$?\n[ \"$rc\" = 0 ] || exit \"$rc\"\nu=$(used)\nif [ \"$u\" -gt {phys} ]; then\n  echo \"$1 $u\" >>\"$FAKE_TAPE/overfull\"\n  echo \"tee: $1: No space left on device\" >&2\n  exit 1\nfi\n",
                    real = real.display()
                ),
            ),
        ],
    )
}

// ---- F2: a slice's decryption ----

/// `age` on a slice (its input is the work directory's copy of one) runs
/// `body`, with the stand-in `age` as `$REAL`; on every other file it is the
/// stand-in.
pub fn on_slice_decrypt(body: &str) -> Fault {
    Fault::new(
        "slice-decrypt",
        vec![(
            "age",
            format!(
                "#!/bin/bash\nREAL={real}\ncase \"$(ls -l /proc/$$/fd/0 2>/dev/null)\" in\n  *{slice}) ;;\n  *) exec \"$REAL\" \"$@\" ;;\nesac\n{fire}\n{body}\n",
                real = heir_age_binary().display(),
                slice = work::SLICE,
                fire = fire("slice-decrypt")
            ),
        )],
    )
}

/// `age` on a slice appends `age-start <time>` and `age-end <time>` to
/// `$FAKE_TAPE/events` around its decryption, sleeping `nap` seconds first;
/// with `fail_at` Some(n), the n-th slice's decryption fails instead
/// ("the slice broke", no nap).
pub fn logged_decrypt(nap: &str, fail_at: Option<usize>) -> Fault {
    let real = heir_age_binary();
    let fire = fire("logged-decrypt");
    let body = match fail_at {
        None => format!(
            "#!/bin/bash\ncase \"$(ls -l /proc/$$/fd/0 2>/dev/null)\" in\n  *{slice}) ;;\n  *) exec {real} \"$@\" ;;\nesac\n{fire}\necho \"age-start $(date +%s.%N)\" >>\"$FAKE_TAPE/events\"\nsleep {nap}\nrc=0\n{real} \"$@\" || rc=$?\necho \"age-end $(date +%s.%N)\" >>\"$FAKE_TAPE/events\"\nexit $rc\n",
            slice = work::SLICE,
            real = real.display()
        ),
        Some(n) => format!(
            "#!/bin/bash\ncase \"$(ls -l /proc/$$/fd/0 2>/dev/null)\" in\n  *{slice}) ;;\n  *) exec {real} \"$@\" ;;\nesac\n{fire}\nn=$(cat \"$FAKE_TAPE/age.n\" 2>/dev/null || echo 0)\nn=$((n + 1))\necho \"$n\" >\"$FAKE_TAPE/age.n\"\necho \"age-start $(date +%s.%N)\" >>\"$FAKE_TAPE/events\"\nif [ \"$n\" = {n} ]; then\n  cat >/dev/null\n  echo 'age: error: the slice broke' >&2\n  echo \"age-end $(date +%s.%N)\" >>\"$FAKE_TAPE/events\"\n  exit 1\nfi\nrc=0\n{real} \"$@\" || rc=$?\necho \"age-end $(date +%s.%N)\" >>\"$FAKE_TAPE/events\"\nexit $rc\n",
            slice = work::SLICE,
            real = real.display()
        ),
    };
    Fault::new("logged-decrypt", vec![("age", body)])
}

impl Heir {
    /// A `dd` and an `age` that append to `state/events`, each line whole and
    /// in the order it happens: `dd <tape file> <time> <pid>` as each read
    /// begins (the stand-in `dd` then runs in that same process), and
    /// `age-start <time>` / `age-end <time>` around each slice's decryption
    /// (never an envelope's). `age` sleeps `nap` seconds on a slice, so a
    /// read begun while it decrypts lands between its two lines.
    pub fn log_reads_and_decrypts(&self, nap: &str) -> Fault {
        let bin = self.bin();
        std::fs::rename(bin.join("dd"), bin.join("dd.fake")).unwrap();
        self.put_tool(
            "dd",
            "#!/bin/sh\necho \"dd $(cat \"$FAKE_TAPE/pos\") $(date +%s.%N) $$\" >>\"$FAKE_TAPE/events\"\nexec \"$(dirname \"$0\")/dd.fake\" \"$@\"\n",
        );
        let f = logged_decrypt(nap, None);
        self.inject(&f);
        f
    }
}

// ---- F3: one call of a tool, picked by its arguments ----

/// `stat` says the file system of every path is of kind `hex` (what
/// `stat -f -c %t` prints: 4d44 FAT, 2011bab0 exFAT, 5346544e NTFS, 65735546
/// FUSE); its other calls are the host's.
pub fn filesystem_kind(hex: &str) -> Fault {
    let real = host_tool("stat").unwrap();
    Fault::new(
        "filesystem-kind",
        vec![(
            "stat",
            format!(
                "#!/bin/bash\ncase \"$*\" in\n  \"-f -c %t -- \"*) {fire}; echo {hex}; exit 0 ;;\nesac\nexec {real} \"$@\"\n",
                fire = fire("filesystem-kind"),
                real = real.display()
            ),
        )],
    )
}

/// tar into `under` makes no symbolic link, and says so as GNU tar says it
/// on FAT, ending 2; its other calls are the host's.
pub fn linkless_destination(under: &Path) -> Fault {
    let real = host_tool("tar").unwrap();
    Fault::new(
        "linkless-destination",
        vec![(
            "tar",
            format!(
                "#!/bin/bash\nfor a; do case \"$a\" in --version) exec {real} \"$a\" ;; esac; done\n\
                 case \"$*\" in\n  *\"-C {under}/{work}\"*) exec {real} \"$@\" ;;\n  *\"-C {under}\"*)\n    \
                 {fire}\n    \
                 {real} \"$@\" || true\n    \
                 find {under} -path '*/{work}*' -prune -o -type l -exec rm -f {{}} +\n    \
                 echo 'tar: ./a-symlink: Cannot create symlink: Operation not permitted' >&2\n    \
                 echo 'tar: Exiting with failure status due to previous errors' >&2\n    exit 2 ;;\nesac\n\
                 exec {real} \"$@\"\n",
                real = real.display(),
                under = under.display(),
                work = work::DIR,
                fire = fire("linkless-destination")
            ),
        )],
    )
}

/// tar's restore into a destination refuses to change ownership (tar's
/// words, its status 2) after it restored every file whole.
pub fn destination_refuses_ownership() -> Fault {
    let real = host_tool("tar").unwrap();
    Fault::new(
        "destination-refuses-ownership",
        vec![(
            "tar",
            format!(
                "#!/bin/bash\n\"{}\" \"$@\"\nrc=$?\ncase \" $* \" in\n  *\" -C \"*\" --numeric-owner \"*)\n    {fire}\n    echo 'tar: ./x: Cannot change ownership to uid 0: Operation not permitted' >&2\n    exit 2 ;;\nesac\nexit $rc\n",
                real.display(),
                fire = fire("destination-refuses-ownership")
            ),
        )],
    )
}

/// The call of `site` for which `when` holds runs `body` (it writes the
/// tool's name to `$FAKE_TAPE/acted` first); every other call is the host's
/// tool, `$real` in `body`.
pub fn when_called(site: Site, when: &str, body: &str) -> Fault {
    let tool = site.tool;
    let name = format!("when.{tool}");
    let f = fire(&name);
    Fault::new(
        name,
        vec![(
            tool,
            format!(
                r#"#!/bin/bash
real="{real}"
case "$*" in
{args})
  if {when}; then
    {f}
    echo {tool} >>"$FAKE_TAPE/acted"
{body}
  fi ;;
esac
exec "$real" "$@"
"#,
                real = host_tool(tool).unwrap().display(),
                args = site.args
            ),
        )],
    )
}

/// The call of `site` that `when` picks has its writes to files refused, as
/// BusyBox does on a full disk: BusyBox's own tool under `ulimit -f 0`
/// (SIGXFSZ ignored; it ends 0) where the host has busybox, else `emulate`
/// (most often [`act::LOST_WRITE`]), which loses the writes and ends 0 too.
pub fn refused(site: Site, when: &str, emulate: &str) -> Fault {
    let body = match host_tool("busybox") {
        Some(bb) => format!(
            "    trap '' XFSZ\n    ulimit -f 0\n    exec \"{}\" {} \"$@\"",
            bb.display(),
            site.tool
        ),
        None => emulate.to_string(),
    };
    when_called(site, when, &body)
}

/// BusyBox awk for every call (where the host has busybox), with the writes
/// to files of the write of `site` refused (`ulimit -f 0`, SIGXFSZ ignored).
pub fn busybox_awk_refusing(bb: &Path, site: Site) -> Fault {
    let f = fire("busybox-refusing");
    Fault::new(
        "busybox-refusing",
        vec![(
            "awk",
            format!(
                r#"#!/bin/bash
case "$*" in
{args})
  if [ ! -p /dev/stdout ]; then {f}; echo awk >>"$FAKE_TAPE/acted"; trap '' XFSZ; ulimit -f 0; fi ;;
esac
exec "{}" awk "$@"
"#,
                bb.display(),
                args = site.args
            ),
        )],
    )
}

/// Every call of `site` sleeps 3 s, the first time alone, before it runs.
pub fn slow_once(site: Site) -> Fault {
    let f = fire("slow-once");
    Fault::new(
        "slow-once",
        vec![(
            site.tool,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n{args}) if [ ! -e \"$FAKE_TAPE/awk.slow\" ]; then {f}; : >\"$FAKE_TAPE/awk.slow\"; sleep 3; fi ;;\nesac\nexec \"{}\" \"$@\"\n",
                host_tool(site.tool).unwrap().display(),
                args = site.args
            ),
        )],
    )
}

// ---- F4: a list the script writes in its work directory ----

/// The `n`-th call of the site runs `body` first (`$S` the state directory,
/// `$w` the work directory, the script's TMPDIR) and writes the tool's name
/// to `$S/acted`; every call then runs the host's tool, unless `body` ended
/// it.
pub fn nth_call(nth: Nth, body: &str) -> Fault {
    let tool = nth.site.tool;
    let real = host_tool(tool).unwrap();
    let name = format!("nth.{tool}");
    let f = fire(&name);
    Fault::new(
        name,
        vec![(
            tool,
            format!(
                r#"#!/bin/bash
case "$*" in
{args})
  S=$FAKE_TAPE
  w=$TMPDIR
  c=0
  [ ! -f "$S/{tool}.count" ] || read -r c <"$S/{tool}.count"
  c=$((c + 1))
  echo "$c" >"$S/{tool}.count"
  if [ "$c" -eq {n} ]; then
    {f}
    echo {tool} >>"$S/acted"
{body}
  fi ;;
esac
exec "{real}" "$@"
"#,
                args = nth.site.args,
                n = nth.n,
                real = real.display()
            ),
        )],
    )
}

/// While `$FAKE_TAPE/<tool>.armed` is there, a call of `site` runs `body`
/// (and notes `acted`); else it runs the host's.
pub fn armed(site: Site, body: &str) -> Fault {
    armed_on(site.tool, site.args, body)
}

fn armed_on(tool: &'static str, args: &str, body: &str) -> Fault {
    let real = host_tool(tool).unwrap();
    let name = format!("armed.{tool}");
    let f = fire(&name);
    Fault::new(
        name,
        vec![(
            tool,
            format!(
                r#"#!/bin/bash
if [ -e "$FAKE_TAPE/{tool}.armed" ]; then
  case "$*" in
  {args})
    {f}
    echo {tool} >>"$FAKE_TAPE/acted"
{body}
    ;;
  esac
fi
exec "{real}" "$@"
"#,
                real = real.display()
            ),
        )],
    )
}

/// An `rm` that, armed, cannot remove the work file `name`: it ends 1 and
/// the file stays, as where the directory or the file system refuses.
pub fn refusing_rm(name: &str) -> Fault {
    armed_on("rm", &format!("*/{name}"), "    exit 1")
}

/// An awk whose call of `site`, while `armed` (shell text) holds, runs the
/// host's into a file, writes all of that output but the end of its last
/// line (it keeps `keep` bytes of that line, a shell expression in its length
/// `L` with the newline: less than `L`, so the cut falls inside the last row
/// and its newline is lost), writes `status` to `acted`, and ends `status`:
/// 137 as an awk killed (KILL), 153 as one killed by a file-size limit
/// (SIGXFSZ), 134 as mawk 1.3.4's abort on a failed write, 0 as BusyBox awk
/// after one.
pub fn cut_last_row(site: Site, armed: &str, acted: &str, keep: &str, status: i32) -> Fault {
    let real = host_tool("awk").unwrap();
    let f = fire("cut-last-row");
    Fault::new(
        "cut-last-row",
        vec![(
            "awk",
            format!(
                r#"#!/bin/bash
case "$*" in
{args})
  if {armed}; then
    {f}
    t="{acted}.full"
    "{real}" "$@" >"$t"
    n=$(wc -c <"$t")
    L=$(tail -n 1 "$t" | wc -c)
    head -c $((n - L + {keep})) "$t"
    echo {status} >"{acted}"
    exit {status}
  fi ;;
esac
exec "{real}" "$@"
"#,
                args = site.args,
                real = real.display()
            ),
        )],
    )
}

/// An awk for a continuation of the twins into `to`: when the continuation
/// lists a unit's other rows and `listed.paths` is already in the work
/// directory (the later unit's turn: the earlier one wrote it), it runs
/// `act`, `$w` the work directory, then the host's awk.
pub fn continuing(to: &Path, act: &str) -> Fault {
    let f = fire("continuing");
    Fault::new(
        "continuing",
        vec![(
            "awk",
            format!(
                r#"#!/bin/bash
case "$*" in
{args})
  for w in "{to}"/{wd}.*; do
    if [ -f "$w/{listed}" ] && [ ! -e "$FAKE_TAPE/continued" ]; then
      {f}
      : >"$FAKE_TAPE/continued"
{act}
    fi
  done ;;
esac
exec "{real}" "$@"
"#,
                args = site::OTHER_ROWS.args,
                to = to.display(),
                wd = work::DIR,
                listed = work::LISTED_PATHS,
                real = host_tool("awk").unwrap().display()
            ),
        )],
    )
}

/// A `tr` that, the first time it runs with the script's work directory as
/// its TMPDIR (before `--paths-from` is read), leaves an empty `want.paths`
/// there, readable but not writable, and says whether that bit.
pub fn want_paths_planted() -> Fault {
    let f = fire("want-paths-planted");
    Fault::new(
        "want-paths-planted",
        vec![(
            "tr",
            format!(
                r#"#!/bin/bash
S=$FAKE_TAPE
case $TMPDIR in
*/{wd}.*)
  if [ ! -e "$S/planted" ]; then
    {f}
    : >"$S/planted"
    : >"$TMPDIR/{want}"
    chmod 444 "$TMPDIR/{want}"
    if ( : >>"$TMPDIR/{want}" ) 2>/dev/null; then echo {want} >>"$S/no-bite"; else echo tr >>"$S/acted"; fi
  fi ;;
esac
exec "{}" "$@"
"#,
                host_tool("tr").unwrap().display(),
                wd = work::DIR,
                want = work::WANT_PATHS
            ),
        )],
    )
}

/// `absent.slices` made readable but not writable at the first test of a
/// slice against it, and writable again at the next.
pub fn absent_slices_locked_once() -> Fault {
    let real = host_tool("grep").unwrap();
    let f = fire("absent-slices-locked");
    Fault::new(
        "absent-slices-locked",
        vec![(
            "grep",
            format!(
                r#"#!/bin/bash
case "$*" in
{args})
  S=$FAKE_TAPE
  w=$TMPDIR
  c=0
  [ ! -f "$S/grep.count" ] || read -r c <"$S/grep.count"
  c=$((c + 1))
  echo "$c" >"$S/grep.count"
  if [ "$c" -eq 1 ]; then
    {f}
{lock}
  else
    chmod 644 "$w/{absent}"
  fi ;;
esac
exec "{real}" "$@"
"#,
                args = site::ABSENT_SLICES_TEST.args,
                lock = unwritable(&[work::ABSENT_SLICES]),
                absent = work::ABSENT_SLICES,
                real = real.display()
            ),
        )],
    )
}

/// From the first `sha256sum -c` after `$FAKE_TAPE/midhash.flag` is made
/// (by an act of [`later_unit_tar`]), every file of the work directory and
/// the directory itself are read-only, as a file system gone read-only.
pub fn work_dir_read_only_while_hashing() -> Fault {
    let real = host_tool("sha256sum").unwrap();
    let f = fire("read-only-while-hashing");
    Fault::new(
        "read-only-while-hashing",
        vec![(
            "sha256sum",
            format!(
                r#"#!/bin/bash
case " $* " in
*" -c "*)
  if [ -e "$FAKE_TAPE/midhash.flag" ]; then
    {f}
    rm -f "$FAKE_TAPE/midhash.flag"
    list=${{@: -1}}
    w=$(dirname "$list")
    chmod 444 "$w"/*
    chmod 555 "$w"
    if ( : >"$w/bite.probe" ) 2>/dev/null; then echo w >>"$FAKE_TAPE/no-bite"; else echo "$list" >>"$FAKE_TAPE/acted"; fi
  fi ;;
esac
exec "{}" "$@"
"#,
                real.display()
            ),
        )],
    )
}

/// After `$FAKE_TAPE/ro.flag` is made, the work directory is made read-only
/// as the script lists the members of the slices left out.
pub fn work_dir_read_only_listing_left_out() -> Fault {
    let real = host_tool("awk").unwrap();
    let f = fire("read-only-listing-left-out");
    Fault::new(
        "read-only-listing-left-out",
        vec![(
            "awk",
            format!(
                r#"#!/bin/bash
case "$*" in
{args})
  if [ -e "$FAKE_TAPE/ro.flag" ]; then
    {f}
    rm -f "$FAKE_TAPE/ro.flag"
    w=$(dirname "${{@: -2:1}}")
    chmod 555 "$w"
    if ( : >"$w/bite.probe" ) 2>/dev/null; then echo w >>"$FAKE_TAPE/no-bite"; else echo "$w" >>"$FAKE_TAPE/acted"; fi
  fi ;;
esac
exec "{}" "$@"
"#,
                real.display(),
                args = site::LEFT_OUT_MEMBERS.args
            ),
        )],
    )
}

/// While `$FAKE_TAPE/ro.armed` is there, the work directory is made
/// read-only as the script reports the slices left out.
pub fn work_dir_read_only_reporting_left_out() -> Fault {
    let f = fire("read-only-reporting-left-out");
    Fault::new(
        "read-only-reporting-left-out",
        vec![(
            "awk",
            format!(
                r#"#!/bin/bash
case "$*" in
{args})
  if [ -e "$FAKE_TAPE/ro.armed" ]; then
    {f}
    rm -f "$FAKE_TAPE/ro.armed"
    w=$(dirname "${{@: -1}}")
    chmod 555 "$w"
    if ( : >"$w/bite.probe" ) 2>/dev/null; then echo w >>"$FAKE_TAPE/no-bite"; else echo "$w" >>"$FAKE_TAPE/acted"; fi
  fi ;;
esac
exec "{}" "$@"
"#,
                host_tool("awk").unwrap().display(),
                args = site::LEFT_OUT_REPORT.args
            ),
        )],
    )
}

// ---- the acts run in each work directory after a unit's tar ----

/// Shell text that makes each of `names` (work files left by the earlier
/// unit) readable but not writable, and says whether that bit (`$w` the
/// work directory, `$S` the state directory).
pub fn unwritable(names: &[&str]) -> String {
    format!(
        r#"    for l in {}; do
      if [ -f "$w/$l" ]; then
        chmod 444 "$w/$l"
        if ( : >>"$w/$l" ) 2>/dev/null; then echo "$l" >>"$S/no-bite"; else echo "$l" >>"$S/acted"; fi
      else
        echo "$l" >>"$S/missing"
      fi
    done"#,
        names.join(" ")
    )
}

/// Shell text that plants each of the split check's `files` (names of
/// [`work::CHECK_PIECE_FAMILIES`]) with contents that would pass (the rows
/// and OK lines of a file whose sha256 is `empty`'s, eight of each) and
/// makes it readable but not writable, saying whether that bit.
pub fn check_pieces_planted(files: &str, empty: &str) -> String {
    format!(
        r#"    for f in {files}; do
      case $f in
      check.fast.*) for i in 1 2 3 4 5 6 7 8; do echo "{empty}  ./empty"; done >"$w/$f" ;;
      check.out.*) for i in 1 2 3 4 5 6 7 8; do echo "./empty: OK"; done >"$w/$f" ;;
      check.rc.*) echo 0 >"$w/$f" ;;
      check.piece) for i in 1 2 3 4 1 2 3 4; do echo "$i"; done >"$w/$f" ;;
      check.size) for i in 1 2 3 4 5 6 7 8; do echo 0; done >"$w/$f" ;;
      esac
      chmod 444 "$w/$f"
      if ( : >>"$w/$f" ) 2>/dev/null; then echo "$f" >>"$S/no-bite"; else echo "$f" >>"$S/acted"; fi
    done"#
    )
}

/// Shell text that puts a dangling symbolic link named `name` in the work
/// directory, pointing at `$S/<target>` (outside it), then runs `then`.
pub fn dangling_link(name: &str, target: &str, then: &str) -> String {
    format!("    rm -f \"$w/{name}\"; ln -s \"$S/{target}\" \"$w/{name}\"{then}")
}

/// A tar stand-in: the real tar runs, and when it restored the later unit
/// (`-C <to>/bravo-unit`) it damages `victim` (bytes added) and runs `act`,
/// shell text with `$w` each work directory beside the unit's directory and
/// `$S` the state directory. `act` writes `$S/acted` when it did what it
/// should and `$S/no-bite` when a permission it set did not bite.
pub fn later_unit_tar(victim: &str, act: &str) -> Fault {
    let real = host_tool("tar").unwrap();
    let f = fire("later-unit-tar");
    Fault::new(
        "later-unit-tar",
        vec![(
            "tar",
            format!(
                r#"#!/bin/bash
dest=""
args=("$@")
for ((i = 0; i < ${{#args[@]}}; i++)); do
  if [ "${{args[$i]}}" = -C ]; then dest=${{args[$((i + 1))]}}; fi
done
"{real}" "$@"
rc=$?
case $dest in
*/{unit})
  S=$FAKE_TAPE
  {f}
  chmod u+w "$dest/{victim}" && echo damaged >>"$dest/{victim}"
  for w in "$(dirname "$dest")"/{wd}.*; do
    : "$w"
{act}
  done ;;
esac
exit $rc
"#,
                real = real.display(),
                unit = UNIT_B,
                wd = work::DIR,
            ),
        )],
    )
}

/// A tar stand-in: the real tar runs; for each unit it restored (`-C
/// <to>/<unit>`, `first` or the later unit), the files of `damage` named
/// under that unit get bytes added; after the later unit, `act` runs as
/// [`later_unit_tar`]'s does.
pub fn units_tar(first: &str, damage: &[(&str, &str)], act: &str) -> Fault {
    let real = host_tool("tar").unwrap();
    let hurt = |unit: &str| {
        damage
            .iter()
            .filter(|(u, _)| *u == unit)
            .map(|(_, p)| format!("  chmod u+w \"$dest/{p}\" && echo damaged >>\"$dest/{p}\"\n"))
            .collect::<String>()
    };
    let f = fire("units-tar");
    Fault::new(
        "units-tar",
        vec![(
            "tar",
            format!(
                r#"#!/bin/bash
dest=""
args=("$@")
for ((i = 0; i < ${{#args[@]}}; i++)); do
  if [ "${{args[$i]}}" = -C ]; then dest=${{args[$((i + 1))]}}; fi
done
"{real}" "$@"
rc=$?
S=$FAKE_TAPE
case $dest in
*/{a})
{hurt_a}  ;;
*/{b})
  {f}
{hurt_b}  for w in "$(dirname "$dest")"/{wd}.*; do
    : "$w"
{act}
  done ;;
esac
exit $rc
"#,
                real = real.display(),
                a = first,
                b = UNIT_B,
                hurt_a = hurt(first),
                hurt_b = hurt(UNIT_B),
                wd = work::DIR,
            ),
        )],
    )
}

// ---- F5: the work directory cannot be removed ----

/// `rm` of the work directory, while the script holds a file in it open
/// (fd 8), leaves it as NFS does: the held file renamed `.nfs0001`, the rest
/// removed, "Directory not empty", status 1.
pub fn work_dir_held_open() -> Fault {
    let real = host_tool("rm").unwrap();
    let f = fire("work-dir-held-open");
    Fault::new(
        "work-dir-held-open",
        vec![(
            "rm",
            format!(
                "#!/bin/bash\n\
                 for a; do\n\
                   case ${{a##*/}} in\n\
                   {wd}.*)\n\
                     if [ -d \"$a\" ] && [ -e /proc/self/fd/8 ]; then\n\
                       {f}\n\
                       [ ! -e \"$a/.mtime.ref\" ] || mv \"$a/.mtime.ref\" \"$a/.nfs0001\"\n\
                       find \"$a\" -mindepth 1 -maxdepth 1 ! -name .nfs0001 -exec \"{real}\" -rf {{}} +\n\
                       echo \"rm: cannot remove '$a': Directory not empty\" >&2\n\
                       exit 1\n\
                     fi\n\
                     ;;\n\
                   esac\n\
                 done\n\
                 exec \"{real}\" \"$@\"\n",
                wd = work::DIR,
                real = real.display()
            ),
        )],
    )
}

/// `rm` of the work directory is refused ("Operation not permitted").
pub fn work_dir_unremovable() -> Fault {
    let real = host_tool("rm").unwrap();
    let f = fire("work-dir-unremovable");
    Fault::new(
        "work-dir-unremovable",
        vec![(
            "rm",
            format!(
                "#!/bin/bash\n\
                 for a; do\n\
                   case ${{a##*/}} in\n\
                   {wd}.*) {f}; echo \"rm: cannot remove '$a': Operation not permitted\" >&2; exit 1 ;;\n\
                   esac\n\
                 done\n\
                 exec \"{}\" \"$@\"\n",
                real.display(),
                wd = work::DIR
            ),
        )],
    )
}

// ---- a slow read, held until the test releases it (#636) ----

/// A read of tape file `file` that begins and then HOLDS until the test
/// releases it ([`HeldRead::release`]), at most 60 s: the stand-in `dd`
/// writes `dd.slow` (and its mark) as the read begins, then waits on a
/// `sleep` it can be released from. A test that signals the run in the
/// middle of the read releases it after the signal, so the signal can never
/// land after the read has ended (#636: a timed read let a late signal find
/// the run in its cleanup, or gone).
pub struct HeldRead {
    spec: String,
}

/// The adapter's mark (`FAKE_DD` writes it in its hold).
pub const HELD_READ: &str = "held-read";

pub fn held_read(file: usize) -> HeldRead {
    HeldRead {
        spec: format!("{file}:0"),
    }
}

impl HeldRead {
    /// The environment that makes the read held.
    pub fn env(&self) -> Vec<(&'static str, &str)> {
        vec![("FAKE_DD_SLOW", self.spec.as_str()), ("FAKE_DD_HOLD", "1")]
    }

    /// Wait (at most 60 s) until the read has begun and holds.
    pub fn wait(&self, h: &Heir, r: &mut super::Running) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !h.root.path().join("state/dd.slow").exists() {
            assert!(
                std::time::Instant::now() < until && r.try_wait().is_none(),
                "the held read never began: {}",
                r.text()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            h.fired(HELD_READ) > 0,
            "the read began but did not hold: {}",
            r.text()
        );
    }

    /// Let the read go on: its `sleep` is ended. Where a signal has already
    /// ended the read (its `dd` gone, or a zombie), there is nothing to let go.
    pub fn release(&self, h: &Heir) {
        let Ok(pid) = std::fs::read_to_string(h.root.path().join("state/dd.hold")) else {
            return;
        };
        let pid = pid.trim().to_string();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let state = stat
                .rsplit(')')
                .next()
                .unwrap_or("")
                .trim_start()
                .chars()
                .next();
            if state.is_none() || state == Some('Z') {
                return;
            }
            let kids = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
                .unwrap_or_default();
            if !kids.trim().is_empty() {
                for kid in kids.split_whitespace() {
                    let _ = std::process::Command::new("kill")
                        .arg(kid)
                        .stderr(std::process::Stdio::null())
                        .status();
                }
                return;
            }
            if std::time::Instant::now() > until {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
