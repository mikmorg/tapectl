# tapectl

**Long-term, encrypted, multi-tenant archiving to LTO tape — built so the tapes can be
read back decades later, by someone else, without tapectl.**

tapectl turns directories into encrypted archives (a `tar` stream, cut into slices, + `age`), plans each tape
before writing it, writes it in one verified session, and keeps a catalog of what is
where: which files, which version, which cartridge, on which shelf, in how many
copies. Every tape carries its own recovery instructions, so the data outlives the
software, the database and the machine that wrote it.

```mermaid
flowchart LR
    D["/media/family/photos/2019-italy<br/>(a unit)"] -->|snapshot create| S[Snapshot<br/>what exists, fast]
    S -->|stage create| G["Staging<br/>tar + sha256 → cut, compress, age encrypt, in one pass"]
    G -->|volume write| T1[("Tape L6-0001<br/>home shelf")]
    G -->|volume write| T2[("Tape L6-0002<br/>offsite")]
    T1 & T2 -->|audit| A{{copies, places,<br/>verification age}}
```

## Found this from a tape?

You do not need this repository to get the data back.

- **Start with the tape.** File 0 says how to read File 1, a complete recovery guide
  written for a person or an AI assistant. File 2 is `RESTORE.sh`, which restores with
  `mt`, `dd`, `age` (1.3 or later for a tape of 2.2.0 or later), `tar` and a few
  standard tools. Neither needs tapectl.
- **If you have the Heir Kit**, its `tapectl-X.Y.Z` file is a ready-built copy of the
  program, for Linux on the machine type the cover sheet names. Check it against the
  sha256 on the sheet. It saves you a build.
- **To build tapectl**, check out the release that File 0's `tapectl_version` names
  (`git checkout vX.Y.Z`), or a newer one. The documents on `master` describe the newest
  release.
- **The heir's page** is [Keys and recovery, "For the heir"](docs/keys-and-recovery.md#for-the-heir-no-tapectl-no-catalog).
  Its [runbook B](docs/keys-and-recovery.md#b-a-tenant-holding-only-their-key-files-and-a-tape)
  restores from a key and a tape, and
  [runbook C](docs/keys-and-recovery.md#c-the-catalog-is-gone-and-you-hold-the-operator-or-escrow-key)
  rebuilds the catalog from the tapes.

## Status

tapectl 2.x writes **Layout Version 3** and is a new start: it reads and writes nothing
else, opens no catalog of tapectl 1.x, and has no upgrade from it ([release
notes](docs/releases/2.0.0.md)). 2.6.0 is the current release ([its
notes](docs/releases/2.6.0.md)): it changes how tapectl is installed and where its files
live (a package on each release, a guided `tapectl setup --system`, standard places) and
nothing that reaches a tape. 2.5.0 ([notes](docs/releases/2.5.0.md)) carries the fixes of
every review since 2.3.0, `unit
remove`, a catalog that records its own imports and checks itself, and tapes that say when a
version was taken and what it left out. 2.3.0 ([notes](docs/releases/2.3.0.md)), 2.4.0
([notes](docs/releases/2.4.0.md)) and 2.5.0 are tagged and hold no production archive: 2.6.0
is the first 2.x for a production host. Since 2.2.0
([notes](docs/releases/2.2.0.md)) everything tapectl writes is
post-quantum (age's `mlkem768x25519` keys, which an heir reads with age 1.3 or later), and
2.2.0 was a fresh start again: a home of 2.0 or 2.1 is read, never written from, and has no
upgrade to it. 2.1.1
([notes](docs/releases/2.1.1.md)), tagged and never installed, made staging more than twice as
fast; 2.1.0 ([notes](docs/releases/2.1.0.md)) brought the heir's new RESTORE.sh. It is young:
its predecessors were in real use since 1.0.0
(2026-10-01), proven on one drive model, an HP LTO-6, and other drives have been exercised
only in a virtual tape library (mhvtl). The cartridges of the first 2.x install (2.6.0) count as
production when the acceptance run's restore drill passes on the real drive
([docs/handoff.md](docs/handoff.md)); until then they are test articles.

Before 2.0.0, the newest features each passed an acceptance run on a real HP LTO-6 drive
before their release was tagged: the short seal (1.6.0, 2026-10-22), spanning (1.7.0, 2026-10-27) and
Logical Block Protection (1.8.0, 2026-10-29). Before them, from the full real-drive
validation of 2026-09-10 on, it was proven end to end on the same drive: writes,
verification, every restore path including the heir's script off the tape, and catalog
rebuild from tape. The on-tape format is pinned by byte-level tests, and a change to it
is a decision recorded in the [ADRs](docs/adr/). The last full test run passed about
4,600 tests. What each release changed is in [docs/releases/](docs/releases/).

## Why tapectl

- **Self-describing tapes.** Each tape begins with a plaintext guide, a `RESTORE.sh`
  and a map of every file on it. With the right key, the data comes back with `mt`,
  `dd`, `age`, `tar`, `sha256sum`, `head` and `tail` alone (and `gzip`, `xz` or `zstd` for
  a unit stored compressed) — no database, no tapectl.
- **Tenants that cannot read each other.** Family, business, a friend's backups: each
  tenant has its own keys, and nothing about a tenant's content — not even file
  names — is written to tape in plaintext.
- **A key you can put in an envelope.** A permanent *escrow* key, printed once and kept
  on paper, can decrypt every tape and, if the machine is lost, rebuild from each tape
  what the catalog knew about it when it was written. Where each cartridge is kept,
  its verification history and your policy are not on any tape: they come back from
  the encrypted catalog in the printed **Heir Kit** (as of its last refresh), which
  also tells whoever finds it what to do.
- **Plan first, write once.** The whole tape is planned before the first byte and
  written in one session, which ends with a seal marker that binds the front index.
  A tape is recorded as sealed only when its seal binds its front index and the
  read-back agrees, and a sealed tape is never appended to. A write that reaches the
  drive's early warning finishes the slice in flight and seals the tape short: the
  slices it did not write stay staged and are written first on the next tape, so any
  unit may continue on the next cartridge, with no opt-in. `--full-confirm` reads every byte
  back at write time; otherwise the `volume verify` that follows is the tape's first
  full read-back, and `audit` names the tape (`no_full_verify`) until one passes.
- **The drive checks every block.** On a drive with Logical Block Protection, the drive
  checks a CRC on every block tapectl writes, and each volume records whether its write
  was checked.
- **It knows where everything is.** Copies, locations, versions and verification
  history are tracked, and `audit` tells you what is short of your policy and the
  exact command that fixes it.

## A taste

```bash
TAPE=/dev/tape/by-id/scsi-<SERIAL>-nst                 # your drive, by serial: named once, in drive add

tapectl init --operator alice                            # write the printed escrow secret on paper
tapectl drive add --name lto6 --device-tape "$TAPE" --generation LTO-6
tapectl location add home-rack -d "the shelf beside the drive"
tapectl tenant add family -d "family photos and letters"
tapectl collection add photos /media/family/photos --tenant family   # each folder in it a unit
tapectl collection sync                                  # registers them: photos/2019-italy, …

tapectl snapshot create photos/2019-italy                # fast: what is there
tapectl stage create photos/2019-italy                   # tar + sha256 + age, into staging
tapectl volume write L6-0001 --init --full-confirm --move-to home-rack   # init, plan, write, seal, read it all back, shelve

tapectl status                                           # where things stand, and the next command
tapectl audit --action-plan                              # "has 1 copy, needs 2" — and the fix
tapectl restore unit photos/2019-italy --from L6-0001 --to /tmp/restore
```

The [walkthrough](docs/walkthrough.md) runs a complete session like this — two tapes,
two places, a restore, the Heir Kit and a disaster-recovery rehearsal — with the real
output of every command.

## Requirements

- **Linux** with the kernel `st` tape driver, and an **LTO drive** (tested on an HP
  LTO-6; one drive writes every generation it supports — each cartridge's generation is
  read from the cartridge). A virtual library
  ([mhvtl](docs/operator-guide.md#testing-with-a-virtual-tape-library)) works for
  trying things out.
- **GNU tar 1.35 or later, built with ACL support** (the writer's floor: `stage create`
  refuses a tar below it and names it; Debian 13 and Ubuntu 24.04 and later ship one,
  and [docs/install.md](docs/install.md) says how to build one on an older host),
  `mt-st`, `sg3-utils`, `acl`, `attr`, `gzip`, `xz-utils`, `zstd`, `python3`,
  `lsscsi` (the package depends on each but `python3`, which it recommends for the
  rehearsal; an heir needs the decompressor of a compressed staging). From `sg3-utils`, tapectl reads the cartridge's chip and the drive's health
  pages, and uses `sg_modes` and `sg_wr_mode` for Logical Block Protection (without
  them it writes without LBP and says so).
- **`age` 1.3 or later** (the command-line tool, with `age-keygen`) is not used by
  tapectl, which encrypts with the `age` library (0.13). It is needed for recovery — the
  on-tape `RESTORE.sh` (the heir's path), decrypting the Heir Kit's catalog, checking a
  written-down escrow secret — by the rehearsal, and by `key escrow-kit`,
  which copies the pinned static v1.3.2 into the kit. Every key is post-quantum, which no
  age before 1.3 reads (Ubuntu 26.04's and Debian 13's package is 1.2.1), so tapectl's
  package carries that build.
- Staging space for one tape's worth of data (up to 2.5 TB for a full LTO-6).
- Rust 1.94.1 to build (pinned in `rust-toolchain.toml`); a release needs no build.
- The package is a `.deb` for a **Debian/Ubuntu host on x86_64 with `sudo` and systemd**
  (a tarball with the same files serves a host without dpkg). The guided setup proves the
  tar against the floor, and names the build script for a host whose own tar is older.

## Install

**One drive, your own Linux box:** the [Quick start](docs/quick-start.md). Download
the release binary (or `cargo install --locked --git https://github.com/mikmorg/tapectl`)
and run `tapectl setup`, which asks a question at a time and prints the few lines
that need root.

**A host with a dedicated service user:** install the package from the
[release page](https://github.com/mikmorg/tapectl/releases/latest), then run the guided
setup as an operator who has `sudo`, never as root:

```bash
sudo apt install ./tapectl_2.6.0_amd64.deb
tapectl setup --system
```

The package brings the static program, the `tapectl-op` wrapper, three timers and a
`tapectl` service user that owns the keys and the catalog; it asks nothing and enables
nothing. The setup then checks the tools, asks where the archive's folders go, finds the
drive by serial, walks you through the escrow key and the Heir Kit, turns the timers on
and offers a rehearsal on a test cartridge. It shows every root command before it runs
it, and a run that stopped is finished by running it again. The first tape is then an
ordinary command, `tapectl-op collection run`. A host that always gives the same answers
keeps them in a file, `tapectl setup --system --answers FILE` (the package carries
examples in `/usr/share/doc/tapectl/examples/hosts/`).

[docs/install.md](docs/install.md) is the runbook: how to check the download, what the
package and each step make and how to remove it, and how to reinstall, upgrade, move to
a new host, or uninstall. To build by hand:
`cargo build --release --locked` (binary at `target/release/tapectl`).

## Upgrading

A one-drive install made by `tapectl setup` is upgraded by replacing its binary in
place, after a catalog backup with the old one: [docs/quick-start.md,
"Upgrading"](docs/quick-start.md#upgrading). On a host with a service user, install the
new release's package and finish with `tapectl setup --system`. The package refuses to
begin while a tapectl job runs or a write is interrupted; the program copies its catalog
before it changes the schema; the setup shows each newer release's own steps, checks the
archive, rehearses on a test cartridge, regenerates the Heir Kit and prints the way back,
which is the previous release's package.
[docs/install.md, "Upgrading in place"](docs/install.md#10-upgrading-in-place)
has the steps, and the one-time move by hand of a host that the shell installer of 2.5.0
or earlier set up: 2.6.0's package does not take such a host over.

**There is no upgrade from 1.x, 2.0 or 2.1.** 2.0.0 reads and writes Layout 3 and one
baseline schema only, and 2.2.0 writes only to post-quantum keys, where a 2.0 or 2.1 home
holds X25519 ones and no command replaces an escrow identity (ADR-0012 item 337). From
either, the way is a fresh start with a new catalog, new keys (the escrow included), new
units and erased cartridges (the same section; [docs/handoff.md](docs/handoff.md) on
home2). A Layout 2 tape is read with
tapectl 1.9.2 or its own `RESTORE.sh`; 2.2.0 reads every tape 2.0 and 2.1 wrote.

## Documentation

| If you want to… | Read |
|---|---|
| See a whole session, start to finish | [Walkthrough](docs/walkthrough.md) |
| Understand the model: tenants, units, snapshots, volumes, copies | [Concepts](docs/concepts.md) |
| Install it properly | [Install](docs/install.md) |
| Upgrade to a new release | [Install, "Upgrading in place"](docs/install.md#10-upgrading-in-place) |
| Run it day to day: archive, copy, restore, compact, audit | [Operator guide](docs/operator-guide.md) |
| Restore a unit or a file | [Operator guide, "Restore"](docs/operator-guide.md#restore) |
| Configure it: every `config.toml` key, collections, policy | [Configuration](docs/configuration.md) |
| Understand the keys, the Heir Kit, and recover from a disaster | [Keys and recovery](docs/keys-and-recovery.md) |
| Read a tape you found, or inherited, without tapectl | [Keys and recovery, "For the heir"](docs/keys-and-recovery.md#for-the-heir-no-tapectl-no-catalog) |
| Make sense of a refusal or an error | [Troubleshooting](docs/troubleshooting.md) |
| Look up a command or flag | [Command reference](docs/cli/README.md) |
| See what a release changed | [Release notes](docs/releases/) |
| Know exactly what is on a tape | [On-tape format v3](docs/design/volume-format-v3.md) |
| Build, test or change tapectl | [Development](docs/development.md) |

The full index, including design records and test procedures, is
[docs/README.md](docs/README.md).

## What is on a tape

Every tape uses **Layout Version 3**
([specification](docs/design/volume-format-v3.md)). A tape of Layout 2, written by
tapectl 1.x, is read by tapectl 1.9.2 or by its own `RESTORE.sh`; this version reads and
writes Layout 3 only:

| File | Contents | Encrypted? |
|---|---|---|
| 0 | ID thunk: label, uuid, the tapectl version that wrote it, `requires` (the features a reader must know: empty in Layout 3), where the index and the seal are, the cartridge's identity | No |
| 1 | Recovery guide (Markdown, written for a human or an AI assistant) | No |
| 2 | `RESTORE.sh` — scripted recovery | No |
| 3 | Front index: every file's position, type, size and ciphertext sha256 | No |
| 4 … | Envelopes: one per tenant (its file tables, id map and restore recipe), then the operator's (the catalog) and its backup copy, then a backup copy of each tenant's. Each carries an index of the archive: for a tenant, which tapes hold each version of its units, and every path; for the operator, the same map for every tenant's units, without paths | Yes |
| … | Data slices (each a cut of the unit's tar stream, at member boundaries, compressed if the unit is) | Yes |
| last | Seal marker: binds the front index. A write that reached the drive's early warning ends with a short seal, which says where the tape ended | No |

Nothing in the plaintext files says what the data *is* — no names, no paths, no
tenants. A tape without its seal marker was never finished and says so. The tenant
envelopes' backup copies, the envelopes' index and the short seal are part of the layout.

## Contributing

```bash
cargo check --all-targets
cargo test                      # about 4,600 tests; needs GNU tar 1.35 on PATH, no tape hardware
cargo clippy --all-targets      # must stay warning-clean
cargo fmt --check
scripts/check-docs.py           # `tapectl …` examples: subcommands and long flags must exist
```

After a CLI change, regenerate the references: `cargo run --example gen_man` (man
pages, `docs/man/`) and `cargo run --example gen_cli_md` (Markdown, `docs/cli/`; a test
fails while it is stale). [docs/development.md](docs/development.md) has the suites
that need a virtual tape library, the lifecycle suite, the plaintext scan and a map of
the code.

## License

AGPL-3.0; see [LICENSE](LICENSE).
