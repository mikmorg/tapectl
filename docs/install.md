# Installing tapectl — the runbook

> [!NOTE]
> **Who reads what.** One tape drive on your own Linux account: read the
> [Quick start](quick-start.md) and run `tapectl setup` (ADR-0012 item 227). This
> runbook is the service-user layout `scripts/first-run.sh` installs (a `tapectl`
> service user, `tapectl-op`, the home pointer, the rehearsal): home2's path, and
> that of hosts like it (item 228).

Written for a **reinstall from a bare machine** (ADR-0012, 2026-09-24 amendment,
item 6: "installation is a formal, repeatable procedure, so a reinstall is
easy"). It says what the one entry point creates on the host, how to resume it,
how to re-run it over a home that already exists, how to get the catalog back,
how to move to another host, how to upgrade in place (§10), and how to take it
all off again.

It does not repeat the operator's manual: `docs/operator-guide.md` is what to
do *with* an installed tapectl, and [Keys and recovery](keys-and-recovery.md) is
the authority on catalog and data recovery (the operator guide's "Disaster
Recovery" section is its short form) — this document points at them rather than
restating them. `CONTEXT.md` is the vocabulary.

Every `tapectl …` line in a shell block below is checked against the binary by
`scripts/check-docs.py`: its subcommands and long flags must exist. Every path
below is the default; `first-run.sh --tapectl-home`, `--user` and `--backup-dir` move the
ones they name (`--home` names a throwaway home for a rehearsal), and the script prints the
effective values at its start.

Facts specific to one machine live in its **host profile** (§2, "Host profiles"),
a file of shell assignments such as `contrib/hosts/<host>.profile`. A host that
needs preparing first has a prep script beside it. The profiles in
`contrib/hosts/` are examples of both.

> [!IMPORTANT]
> **A host with a profile passes it on every run** of `scripts/first-run.sh`, a
> one-step re-run such as `--from 9 --to 9` included. The host remembers its
> profile and refuses a run without it (§2, "The profile is remembered"; ADR-0012
> item 187). Without it, a run would fall back to the script's own defaults: a
> second Heir Kit in `~/heir-kit`, and the daily catalog backup moved to the
> default directory, which may be the catalog's own disk (#502). Where an example
> below has no `--profile`, it is the form for a host without one; on a host
> with one, add `--profile contrib/hosts/<host>.profile`.

---

## 1. Prerequisites

| you need | why | how it is checked |
|---|---|---|
| a Debian/Ubuntu host with `sudo` | only steps 1 and 4 run without it. Root: packages (2), `/usr/local/bin` (3), the service user (5), group membership (6, and 12 for you), the staging directory (7), ACLs (11), the drive's MAM read (12), systemd (14), and handing the kit directory to the service user and back (9, 13). Steps 5–11 and 13 run every `tapectl` command through `sudo -u tapectl -H`, and the pre-step-1 config check reads the home that way once the service user exists; step 12 runs the installed binary as you | the script uses `sudo` per command, never runs as root itself |
| the tape drive attached, visible under `/dev/tape/by-id/` | step 6 finds it **by serial**; `/dev/nstN` numbers move across reboots on any host with more than one SCSI device (`docs/lto6-drive-passthrough.md`) | `ls -l /dev/tape/by-id/` |
| a clone of this repository, on a filesystem the build can use | tapectl is built from source; the toolchain is pinned in `rust-toolchain.toml` (1.94.1) | step 1 |
| `rustup` (installed by step 1 if absent) | the distro `cargo` cannot build this crate | step 1 |
| GNU `tar` 1.35 or later **built with ACL support** (the writer's floor, below), `mt-st`, `sg3-utils`, `acl`, `attr`, `gzip`, `xz-utils`, `zstd`, `python3`, `lsscsi` | the archive stream, drive control, MAM and health pages, the drive's Logical Block Protection page, ACL grants, the scripts' JSON parsing, device discovery; `attr`, `gzip`, `xz-utils` and `zstd` (with `acl`) are what step 4's `cargo test` runs to check the stream's ACLs and extended attributes and read compressed slices back. Of sg3-utils, tapectl runs `sg_read_attr` (the cartridge's MAM), `sg_logs` (health pages), `sg_raw` (every contact's log-page read, READ POSITION and TEST UNIT READY), `sg_inq` (the drive's identity) and, from 1.7.2, `sg_modes` and `sg_wr_mode` (it reads and sets the Logical Block Protection page; without them it writes without LBP and says so) | step 2 checks for `mt`, `sg_read_attr`, `sg_logs`, `sg_raw`, `sg_modes`, `sg_wr_mode`, `setfacl`, `getfacl`, `setfattr`, `getfattr`, `gzip`, `xz`, `zstd`, `python3` and `lsscsi`, reads the version of the `tar` it would use and refuses one below the floor, and offers `sudo apt install tar mt-st sg3-utils acl attr gzip xz-utils zstd python3 lsscsi` where the distribution's tar is at the floor |
| `age` and `age-keygen` (the CLI) 1.3.0 or newer | not used by the binary (it uses the `age` crate, 0.13); needed by the on-tape `RESTORE.sh` and so by the step-12 rehearsal, by the Heir Kit (step 9 copies the pinned v1.3.2 into it), and to check an escrow paper (`age-keygen -y`). Every key 2.2.0 makes is post-quantum, which only age 1.3.0 or newer reads; the 1.2.1 that Ubuntu 26.04 and Debian 13 ship cannot | step 2 reads both versions, and when either is absent or older offers the upstream v1.3.2 release (its tarball checked against a pinned sha256) into `/usr/local/bin`; declined, the step stops |
| **paper and a pen** | step 7 prints the escrow *secret* exactly once and stores it nowhere (ADR-0005) | the script asks "paper ready?" before `init` |
| on a **reinstall**: the original heir kit's cover sheet, with the secret | so `init` adopts the original escrow public key (`escrow.pub`, derived from the secret with `age-keygen -y`) instead of minting a new one — no command replaces a registered escrow identity. Only a post-quantum escrow, from a kit of 2.2.0 or later, is adopted; a 2.0 or 2.1 home is not reinstalled but started afresh (§10) | step 7 asks for it without `--auto`; with `--auto` it reads the profile's `ESCROW_PUBLIC_KEY` or `--escrow-public-key`, and when neither is set it refuses unless `--mint-escrow` is passed (§6) |
| a second disk for catalog backups | the ruling says "a timer-driven `db backup` to a second disk" (ADR-0012, item 5) | step 14 warns when the backup dir shares a filesystem or a disk with the home |
| a test cartridge you are willing to erase | the step-12 rehearsal is required before the first production write (ADR-0012, 2026-09-23) | step 12 reads the loaded cartridge's chip first and refuses an empty drive before it asks anything; then it asks for the medium serial and refuses any other cartridge |
| free space for staging | a tape is written in one session, so staging must hold everything one tape will carry (2.5 TB for a full LTO-6) | step 7 asks for the directory, then shows what is free there |

### The writer's tar

tapectl 2.0 writes a unit as a tar stream made by GNU tar on the host, and checks the
stream as it passes. It refuses to stage with a `tar` below **GNU tar 1.35 built with
ACL support**: below 1.35 `--numeric-owner` does not reach an ACL entry, so a name would
be written into the stream, and a 1.35 built without ACL support writes no ACL at all
(#563, ADR-0012 items 270, 274). Debian 13 and Ubuntu 24.04 and later ship such a tar.
`tapectl config check`, `init`, `setup` and `stage create` probe the tar they would run
and say whether it meets the floor. The heir's `RESTORE.sh` does not need it: any tar
reads a tape.

An older host (Debian 10 and 11, Ubuntu 20.04 and 22.04) builds the release from
upstream into `/usr/local`, which leaves the system's tar alone, then names it in
`[tar] binary` (or has it first on `PATH`). The recipe, as proven on Debian 10
(`docs/research/2026-11-17-t02-gnu-tar-built-on-debian-10.md`):

```bash
sudo apt install build-essential libacl1-dev libattr1-dev xz-utils acl
curl -fsSLO https://ftp.gnu.org/gnu/tar/tar-1.35.tar.xz
echo "4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16  tar-1.35.tar.xz" | sha256sum -c -
tar -xf tar-1.35.tar.xz && cd tar-1.35
export FORCE_UNSAFE_CONFIGURE=1
./configure --prefix=/usr/local --with-posix-acls --with-xattrs --with-selinux=no
make -j"$(nproc)" && sudo make install
/usr/local/bin/tar --version        # tar (GNU tar) 1.35
```

The two `--with-` switches are tar's defaults, so they do not make a missing `libacl1-dev`
fail `configure` (tar 1.35's `configure.ac` sets `with_posix_acls=no` when `sys/acl.h` or an
`acl_*` function is missing, switch or not): it builds a tar with no ACL support. Check
`ldd /usr/local/bin/tar | grep libacl`. The version number alone is not the
proof; the proof is that ACL entries are written by number. On a file with
`setfacl -m u:1:r,g:2:r f`, `/usr/local/bin/tar --format=pax --numeric-owner --xattrs --acls
--xattrs-exclude='system.posix_acl_*' -cf t.tar f` stores `user:1:r--` and `group:2:r--` and
no name. `contrib/hosts/home2-prep.sh` does all of this for home2, pinned by sha256.

Staging and backups need thought on any host whose root filesystem is small. Step 7
proposes the directory `config.toml` already names when the service user can write
it, and after a fresh `init` that is `<home>/staging`, on whatever filesystem holds
the home. Only when that directory is missing or not writable (a regenerated config,
a config written by hand) does it propose `/scratch/tapectl-staging`, if
`/scratch` exists. Pass `--staging` (or set `STAGING_DIR` in a profile) to put it on
a big disk; that wins over both. See §7 for `--backup-dir`.

---

## 2. The one command

```bash
cd ~/git/tapectl
scripts/first-run.sh                                           # a host without a profile
scripts/first-run.sh --profile contrib/hosts/<host>.profile    # a host with one, on every run
```

Interactive, in fourteen steps, each explained before it runs. Every step
detects whether it is already done and says so; every tape-touching command
is confirmed by name; `--from N` resumes and `--to N` stops. Before step 1,
on every run, the script prints the effective settings.
`--help` prints the step list and every option.

**The profile is remembered.** The first run with `--profile` records the
profile's absolute path in `~/.local/state/tapectl/profile`, beside
`first-run.log`. From then on a run
without `--profile` refuses and names the recorded one: pass it again, or pass
`--profile none` to run on the script's own defaults, which the run then says
it is doing. A profile variable the script does not know is refused by name, so
a typo is not silently ignored (the variables are in "Host profiles", below).

Flags you will want, in the form for a host without a profile (on a host with
one, add its `--profile`; it usually sets `DEVICE` and `BACKUP_DIR` already):

```bash
scripts/first-run.sh --device /dev/tape/by-id/scsi-<SERIAL>-nst   # skip the interactive pick
scripts/first-run.sh --backup-dir /mnt/backup/tapectl               # the second disk (step 14)
scripts/first-run.sh --from 7 --device /dev/tape/by-id/scsi-<SERIAL>-nst          # resume at step 7
scripts/first-run.sh --from 12 --to 12 --device /dev/tape/by-id/scsi-<SERIAL>-nst  # just the rehearsal (it pauses the drive-poll timer)
scripts/first-run.sh --no-service-user                              # run tapectl as yourself (single-user box)
```

A run that starts after step 6 and reaches step 8, 12 or 13 needs `--device`
(or a profile that sets `DEVICE`): the drive is not remembered between runs (§5).

`--auto` takes the default for every *non-destructive* prompt; a destructive
prompt under `--auto` counts only when the word it asks for came from a flag
(`--label`, `--barcode`) — a default is never consent to erase. Two things
`--auto` never does on its own (ADR-0012 items 188 and 189):

- **mint an escrow identity.** On a fresh home with no `ESCROW_PUBLIC_KEY`
  (profile) or `--escrow-public-key`, step 7 refuses unless `--mint-escrow` is
  on the command line. The flag is consent, so a profile cannot set it. A
  minted identity can never be replaced (ADR-0005), so on a reinstall adopt the
  original instead (§6).
- **regenerate a `config.toml` it cannot load.** Regenerating drops the
  `[[backends.lto]]` and `[[collections]]` tables, so under `--auto` step 7
  refuses; run it interactively, or fix the key it names (§6).

The script logs to `~/.local/state/tapectl/first-run.log` (yours, never inside
the service user's home); each run's first line records its arguments, the
profile and the commit. Step 7's `init` output is deliberately not logged.

### Host profiles

A host's answers — its drive, where the home, staging and backups go, which tar,
its locations, tenants and collections — can live in a profile instead of on the
command line:

```bash
scripts/first-run.sh --profile contrib/hosts/<host>.profile
```

The profile is a bash file of variables, sourced before the flags are parsed, so
any flag still wins. Pass it on every run (§2, "The profile is remembered"). It
can set the flags' own values: `DEVICE` (`--device`), `SG` (`--sg`), `DGEN`
(`--generation`), `OPERATOR` (`--operator`), `LABEL` (`--label`), `TEST_BARCODE`
(`--barcode`), `KIT_OUT` (`--kit-out`), `BACKUP_DIR` (`--backup-dir`),
`LOCATION` (`--location`), `TENANT` (`--tenant`) and `UNIT_PATH`
(`--unit-path`). Beyond those it can set:

| Variable | Used in | What it does |
|---|---|---|
| `WORK_DIR` (`--work-dir`) | 3, 4, 12 | the build lock and the rehearsal's throwaway homes; default `/scratch` if it exists and is writable, else `~/.cache/tapectl` |
| `STAGING_DIR` (`--staging`) | 7 | the default for `staging.directory` |
| `STAGING_JOBS` | 7 | `[staging] jobs`, the units staged at once (#368); written with `config set staging.jobs`. Empty leaves the config's value (the code default is 1) |
| `VERIFY_INTERVAL_DAYS` | 7 | `[defaults] verify_interval_days`, the full-readback clock `audit` keeps per unit and per volume (#453, #454); written with `config set defaults.verify_interval_days`. Empty leaves the config's value (absent, it is 365) |
| `OPS_GROUP` | 7 | a group whose members run `tapectl status` and read the session logs without sudo (#393): step 7 creates it (`groupadd --system`), adds the service user and you, writes `[ops] group`, grants it traverse on the directories above the home, and writes the home pointer `/etc/tapectl/home` (§3, row 7). Empty: no group |
| `CONTENDER_PROCESSES` | 7 | an array: `[host_check] contender_processes`, the processes `host check` names before a write. It replaces the built-in list (`cargo rustc docker Runner.Worker`), so repeat that when adding one |
| `TAR_BIN` (`--tar`) | 2, 4, 7, 12 | the tar that is checked against the floor, tested against, and written into `[tar] binary` |
| `SVC_HOME_WANT` | 5 | the service user's home; step 5 refuses if an existing account's home differs |
| `POST_WARNING_BYTES` | 8 | the drive's `post_warning_bytes`: its room past the early warning, as `scripts/lto-profile.sh` measured it, in decimal units (`99008M` is 99,008,000,000 bytes; ADR-0012 item 200). Step 8 sets it with `config set` on the drive it registers, and on a re-run over a drive that has none. A drive that already has this value is left alone; one with a different value is refused, never overwritten, and the refusal names both values and the `config set` that takes the profile's. Empty: step 8 says once what a drive without it loses (planning past the fill ceiling, and the slice cap) and points to [Profiling an LTO drive](lto-profiling.md) |
| `LOCATIONS=("name\|description" …)` | 10 | every shelf; tape 1 is recorded at the first. When step 10 adds them and the profile names two or more, the first two are written to `[defaults] copies_at`, one copy at each (as `tapectl setup` does), so `audit` holds every unit to both places; a `copies_at` that `config.toml` already names is kept as it is |
| `TENANTS=("name\|description" …)` | 11 | non-operator tenants, created if missing |
| `ESCROW_PUBLIC_KEY` (`--escrow-public-key`) | 7 | the original escrow public key (a `.pub` path, as `age-keygen -y escrow.key > escrow.pub` writes it, or the `age1pq1…` key itself). It must be post-quantum: step 7 runs `init --dry-run` first, which refuses an X25519 key (`age1…` without `pq1`) by name before the paper is asked for. `init` adopts it (`--escrow-public-key`) instead of minting a new escrow identity, so an existing Heir Kit stays valid. Empty: step 7 asks; under `--auto` it refuses on a fresh home unless `--mint-escrow` is on the command line (§2), which no profile can set |
| `ADOPT_KEYS_FROM` (`--adopt-keys-from`) | 7, 11 | a directory of `<name>.key` post-quantum age identity files (`AGE-SECRET-KEY-PQ-1…`; an X25519 one is refused by name): `init` adopts `<operator>.key` (`--operator-key`) and each `TENANTS` entry still to be created adopts `<tenant>.key` (`tenant add --adopt-key`) instead of minting keys, each previewed with `--dry-run` first. A missing or unreadable file stops the step before anything is created. The copy-out is in [keys-and-recovery.md](keys-and-recovery.md#f-keeping-existing-keys-on-a-fresh-home) |
| `COLLECTIONS=("name\|root\|tenant\|depth" …)` | 11 | each root granted by ACL, then added with `tapectl collection add` (it refuses a missing, relative or overlapping root, an unknown tenant, and access the service user lacks, then writes the `[[collections]]` table), then `collection sync`. A collection `config.toml` already has is left as it is. A host needs none here: `tapectl collection add NAME ROOT --tenant TENANT` adds one at any time (ADR-0012 items 204, 206) |
| `CONTENDER_UNITS=(…)` | 13 | the systemd units `host check` treats as contenders; unset means the dev VM's homorg timers |
| `TAPE_NICE` (`--tape-nice`), `TAPE_IONICE` (`--tape-ionice`) | 13, 14 | the priority the tape commands run at: default `-10` and `-c2 -n0` (best-effort, level 0) (#432, ADR-0012 2026-10-15 item 58). Step 13 raises `first-run.sh`'s own shell once with `sudo renice` and `sudo ionice`, and the write, resume and verify it starts inherit that; step 14 hands the same values to `install-systemd.sh` for [`tapectl-op` and the drive-poll unit](#7-the-timers-and-the-operator-wrapper). An empty `TAPE_NICE` never raises. A shape `install-systemd.sh` refuses (`-c2` with no `-n`, `-c3 -n7`, `-c0`) is refused before step 1 (§7) |
| `ERASE_LABEL` | — | **never read from a profile**: it is consent to erase a sealed tape, so only `--erase-label` sets it (#469), and a profile's value is reported and ignored. `--mint-escrow` is a flag only for the same reason |

**A host that needs preparing first** gets a one-time prep script beside its
profile, dry-run by default: an account's home on another disk, a GNU `tar` built
from source, a sudoers rule. `contrib/hosts/home2-prep.sh` is an example. A first
install on such a host:

```bash
contrib/hosts/<host>-prep.sh            # prints what it would do
contrib/hosts/<host>-prep.sh --apply    # does it, asking before each part
tmux new -s tapectl
scripts/first-run.sh --profile contrib/hosts/<host>.profile --to 6
scripts/first-run.sh --profile contrib/hosts/<host>.profile --from 7 --to 12   # paper ready for the escrow secret
tmux clear-history                      # the secret is in the scrollback
# unload the test cartridge, load a production one
scripts/first-run.sh --profile contrib/hosts/<host>.profile --from 13
```

The example prep's last part installs `/etc/sudoers.d/tapectl-operator`, which lets the
operator run commands *as the service user* (and only as it) without a password.
Every `tapectl` call in `first-run.sh` outside the step-12 rehearsal goes through
`sudo -u tapectl`, and on a host whose sudo asks for a password the commands that
follow a days-long write (the shelf, the audit, the Heir Kit) would otherwise wait at
a prompt until sudo gives up.

That rule does not cover the one thing that needs root: raising the tape
commands' priority (`TAPE_NICE`, above). Nice and ionice are inherited across
`fork`, `exec` and `sudo -u`, so step 13 asks for root's `sudo` **once**, at its
start, to raise `first-run.sh`'s own shell (`sudo renice`, `sudo ionice`: one
password prompt, or `sudo -n` under `--auto`); every command it starts after
that, the write with its full readback and the resume branch included, runs at
that priority without asking root again. No sudo ticket is kept alive. The
raise also covers step 13's other commands and step 14, and it cannot be undone
by the script. Step 12's rehearsal and everything before step 13 stay at normal
priority. If sudo refuses, the step says so once and the run continues at
normal priority: the priority helps the drive's feed and is never a reason to
fail a write.


---

## 3. What each step creates on the host

Steps 1–4 run as you. Steps 5–11 and 13 run every `tapectl` command as the
service user through `sudo -u tapectl -H`; the script has one seam for that
(`as_svc`) and `--no-service-user` turns it off. Step 12 runs as you: the
lifecycle suite needs your login to open the drive, and it runs the installed
binary (`TAPECTL_BIN`), so what it proves is what step 13 uses.

| step | creates | owner, mode | check |
|---|---|---|---|
| 1 Rust toolchain | `~/.cargo/` for **you** (rustup, default profile, `--no-modify-path`), the pinned toolchain on first `cargo` run | you | `rustup show active-toolchain` |
| 2 runtime tools | apt packages `mt-st sg3-utils acl attr gzip xz-utils zstd python3 lsscsi` (and `tar` where the distribution's is at the floor); `/usr/local/bin/age` and `age-keygen` v1.3.2 when the ones found are absent or older than 1.3.0. Nothing builds tar: below the floor the step stops and names it | root, 0755 | `tar --version` against the floor, `age --version` and `age-keygen --version` against 1.3.0; `command -v` for `mt`, `sg_read_attr`, `sg_logs`, `sg_raw`, `sg_modes`, `sg_wr_mode`, `setfacl`, `getfacl`, `setfattr`, `getfattr`, `gzip`, `xz`, `zstd`, `python3`, `lsscsi` |
| 3 build | `target/release/tapectl` in the repo, then **`/usr/local/bin/tapectl`** — the binary's home; the service user cannot execute anything under your home | root, 0755 | `tapectl --version` |
| 4 tests | nothing on the host (`cargo test`, ~2–3 min, needs what step 2 checks for it: the tar at the floor, acl's `setfacl` and `getfacl`, attr's `setfattr` and `getfattr`, `gzip`, `xz` and `zstd`) | — | the script stops if red |
| 5 service user | system account **`tapectl`**, home `/var/lib/tapectl`, shell `/usr/sbin/nologin`, comment "tapectl archival service"; the profile's `TAPECTL_HOME_DIR`, made with a plain `mkdir` and given to the account. An account that already exists without its home directory is refused ("Is its filesystem mounted?") and nothing is made, and so is a `TAPECTL_HOME_DIR` whose parent does not exist (Q112, the rule step 7 keeps for staging): making the whole path would put a second, empty home on the filesystem below an unmounted one | — | `id tapectl` |
| 6 the drive | `tapectl` added to the group owning `/dev/nst*` and `/dev/sg*` (usually `tape`) via `usermod -aG` | — | `sudo -u tapectl -H mt -f <by-id> status` |
| 7 the home | **`/var/lib/tapectl/.tapectl/`** (§4), the escrow identity (secret printed once; the step then waits until you type `written`, except under `--auto`; a run stopped there is asked again by the next one, whatever step it starts at, `--upgrade` too), the operator tenant and its keys (`init --operator <name>`: run as a system account such as the service user, `init` refuses to guess the operator name from the account); the staging directory (asked; the proposal is `--staging`/`STAGING_DIR` when set, else the directory `config.toml` names if the service user can write it — `<home>/staging` after a fresh `init` — else `/scratch/tapectl-staging` when `/scratch` exists), written into `[staging] directory`. Step 7 then walks that path as the service user (ADR-0012 item 199): a directory above it that the service user cannot traverse is named, with the one line that grants traverse only (`sudo setfacl -m u:tapectl:x <parent>`), and the step stops; a parent that does not exist is refused ("Is its filesystem mounted?"), because making the whole path would put staging on the filesystem below it; a staging directory missing under a parent that exists is created (`sudo mkdir -m 0700`) and given to the service user; one that exists but the service user cannot write is refused with the `setfacl -m u:tapectl:rwx` line. Nothing that exists is chowned. With `OPS_GROUP` in the profile: that group (`groupadd --system`), the service user and you added to it, and `[ops] group` in `config.toml` (issue #393: members run `tapectl status` without sudo; step 7 writes the pointer `/etc/tapectl/home`, root 0644, naming the home, issue #437) | home 0700 `tapectl` (0710, group `OPS_GROUP`, with an ops group; `logs/` 2750); staging `tapectl`, 0700 when step 7 creates it | `sudo -u tapectl -H tapectl config check`, `db fsck` |
| 8 drive | a `[[backends.lto]]` table appended to `config.toml` by `drive add`: `device_tape` (by-id), `generation` (from the drive's INQUIRY product id, never from the loaded cartridge — ADR-0010); then `post_warning_bytes` from the profile's `POST_WARNING_BYTES` (ADR-0012 item 200) | in `config.toml` | `tapectl config show`, `tapectl config get post_warning_bytes` |
| 9 heir kit | `~/heir-kit/` (**yours**; `--kit-out` moves it): `COVER.txt`, `escrow-kit.html`, `catalog.db.age`, `RESTORE.sh` (File 2 as this build writes it; its sha256 is on the sheet), `tapectl-<version>` (a copy of the installed binary; its sha256 is on the sheet), and from 2.2.0 `age`, `age-keygen` and `age-LICENSE` (the pinned static age v1.3.2, copied only when the pair found on the service user's PATH, sudo's `secure_path`, is that build; their sha256 are on the sheet) | you, 0700 | print `COVER.txt`, hand-write the secret on it, seal, two failure domains |
| 10 location | a `locations` row for each place (e.g. `home-rack`); with two or more places added, `[defaults] copies_at` in `config.toml`, one copy at each of the first two (unless it already names one) | in the catalog; `config.toml` | `tapectl location list`, `tapectl config get defaults.copies_at` |
| 11 tenants, units | tenant rows and keys under `keys/`; per unit: a POSIX ACL grant (`setfacl -R -m u:tapectl:rX` on the tree, the same as a default ACL so new files inherit it, `rwX` on the top directory only, `x` on each ancestor) and a **`.tapectl-unit.toml`** dotfile in the unit's top directory; a profile's `COLLECTIONS` added by `collection add` as `[[collections]]` tables in `config.toml` | files keep their owner and mode | `getfacl <dir>`, `tapectl unit list`, `tapectl collection status` |
| 12 rehearsal | the lifecycle suite's run directories under `<work dir>/tapectl-lifecycle` (`--work-dir`: `/scratch` when it is writable, else `~/.cache/tapectl`; a profile's `WORK_DIR` sets another); on green, the marker **`~/.local/state/tapectl/rehearsal-ok-<sha256 of the binary, 16 hex>`**, which step 13 requires for that exact binary. The step reads the loaded cartridge's chip before it asks for the serial, and refuses an empty drive there, before anything is asked or erased. May add **you** to the `tape` group (the suite runs as you) | you | the marker exists |
| 13 first tape | the volume, its cartridge row (registered from the chip serial, with the volume's label as its barcode: ADR-0012 item 219), the write record, whose full readback is the tape's first full verify (item 218), the volume's location, a refreshed heir kit; per-run capture files under `~/.local/state/tapectl/` | — | `tapectl volume list`, `report verify-status` |
| 14 timers, wrapper | via `scripts/install-systemd.sh` (§7): `/etc/systemd/system/tapectl-audit.{service,timer}`, `/etc/systemd/system/tapectl-backup.{service,timer}`, `/etc/systemd/system/tapectl-drive-poll.{service,timer}`, `/usr/local/lib/tapectl/tapectl-scheduled-{audit,backup,drive-poll}.sh`, the backup dir (**`/var/backups/tapectl`** by default), **`/usr/local/bin/tapectl-op`**, the home pointer **`/etc/tapectl/home`**, bash completion for `tapectl` and `tapectl-op` in `/usr/local/share/bash-completion/completions/`, the man pages in `/usr/local/share/man/man1/` | units root 0644, pointer root 0644, scripts root 0755, backup dir `tapectl` 0700, wrapper root 0755, completion and man pages root 0644 | `systemctl list-timers 'tapectl-*'` |

Nothing is written to a tape before step 12, and step 12 erases only the
cartridge whose serial you typed.

---

## 4. The tapectl home

tapectl resolves its home from `$HOME` — `--home DIR` or `TAPECTL_HOME=DIR`
override it (`src/startup.rs`; the operator guide's "Working on a different
archive"). For the service user that is **`/var/lib/tapectl/.tapectl`**, mode
0700, re-tightened on every run (issue #41):

**A home that is not hidden.** A host may put its installed home elsewhere: the profile's
`TAPECTL_HOME_DIR` (or `first-run.sh --tapectl-home DIR`) names it, such as home2's
`/srv/archive_meta/tapectl/home` (ADR-0012 item 197). `first-run.sh` then passes it to every
command as `--home`, step 5 creates it (the directory itself only: its parent must exist), step 14 installs the units with
`install-systemd.sh --tapectl-home` (they set `TAPECTL_HOME=`, and `tapectl-op` runs tapectl
under `env TAPECTL_HOME=...`), and the pointer `/etc/tapectl/home` names it. Unlike `--home`,
which names a throwaway home and installs no timers, it is the host's own. A `.tapectl` in the
service user's home is refused beside it: tapectl finds an account's own `~/.tapectl` before
the pointer, so a plain `sudo -u tapectl -H tapectl` would open that one. The tree below is the
same wherever the home is.

```
/var/lib/tapectl/.tapectl/
├── config.toml          [tar] binary, [[backends.lto]], [staging], [defaults], [discovery], [[collections]]
├── tapectl.db           the catalog (SQLite, WAL mode: tapectl.db-wal / -shm appear while open)
├── keys/                every PRIVATE key: <tenant>-<alias>.age.key, and the .age.pub beside it
├── stage-reports/       stage reports: one text file per stage set (slice sizes and hashes)
├── staging/             created 0700 by init as the default [staging] directory; stays empty once step 7 points staging elsewhere
├── logs/                created by ensure_dirs; may stay empty
├── tmp/                 0700: a write's catalog.db, removed once used (never under staging)
├── locks/               stage-<id>.lock: one lockfile per stage set, held while its stage create runs (`stage clean` reclaims them)
└── config.toml.superseded-<stamp>   only after step 7 regenerated a config this version could not load
```

The home's 0700 is what keeps it private: `tapectl.db`, each private key
(`.age.key`) and each stage report are 0600 as well, while `config.toml` and
the `.age.pub` files take the creating process's umask.

Outside the home: the **staging directory** (`[staging] directory` in
`config.toml`; ephemeral encrypted slices, re-creatable by `stage create`;
inside the home only when step 7 kept `<home>/staging`),
the **heir kit** under your home, the **first-run state** under
`~/.local/state/tapectl/` (log, rehearsal marker, capture files), and the
**backups** (§7).

The database holds public keys and fingerprints only; every secret is a file
under `keys/` (ADR-0009). That is what makes `tapectl.db` safe to copy to a
backup disk and safe to escrow — and it is why a database backup alone does
not bring the keys back (§8).

---

## 5. Resuming

`--from N` starts at step N; `--to N` stops after it. Steps skipped by
`--from` print `skipped (--from N)`. A step that finds its work done says so
and moves on (`already initialised — not re-running init`, `a [[backends.lto]]
entry already exists`, `location X already exists`, `keeping the existing
kit`, `unchanged` from the installer). Facts a later step needs from an
earlier one are recomputed, not remembered. Steps 8, 12 and 13 need the drive,
so any run that reaches one of them without passing step 6 needs `--device`
(or a profile that sets `DEVICE`), whatever its `--from`: `--from 7` gets as
far as step 8 and stops there with `no device chosen — pass --device, or run
with --from 6`. Every `--from 7`, `--from 12` and `--from 13` below assumes it.

Where the script stops on purpose, the last line says why; most also name the
re-entry, and this list gives it for each:

- before `init` when you answered no ("Re-run with --from 7 and answer y
  when the paper is ready");
- on a config this version cannot load (`--from 7`, after fixing the key it
  named, or let it regenerate — §6);
- `✗ staging failed (see <file>) -- the units it staged stay staged, and
  re-running this step skips them` in step 13. The error at the end of that
  file names the unit that failed and why. When the staging directory *may*
  be too small for a unit, `stage create` asks on your terminal; without a
  terminal on stdin it refuses with the figures (`stage unit "<unit>"
  refused: non-interactive session …`). Free space and re-run `--from 13`, or
  accept the risk for that unit by hand and then re-run `--from 13`, which
  skips a unit that is already staged:
  ```bash
  sudo -u tapectl -H tapectl --yes stage create <unit>
  ```
  When the figures prove the unit cannot fit (`not enough space in staging
  directory …`), no flag overrides the refusal: free space first;
- `volume init` refused in step 13. The script tells these kinds apart:
  - a SEALED volume of **this** catalog, one it still counts: most likely the
    previous copy still in the drive when the next should be loaded. It is
    never erased, and nothing is offered (ADR-0012 item 216): eject it
    (`tapectl drive eject`), load a blank cartridge, and re-run `--from 13`
    with the same `--label`;
  - a SEALED volume this catalog holds no live copy of (a tape from an old
    catalog, as after a fresh start): `--force` does not reach it (ADR-0003).
    The step shows what the tape holds (`cartridge erase --dry-run`) and
    offers `cartridge erase`: type the label File 0 carries, and it erases,
    reads the tape back, records the cartridge and runs `volume init` again.
    Under `--auto` it erases only when `--erase-label` names that label;
  - a reason no flag overrides: `device_sg` no longer bound to
    `device_tape`, or anything else the refusal names (no cartridge loaded,
    a generation the drive cannot write, a retired cartridge, …). The last
    line names `--from 13`, to run after acting on the refusal;
  - a stale or foreign tape (File 0 identifies a different volume that is
    not sealed) or an empty File 0. These are the only refusals `--force`
    overrides, and the script offers it where it stands: type the label to
    overwrite the cartridge. Under `--auto` it stops instead, with `volume
    init refused under --auto; not forcing`. Check the tape with `tapectl
    volume identify`, then re-run `--from 13` without
    `--auto`;
  - no readable medium serial. An interactive run asks you to name the
    cartridge (the barcode on its sticker) and carries on. Under `--auto` it
    stops and says to re-run `--from 13` interactively;
- the write refused before anything was written (exit 2) in step 13. One
  refusal to expect: step 13 writes with `--move-to` the place the tape goes
  (`--location`, else the profile's first `LOCATIONS` entry), and a place the
  catalog has no row for is refused before any byte (`--move-to location "X"
  not found (known locations: …). Nothing was written.`). `tapectl location
  list` names the places; add the missing one (`tapectl location add X -d
  "…"`; step 10 adds a profile's `LOCATIONS`), then re-run `--from 13 --label
  <label>`, which finds the volume initialised and goes straight to the write;
- a red rehearsal, which ends `✗ rehearsal RED — do not write real data until
  this is understood` and names no re-entry: `--from 12` once understood.
  Never write real data over a red rehearsal.

Step 13 is re-entrant (issue #414). A unit that was already staged by hand is
skipped, and re-running `--from 13 --label <label>` with the label of a volume
an earlier run left behind picks up where that run stopped, by what the
catalog says the volume is (`tapectl volume info <label>`). Without `--label` the
step offers the profile's label, or L6-0001, but never one that is already sealed:
then it asks, with no default (under `--auto` it stops). Give it the
`--location` the first run had: without one the step takes its default place and
moves the tape there in the catalog. The re-run commands the step prints carry
it, with the profile and the other flags that run was given:

- **initialised, nothing written** — straight to the write;
- **an interrupted write** (a Ctrl-C, a dropped session, a crash) — the
  snapshot and staging phases are skipped and the step offers `volume resume`
  on the same cartridge, after the quiet-host check. The resume keeps what the
  write asked for, its full readback and its shelf (ADR-0012 item 215). A tape
  whose seal was written but whose confirm did not finish is re-confirmed,
  never rewritten;
- **sealed** — only what follows the write is left: the full readback, read
  only when none is recorded (`report verify-status`: a write's
  `--full-confirm` records one, as `volume verify --full` does), then the
  move to the shelf, `audit` and the Heir Kit;
- **a write in progress right now**, or **a session planned that never
  reached the tape** — it stops and names the remedy (let the live writer
  finish; `tapectl volume abort <label>`, then re-run this step with the
  same label, `--from 13 --label <label>`: the new write replaces the aborted
  session, issue #401, and asks before overwriting the cartridge);
- anything else (quarantined, retired, erased) — it stops and asks for a new
  label.

---

## 6. Re-running over a home that already exists

This is the reinstall case: the machine was rebuilt, or the home was restored
from a copy (§9), and you run `scripts/first-run.sh` again. On a host with a
profile, run it with that `--profile`, as every run: the state directory that
remembers the profile is yours, not the home's, so on a rebuilt machine nothing
is recorded until the first run with `--profile` records it again.

**Step 7 detects `tapectl.db` and does not run `init`.** It then probes whether
*this* binary can load the existing `config.toml` (`config show` must succeed;
unknown keys are hard errors, ADR-0012). If it cannot, it prints `config check`'s
message naming the key, and offers to back the file up as
`config.toml.superseded-<stamp>` and write a fresh default one — generated
through tapectl's own writer in a throwaway home (`init --no-escrow --operator
config-template`, whose database is discarded), never a template. The
database, keys, tenants and tapes are untouched; the `[[backends.lto]]` and
`[[collections]]` tables are **not** carried over — step 8 re-adds the drive
and step 11 the profile's `COLLECTIONS`; any other collection is re-added with
`tapectl collection add NAME ROOT --tenant TENANT` (the superseded file keeps its
table). The smallest fix is usually to edit the
named key by hand instead (delete it, or rename it as the message says).
Under `--auto` the step never regenerates: it refuses, naming the key, and
leaves the file as it is (ADR-0012 item 189). Fix the key, or run step 7
interactively to be asked.

**A rebuilt home with no database — adopt the original escrow identity.** When
step 7 does run `init` interactively, it asks for an existing escrow **public**
key to adopt (a `.pub` path, as `age-keygen -y` writes it, or `age1pq1…`). Derive it
from the secret on the paper, `age-keygen -y escrow.key > escrow.pub` (age 1.3 or
later), check that `sha256sum escrow.pub` prints the cover sheet's FINGERPRINT, and
answer with that path: `init` registers it instead of minting a new identity. A
kit made before 2.2.0 holds an X25519 escrow, which 2.2.0 refuses by name. **Under
`--auto` there is no such prompt**: the key comes from the profile's
`ESCROW_PUBLIC_KEY` or from `--escrow-public-key`, and when
neither is set step 7 refuses rather than mint one, unless `--mint-escrow` is on
the command line (ADR-0012 item 188; never pass it on a reinstall). On a
reinstall, set one of them, run step 7 without `--auto`, or run `init` by hand
before step 7 (which then finds the database and leaves it alone):

```bash
sudo -u tapectl -H tapectl init --operator <name> --escrow-public-key /path/to/escrow.pub
```

(the service user must be able to read that file).

There is exactly one escrow identity per catalog and **no command replaces
it** (ADR-0005; `key import --escrow` and `init --escrow-public-key` both
refuse while one is registered). If a plain `init` already minted a fresh one
on the rebuilt machine, remove the empty home and start again — before
importing or rebuilding anything into it. `docs/operator-guide.md`,
"Disaster Recovery", step 1, has the full reasoning.

**Step 8** finds the existing drive entry and only cross-checks it: if the
config's `device_tape` is not the drive you chose in step 6, it says so and
leaves the edit to you (`tapectl config set 'backends.lto[NAME].device_tape' <dev>`;
there is no `drive edit`). It then applies the profile's `POST_WARNING_BYTES`
as on a first run: set when the drive has none, never over a different value
(§2, "Host profiles"). `device_sg` is derived
from `device_tape` whenever the config has no `device_sg` line (issue #431), so a
renumbering never matters. Only an explicit `device_sg` can go stale: `config check`
warns about a tape/sg pairing that names two different drives, and `volume write`
refuses it. The fix is to remove the line (`tapectl config remove
'backends.lto[NAME].device_sg'`), then `config check`.

**Step 11** finds a `.tapectl-unit.toml` already in a directory and adopts it
instead of re-creating it — the dotfile carries the unit's uuid — by adding
the path to `[discovery] watch_roots` and running `tapectl unit discover`. The
ACL grant is re-applied first; ACLs are per host and do not travel with a
copied tree. A profile's `COLLECTIONS` entry that `config.toml` already has is
left as it is; a new one goes through `collection add`, which also removes the
`collections = []` line an older `init` wrote (it cannot sit beside a
`[[collections]]` table).

**Step 12** must be earned again: the marker is per binary hash and lives in
your state directory, not the home.

**Step 14** is idempotent by construction (§7): run it again and it reports
each installed file `unchanged`, or rewrites only what differs.

---

## 7. The timers and the operator wrapper

`scripts/install-systemd.sh` is what step 14 runs; it can be run alone at any
time, and it never touches a tape or a device node itself.

```bash
scripts/install-systemd.sh --dry-run                       # print the plan, change nothing
scripts/install-systemd.sh --backup-dir /mnt/backup/tapectl # install (or re-render) for this host
scripts/install-systemd.sh --uninstall                     # take the units and wrappers off again
```

Options: `--user NAME` (default `tapectl`; must already exist — the script
refuses to create an account), `--home DIR` (that account's home), `--tapectl-home DIR`
(a tapectl home that is not `<home>/.tapectl`; sets `TAPECTL_HOME=` in the
units and in `tapectl-op`, and is refused while `<home>/.tapectl` exists; §4), `--backup-dir DIR`, `--keep N`, `--tapectl PATH` (default
`/usr/local/bin/tapectl`), `--tape-nice N` and `--tape-ionice ARGS` (the tape
commands' priority; below), `--no-wrapper`, `--no-start`, and `--render-dir DIR`
(render the units and the wrapper into `DIR` and stop: nothing is installed and
no sudo is needed).

The installer refuses, by name and before it renders anything, a value it cannot
carry into the units:
- `--tapectl-home` and `--backup-dir` must be absolute paths (the units run from
  `/`, and systemd ignores a relative path in `ReadWritePaths=`), and the backup
  directory may not be inside the tapectl home (a backup on the disk that holds
  the original is not a backup);
- `--home`, `--tapectl-home` and `--backup-dir` may not contain whitespace
  (systemd would split them in `Environment=` and `ReadWritePaths=`), a single or
  double quote, or `%` (systemd reads quotes and expands `%` specifiers in those
  lines, and the wrapper holds paths inside single quotes), nor `|`, `&` or a
  backslash (the rendering substitutes with `sed`);
- `--tapectl` and the service user may not contain whitespace, quotes, `%`,
  backslashes, `$`, backticks, `|` or `&` (they are baked into the wrapper as
  shell text);
- `--tape-nice` must be an integer from -20 to 19, or empty; `--tape-ionice`
  takes only `-c CLASS` and `-n LEVEL`, with class 1 (realtime) or 2
  (best-effort) and a level 0-7, or class 3 (idle) and no level.

The refusal names the value and the reason. Pick values without those
characters. A tapectl home or backup directory that already exists under a
refused name has to be moved to a clean path first, since no unit can name it;
then name the new path (`TAPECTL_HOME_DIR`, `BACKUP_DIR`) and re-run.

`scripts/first-run.sh` asks the same question, by the same definition
(`scripts/lib/install-values.sh`), before its step 1: of the tapectl home it
will use (the profile's `TAPECTL_HOME_DIR` even under a `--home` rehearsal,
which installs no timers itself), the service user and its home, `BACKUP_DIR`,
the `--tapectl` binary when one is named, and `TAPE_NICE`/`TAPE_IONICE`. A value
step 14 would refuse stops the run there with exit 2, before a home, a key, a
kit or a tape is made with it, and before `--upgrade` touches the installed
binary or the catalog. A `--from N` re-entry asks it again.

It renders `contrib/systemd/` for the host — `User=`, `HOME=`, `TAPECTL_BIN=`,
`TAPECTL_BACKUP_DIR=`, `TAPECTL_BACKUP_KEEP=`, `ReadWritePaths=` — installs
only the files whose bytes differ, creates the backup directory (0700, owned by
the service user), `daemon-reload`s, enables and starts the three timers, restarts a
timer whose unit changed, and prints `systemctl list-timers --all 'tapectl-*'`.
**Never edit an installed unit by hand**: a re-run replaces any unit whose bytes
differ from its render. Change what the script renders by re-running it with
other options, and put every other setting in a drop-in ("Your own settings",
below), which a re-run leaves alone.

**Bash completion and the man pages** (ADR-0012 item 211). The script installs
the installed binary's `tapectl completions bash` as
`/usr/local/share/bash-completion/completions/tapectl`, and the same function
bound to `tapectl-op` beside it (its words are tapectl's; not without the
wrapper). It installs the checkout's `docs/man/` pages into
`/usr/local/share/man/man1/`; `tapectl-op` has no page of its own. Each file is
rewritten only when its bytes differ, and a page a later release no longer
ships is removed. Run before the binary is installed (first-run step 3), the
script skips the completion and says so. `TAPECTL_COMPLETION_DIR` and
`TAPECTL_MAN_DIR` aim them elsewhere, as `TAPECTL_UNIT_DIR` aims the units;
`--dry-run` prints a `would:` line for each file it would write, `--render-dir`
also renders the completion (`tapectl.bash-completion`), and `--uninstall`
removes them. A new login shell completes both commands; `man tapectl-volume-write`
reads one page.

| unit | schedule | runs | exit status |
|---|---|---|---|
| `tapectl-audit.timer` → `tapectl-audit.service` | **weekly**, Monday 09:00, `Persistent=true`, up to 30 min random delay | `tapectl-scheduled-audit.sh`: `tapectl audit`, then `tapectl report verify-status` | 0 clean, 1 warnings (**success** — ADR-0004, advisory), 2 violations (failure), 70 the audit's own error and any other code but 75 no verdict (failure) |
| `tapectl-backup.timer` → `tapectl-backup.service` | **daily**, 03:00, `Persistent=true`, up to 15 min random delay | `tapectl-scheduled-backup.sh`: `tapectl db backup <dir>/tapectl-<UTC stamp>.db`, SQLite-header check on the copy, `tapectl db fsck` on the live catalog, prune to the newest **14** | nonzero if the copy is not a database or fsck found problems |
| `tapectl-drive-poll.timer` → `tapectl-drive-poll.service` | **daily**, 06:30, `Persistent=true`, up to 30 min random delay | `tapectl-scheduled-drive-poll.sh`: `tapectl drive poll` — the drive's log pages and, when a cartridge is loaded, its chip, through `/dev/sg*` only ([operator guide](operator-guide.md#the-daily-drive-poll)) | 0 nothing reported, 1 a raised TapeAlert or an unrecovered error (failure), 75 a tapectl command holds the drive or is writing the catalog (success, nothing read, no ping), any other code no reading, or a reading the catalog could not record (failure) |

The audit and backup services run as the service user with
`PrivateDevices=true` (no device node at all), the drive poll's with
`DevicePolicy=closed` and `DeviceAllow=char-sg rw` (every `/dev/sg*`, whatever
its number after a reboot, and no `/dev/nst*`, ever); all three with
`ProtectSystem=strict`, only the tapectl home and — for the backup — the
backup directory writable, and `NoNewPrivileges=true`. The home must be
writable even for a read: the database is in WAL mode. The poll needs the
service user in the group that owns the sg node — step 6 (§3) already put it
there. Its healthchecks.io-style ping is its own: set
`TAPECTL_DRIVE_HEALTHCHECK_URL` in a drop-in for `tapectl-drive-poll.service`, a
second check beside the audit's `TAPECTL_HEALTHCHECK_URL`, so a raised TapeAlert
can go red on its own.

**Your own settings go in a drop-in** (ADR-0012 item 191). The healthcheck URLs
(`TAPECTL_HEALTHCHECK_URL` for the audit and the backup,
`TAPECTL_WARNINGS_HEALTHCHECK_URL` for the audit's warnings,
`TAPECTL_DRIVE_HEALTHCHECK_URL` for the drive poll), `TAPECTL_BACKUP_INCLUDE_KEYS=1`
and a keep count other than 14 are settings of yours, not the script's. Put each
in a drop-in for its service:

```bash
sudo systemctl edit tapectl-backup.service
```

```ini
[Service]
Environment=TAPECTL_HEALTHCHECK_URL=https://hc-ping.com/YOUR-UUID
Environment=TAPECTL_BACKUP_KEEP=30
```

`systemctl edit` writes `/etc/systemd/system/tapectl-backup.service.d/override.conf`
and reloads systemd, and the service's next run uses it. A drop-in's
`Environment=` line wins over the unit's for the same variable, and a re-run of
the script leaves drop-ins alone (`--uninstall` removes them with the units).
`--keep N` also sets the keep count, but `first-run.sh` step 14 passes none, so
its re-run would render 14 again; the drop-in survives. When an installed unit
holds an `Environment=` line that the script's render would drop (one set by hand
in the unit, before drop-ins were the rule), the script names it as it replaces
the unit. `scripts/install-systemd.sh --dry-run` names it without replacing
anything, so you can move it into a drop-in first.

**The backup directory.** Default `/var/backups/tapectl`; retention
`TAPECTL_BACKUP_KEEP=14`; private keys **not** included (issue #40 — a key copy
makes the destination a key-escrow point; `TAPECTL_BACKUP_INCLUDE_KEYS=1` in
a drop-in for `tapectl-backup.service` turns it on for a destination you keep as
secret as the home). The directory must be outside the tapectl home (refused) and should be
on a **second disk** (warned, never refused — ADR-0012, item 5). The
default, `/var/backups/tapectl`, is usually on the same filesystem as the home; the
script says so at install time, and `--backup-dir` is how you move it to a second
disk. It also warns when the two are different filesystems on the same disk, two
LVM volumes on one disk for example: it follows each filesystem's source through
LVM, dm-crypt and md to the whole disks (`findmnt`, `lsblk -s`) (#502).

**A re-run never moves the backups by itself** (#502). Over an installed
`tapectl-backup.service` that names another directory, a run without `--backup-dir`
refuses and names both: pass `--backup-dir` with the installed directory to keep it,
or with the new one to move it. A move is announced, and the copies left in the old
directory are no longer pruned. `first-run.sh` step 14 passes `--backup-dir` only when
the profile or the flag names one. Without either it refuses on a host whose timers
back up elsewhere: run it with the host's `--profile`.

**After a session.** A timer cannot know when a write session ended, and the
ruling asks for a backup "after every session":

```bash
sudo systemctl start tapectl-backup.service && journalctl -u tapectl-backup.service -n 30
scripts/first-run.sh --profile contrib/hosts/<host>.profile --from 9 --to 9   # regenerate the heir kit (answer y); then reprint COVER.txt
```

Step 9 on its own is the kit refresh; it needs no `--device`. On a host without a
profile, leave `--profile` out. On a host with one it is required, and a run
without it refuses (§2): the profile says where the kit goes (`KIT_OUT`), and a
run without it would write a second kit to the default, `~/heir-kit`. Step 9 does what a
bare `sudo -u tapectl -H tapectl key
escrow-kit ~/heir-kit` cannot: the kit directory is **yours**, 0700
(§3, row 9), so the service user cannot write into it and that command fails
with `Permission denied`. The step hands the directory to the service user for
the write and takes it back afterwards. By hand, the same thing is:

```bash
mkdir -p ~/heir-kit                                          # as you; the service user cannot create it
sudo chown -R tapectl ~/heir-kit
sudo -u tapectl -H tapectl key escrow-kit ~/heir-kit
sudo chown -R "$USER" ~/heir-kit
```

This relies on the traverse-only ACL (`u:tapectl:x`) that step 9 put on each
ancestor of the kit directory the service user could not already enter. A kit
directory somewhere new is created by the `mkdir` above, and each of its
ancestors the service user cannot enter needs `sudo setfacl -m u:tapectl:x
<ancestor>` before the `chown`. Under `--no-service-user` it is plain `tapectl
key escrow-kit ~/heir-kit`.

**During a write session.** A backup may land in the middle of an overnight
`volume write`. Opening the database runs the startup sweep, which leaves
a live session alone: it tells a crashed session from a running one by the
volume's lock, which the kernel releases when a process dies. The backup
itself is a single-step online copy that never blocks the writer. If another
command holds the catalog's write lock longer than the backup will wait,
`tapectl` exits 75 ("catalog busy") and the wrapper logs "catalog busy, no
backup this run" instead of a failure. To move the time, use a drop-in for the
timer, as for the services above: `sudo systemctl edit tapectl-backup.timer`,
then under `[Timer]` an empty `OnCalendar=` line (it clears the unit's own) and
your `OnCalendar=` after it, then `sudo systemctl restart tapectl-backup.timer`.
An edit of `contrib/systemd/tapectl-backup.timer` in the checkout would be lost at
the next `git checkout` of a release.

**The wrapper.** `/usr/local/bin/tapectl-op` runs tapectl as the service user:
`sudo -u tapectl -H /usr/local/bin/tapectl "$@"`. It is installed by
`install-systemd.sh` (so by step 14), rendered with the user and binary you gave
it, and skipped when the service user is the account running the installer.
`tapectl-op audit`, `tapectl-op status`, and so on.

A **tape command** is the exception: `volume write`, `resume`, `verify`,
`read-slices`, `compact-read`, `init` and
`identify`; `restore unit`, `file`, `volume` and `raw-volume`; `cartridge erase`;
`collection run`; `catalog rebuild`; and `drive poll` and
`eject` (ADR-0012 items 58 and 196). They move or read the tape. The drive wants
an even feed, and a busy host starves it (a write once used 1.505 bytes of tape
per byte of data, #426). A process cannot raise its own priority, so the wrapper raises
it as root and then drops to the service user:

```sh
sudo nice -n -10 ionice -c2 -n0 runuser -u tapectl -- /usr/local/bin/tapectl "$@"
```

`-10` and `-c2 -n0` are the defaults of `--tape-nice` and `--tape-ionice`
(`TAPE_NICE` and `TAPE_IONICE` in the environment or a profile); the values are
baked into the wrapper when the installer renders it, and an empty `--tape-nice`
turns the raise off. The wrapper finds the command from the first two words that
are not options (`--home X` and `--config X` skip their value), so
`tapectl-op volume info write` — a volume *labelled* `write` — stays at normal
priority, as does everything that is not in the list above. `runuser` gives
tapectl the same user, groups and `HOME` that `sudo -u -H` does, so the command
finds the same home and the same drive. `tapectl-drive-poll.service` carries the same priority as
`Nice=`, `IOSchedulingClass=` and `IOSchedulingPriority=`; systemd applies it as
root before it drops to `User=`. The audit and backup units are unchanged.

The raise needs **root's** sudo, which is not the rule a prep script such as
`home2-prep.sh` installs (that one lets you run commands *as the service user*
without a password). So
`tapectl-op` raises when `sudo -n` allows it, asks for your password when there
is a terminal to ask on, and otherwise runs the command at normal priority and
says so on stderr. A hand-typed `tapectl-op volume verify` therefore prompts for
your password if your sudo ticket is not fresh; run `sudo -v` first when you
want it unattended. `scripts/check-tapectl-op.sh` proves all of this without a
tape, against a probe in place of tapectl.

Checking: `systemctl list-timers --all 'tapectl-*'`,
`systemctl status tapectl-backup.service`, `journalctl -u tapectl-audit.service -n 50`,
`sudo ls -l /var/backups/tapectl` (the directory is the service user's, 0700, so
a plain `ls` as you is refused).

---

## 8. Getting the catalog back

Three sources, from cheapest to last resort. Which one you take depends on
what you hold, not on how bad the loss is. [Keys and recovery](keys-and-recovery.md#recovery-runbooks)
(runbook C, the catalog gone, and runbook D, a `db backup` copy) is the
procedure; where they differ, the runbooks hold. This is the short form for a
host run by a service user, with the ordering trap spelled out.

**Rule for all three: the home first, then the keys, then the rows.** `db
import` replaces the *entire* live database, so anything you rebuilt or
registered before importing is gone afterwards.

### 8a. From a `db backup` copy (the daily timer, §7)

The home still exists and holds the keys; only the catalog is damaged or lost.

```bash
sudo ls -l /var/backups/tapectl/                                # newest tapectl-<stamp>.db (the dir is 0700, the service user's)
sudo -u tapectl -H tapectl db import /var/backups/tapectl/tapectl-20260924T030000Z.db
sudo -u tapectl -H tapectl db fsck                              # every import is followed by this
sudo -u tapectl -H tapectl audit                                # what the restored catalog says is overdue
```

`db import` is an ADR-0008 Tier-2 gate: it states that it overwrites the live
database and asks; `-y` answers for a scripted run; `--dry-run` previews. It
runs whatever state the live catalog is in (missing, empty, not a database,
failing its integrity check), so nothing is moved aside first. It checks the
backup before it replaces anything and refuses, by name, one that fails SQLite's
integrity check, one that is not a catalog of tapectl's, and one of a newer schema
than this tapectl's (an older one is migrated by the next command). The catalog
it replaces is kept beside it as `tapectl-replaced-<UTC stamp>.db`, and the
output names it; remove it once the imported catalog has proved itself. The
backup is copied as it is, with no foreign key checked — hence the `fsck`. If
`fsck` reports the integrity check failing, `db fsck --repair` refuses and
deletes nothing: import an older backup instead. A
copy made with `TAPECTL_BACKUP_INCLUDE_KEYS=1` has a `tapectl-<stamp>.keys/`
directory beside it; copy its files into `keys/` (owner `tapectl`, mode 0600)
if the home's own `keys/` is what was lost.

**An older backup forgets what happened after it.** A volume retired, erased or
quarantined since the backup counts as a live copy again: the import lists those
it can see before it asks, and `audit` names them until `db settle-import`. And a tape written since is unknown to the catalog, so a snapshot made
before that tape is rebuilt can take a version number the tape already holds for
other content. Before any `snapshot create`, `stage create`, `collection run`,
`unit remove`, `volume retire` or `cartridge erase` (hold any scheduled `collection run`
until it is done): rebuild from every tape written
or changed since the backup (`catalog rebuild --from-volume`), and give up
again every volume given up since (`volume retire <label>`; a full `volume
verify <label>` for one that had been quarantined). The steps, and how the
kept `tapectl-replaced-<UTC stamp>.db` lists those volumes, are in
[Keys and recovery, runbook D](keys-and-recovery.md#d-restore-the-catalog-from-a-db-backup-copy).

### 8b. From the heir kit

The home is gone. You hold the printed cover sheet (escrow public key, the
hand-written secret) and the kit's `catalog.db.age`. In this order:

1. Build a home that carries the **original** escrow identity: run
   `scripts/first-run.sh --to 8` (with the host's `--profile`, if it has one),
   interactively (under `--auto` there is no adoption prompt, and step 7 refuses
   without `ESCROW_PUBLIC_KEY` or `--escrow-public-key`, §6), and answer step 7's
   adoption prompt with `escrow.pub`, derived from the hand-written secret
   (`age-keygen -y escrow.key > escrow.pub`; its `sha256sum` is the sheet's
   FINGERPRINT) — or by hand, `init --operator <name> --escrow-public-key
   escrow.pub` (§6; as the service user `init` refuses without `--operator`). Stop after step 8. Step 9 writes a new kit, by
   default into `~/heir-kit`, and overwrites the `catalog.db.age` you are
   about to decrypt if it is there (the step asks first only when a
   `COVER.txt` is there too). Steps 10–13 would register locations, tenants,
   units and a first tape in a database that step 3's import replaces. Step
   8's drive entry is in `config.toml`, which the import leaves alone.
2. Put the private keys back into `keys/` from a copy of the home (§9). The
   kit does **not** contain them: the database stores public halves only. If
   no copy exists, the escrow secret still opens every tape (it is a recipient
   of every slice), so the data is recoverable — through `RESTORE.sh --key`
   or `catalog rebuild --key <escrow secret file>` and then `restore unit --key <escrow secret
   file>` — but the tenants' own key
   files are not, and new tapes for those tenants will be encrypted to keys
   you generate afresh.
3. Decrypt and import the bundle, then fsck. Run this in the directory that
   holds the kit's `catalog.db.age`. The service user cannot read a kit
   directory (yours, 0700, §3 row 9), and usually not your home either, and
   `db import` reports a file it cannot reach as `import source not found`,
   so the decrypted copy goes to it through its own home:
   ```bash
   age -d -i escrow.key -o catalog.db catalog.db.age      # escrow.key: the secret, alone on one line
   sudo install -o tapectl -m 0600 catalog.db /var/lib/tapectl/catalog-import.db
   sudo -u tapectl -H tapectl db import /var/lib/tapectl/catalog-import.db
   sudo -u tapectl -H tapectl db fsck
   sudo rm /var/lib/tapectl/catalog-import.db
   shred -u catalog.db                                          # the whole catalog, in the clear
   ```
   The import names the kit's volumes as ones it cannot judge: the catalog step 1
   made has no record of them, so whether one was retired, erased or quarantined
   since the kit was made only your own record says. Each counts as a copy. After
   step 4, give up again what is gone (`tapectl volume retire <label>`), then say
   that you have looked: `sudo -u tapectl -H tapectl db settle-import`. `audit`
   warns until then.
4. Rebuild the tapes sealed after the kit was made. The imported catalog has
   no row for them, so neither `volume list` nor `audit` can name them; the
   shelf is the list. The simplest route is `catalog rebuild --from-volume
   --device <by-id> --key <operator or escrow secret key> [--label <L>]` on
   **every** cartridge you hold, once each, any order: it inserts what is
   missing, and changes a row it finds only to bind the cartridge (recording a
   chip serial the row lacked), to mark a volume displaced by a re-initialised
   cartridge `erased`, or, with the escrow key, to attest escrow coverage —
   printing a line for each ([Keys and recovery](keys-and-recovery.md), runbook C,
   step 7). Running it on a cartridge the catalog already has is safe. The narrower route: `volume list` shows every
   volume the kit's catalog knew (the cover sheet's "Sealed cartridges known
   at generation time" counts the sealed ones), `volume identify --device
   <by-id>` prints the label of the cartridge that is loaded, and only the
   cartridges missing from the list need the rebuild.
5. Regenerate the kit and finish the install: `scripts/first-run.sh --from 9
   --device /dev/tape/by-id/scsi-<SERIAL>-nst`, or on a host with a profile
   `scripts/first-run.sh --profile contrib/hosts/<host>.profile --from 9` (the
   profile names the device). Step 9 is the kit refresh of
   §7, "After a session" (answer y), and §6 says what the later steps do over
   a home that already has rows. Until the kit is regenerated, what `audit` says
   about the kit on this catalog (`escrow_kit_stale`, `escrow_kit_missing`) is
   not a list of tapes to rebuild: the kit's catalog was copied before the kit
   recorded its own generation, so the imported catalog measures against the
   kit *before* this one (or, for a first kit, against none), and its stale
   count can include tapes it already lists.
6. Destroy the typed secret: `shred -u escrow.key`. The escrow secret must not
   stay on a machine; keep `escrow.pub`, its public half (runbook C, step 10).

### 8c. From the tapes alone

No home, no kit, but a key that opens the operator envelope — the operator's
or the escrow secret — and the cartridges. The rebuild does not recover the
escrow *identity* from the tape; it compares what it finds against the one
the catalog has registered, so register it first:

- you hold the escrow **secret**: its public half is
  `age-keygen -y escrow.key > escrow.pub` (age 1.3 or later);
  `init --operator <name> --escrow-public-key escrow.pub`, as in 8b;
- you hold only the operator key and do not know the escrow public key:
  `init --operator <name> --no-escrow` now, and `key import --escrow escrow.pub`
  the day you find it (it refuses only while one is already registered). Until then escrow
  coverage cannot be confirmed for anything, and `audit` does **not** say so:
  with no escrow identity registered it skips its escrow checks, so a clean
  `audit` says nothing about escrow, and `catalog locate` shows `-` in its Escrow
  column ([Keys and recovery](keys-and-recovery.md), runbook C, step 3).

Then `catalog rebuild --from-volume --device <by-id> --key <key>` per
cartridge. A tenant with only their tenant key needs no catalog at all:
`tapectl volume identify --device <by-id>` and the tape's own `RESTORE.sh`
(operator guide, "If you hold a tenant key").

When the rebuilds are done, `shred -u escrow.key` if you typed the escrow secret
into one: it must not stay on a machine.

---

## 9. Moving to a new host

What travels is the **home**, the **keys** (inside it) and the **config**
(inside it). What does not travel is everything that is a fact about the old
host.

**Copy** — with no tapectl running (WAL sidecars; check `systemctl list-timers
'tapectl-*'` and that no `volume write` is in flight), preserving ownership:

```bash
# old host
sudo tar -C /var/lib/tapectl -cpf /media/usb/tapectl-home.tar --exclude='.tapectl/staging/*' .tapectl
sudo -u tapectl -H tapectl db backup /var/lib/tapectl/tapectl-catalog.db   # a second, independent copy of the catalog (refused if the file exists: a backup never overwrites one)
sudo mv /var/lib/tapectl/tapectl-catalog.db /media/usb/
# the heir kit directory (~/heir-kit) and the paper stay yours either way
```

The `--exclude` keeps the empty `staging/` directory and leaves out its
contents: after a fresh `init` the staging directory is `<home>/staging`
(§4), and after a write it still holds that tape's encrypted slices, up to a
full tape's worth. A staging directory outside the home is not in the tarball
at all. The catalog copy is written into the service user's home first and
moved onto the medium as root, because a stick mounted by root is not
writable by the service user.

Treat that tarball as the keys themselves: it is every private key in the
archive. Wipe the medium when the move is done.

**Do not copy**: the staging directory (ephemeral; re-stage), the first-run
state under `~/.local/state/tapectl/` (the rehearsal marker is proof about one
binary on one host — earn it again), the systemd units (re-render them for the
new host), the ACLs (per filesystem; step 11 re-grants), the `tape` group
membership (step 6), and `device_sg` (derived; nothing to copy).

**On the new host** (a profile names one host's drive and paths, so a new host
needs its own; if it has one, add `--profile contrib/hosts/<new host>.profile` to
steps 1 and 3 and to every run after them):

1. `scripts/first-run.sh --to 5` — toolchain, tools, binary, tests, the
   service user (its uid may differ; ownership is fixed in the next step).
2. Put the home in place:
   ```bash
   sudo tar -C /var/lib/tapectl -xpf /media/usb/tapectl-home.tar
   sudo chown -R tapectl:tapectl /var/lib/tapectl/.tapectl
   sudo chmod 0700 /var/lib/tapectl/.tapectl
   ```
3. `scripts/first-run.sh --from 6` — the drive by serial; step 7 finds the
   home initialised and probes the config (§6); step 8 cross-checks the
   drive entry; step 9 asks before regenerating the
   kit; step 11 re-grants the ACLs and adopts the dotfiles; step 12 rehearses
   this host's binary; step 14 installs the timers with `--backup-dir` on the
   new host's second disk.
4. `sudo -u tapectl -H tapectl config check && sudo -u tapectl -H tapectl db fsck && sudo -u tapectl -H tapectl audit`.

The escrow identity travels inside `tapectl.db` and needs nothing from you;
the escrow *secret* is on paper only and is not in the tarball.

---

## 10. Upgrading in place

An upgrade keeps the home, the keys, the catalog and the tapes. The binary is
replaced, and the catalog moves forward at the new binary's first open.
`scripts/first-run.sh --upgrade` runs the whole of it (ADR-0012 item 192), on a
host `first-run.sh` installed, from a checkout of the release:

```bash
git fetch --tags
git checkout v<new>
scripts/first-run.sh --profile contrib/hosts/<host>.profile --upgrade
```

On a host installed without a profile, leave `--profile` out. `<old>` and `<new>`
below are the two versions, such as `2.2.0` and `2.2.1`.

**Upgrades start from 2.2.0.** There is no upgrade from a release before 2.0.0
(ADR-0012 item 258(c)): 2.0.0 reads and writes Layout 3 and one baseline schema
only. A Layout 2 tape is read with 1.9.2 or with its own `RESTORE.sh`. And there is
no upgrade from 2.0 or 2.1 to 2.2.0 or later (item 337): their homes hold X25519
tenant, operator and escrow keys, 2.2.0 writes only to post-quantum keys, and no
command replaces an escrow identity. 2.2.0 opens such a home and reads it, but
refuses every write from it by name. `--upgrade` refuses an installed tapectl below
2.0.0, and an installed 2.0.x or 2.1.x, by name, before it changes anything. The way
from either is a fresh start: a new catalog, new keys (the escrow included), new
units and new cartridges ([2.2.0's notes](releases/2.2.0.md)). 2.2.0 still reads
every tape 2.0 and 2.1 wrote, and so does each tape's own `RESTORE.sh`.

**A fresh start over a 1.x, 2.0 or 2.1 install** (ADR-0012 items 244, 245, 269, 337), in this order:

1. `scripts/install-systemd.sh --uninstall`, and check that nothing of tapectl is running.
2. Build the host's tar if its own is below the floor ("The writer's tar", §1).
3. Move the old home, the old backups and the old staging aside: a 1.x catalog is refused,
   a 2.0 or 2.1 one is read but never written from, and step 7 runs `init` only when the
   home has no catalog. Keep tapectl 1.9.2 for as long as a Layout 2 tape of yours is
   unread.
4. Every key is new, the escrow included: 2.2.0 adopts only post-quantum keys, and every
   key 1.x, 2.0 and 2.1 made is X25519 (item 336 retires the old escrow paper; keep it with
   the old tapes, which it still opens). Leave `ESCROW_PUBLIC_KEY` empty and pass
   `--mint-escrow` (or run step 7 without `--auto`), with paper ready for the new secret.
   Delete the units' `.tapectl-unit.toml` dotfiles first, so that `collection sync` mints
   new unit identities.
5. Run `scripts/first-run.sh` from step 1 (§2). A cartridge of Layout 2 in the drive is
   refused at step 13's `volume init` and `cartridge erase` offers to erase it: type its
   label. Nothing of it is read.

`docs/handoff.md` is this path on home2. The harness
that proves this procedure on mhvtl, `scripts/upgrade-mhvtl.sh`, installs the
previous release tag and upgrades it, so it needs a v2.x tag to start from: while
the newest tag before HEAD is below `v2.0.0` it exits at once with a message
saying so. 2.2.0 has no predecessor it upgrades from (item 337), so the harness is
not part of 2.2.0's chain; it runs again from 2.2.1, upgrading from `v2.2.0`.

**Before you start.**

- **Work inside tmux.** The rehearsal (step 9) runs for minutes, and a dropped
  session stops the upgrade there. Running `--upgrade` again resumes it.
- **Have a test cartridge at hand** for the rehearsal: one this catalog has never
  seen, which it erases. Step 12 refuses a cartridge whose chip serial, claimed
  serial or barcode the catalog knows, and names it. So never `cartridge erase`,
  `volume init` or `cartridge register` the test cartridge through the production
  catalog: once a row records it, no rehearsal takes it again, and no command
  removes a cartridge's row.
- **Have the Heir Kit's media at hand** for step 10's new kit.
- **There is no downgrade past a migration.** An older binary refuses a catalog
  that is ahead of its migration list. The way back is the binary and the backup
  the upgrade keeps (step 13).
- You can skip releases from 2.2.0 on: a release contains the ones before it, and
  step 7 shows the "Upgrading" notes of every release after yours.

**The steps.** Each one checks what an earlier run already did and does not do
it twice, so a run that stopped is resumed by running `--upgrade` again;
`--from N` and `--to N` take these numbers. A step that fails stops the run.

| Step | What it does | By hand, for reference |
|---|---|---|
| 1 | Preflight, always run: no tapectl command or tapectl unit running; the installed tapectl not a 2.0.x or 2.1.x (item 337), before the checkout is looked at; the checkout exactly an annotated `v<new>` tag, with no change to a tracked file; `<new>` newer than the installed tapectl, which is not below 2.0.0; release notes for `<new>`; no write session interrupted (a crash or a Ctrl-C left one owed a `volume resume`): finish it with the installed binary, `volume resume <label>` (or end it with `volume abort <label>`), first. A `status` that cannot tell (the catalog busy, say with the backup timer, or unreadable) refuses too, naming why | `tapectl-op status` (it names any interrupted write session), `git describe --exact-match` |
| 2 | Back up the catalog with the OLD binary to `<backup dir>/tapectl-pre-<new>.db` and check the copy (schema and SQLite's integrity check, read-only). A backup an earlier run took is reused only with its age stated, and, while the old binary is still installed, only if it is under an hour old (`TAPECTL_UPGRADE_BACKUP_MAX_AGE`, in seconds); an older one is replaced by a new copy | `tapectl-op db backup <backup dir>/tapectl-pre-<new>.db` |
| 3 | Keep the old binary as `/usr/local/bin/tapectl-<old>` | `sudo cp -p /usr/local/bin/tapectl /usr/local/bin/tapectl-<old>` |
| 4 | Build the release binary from the tag and install it; refuse a binary that is not a build of the tag. Steps 4 and 5 refuse to run without step 2's backup and step 3's kept binary (`--from 4` after a run that skipped them is refused) | `scripts/first-run.sh --from 3 --to 3` |
| 5 | `config check`, the new binary's first open: it applies the migrations, and the schema is printed before and after | `tapectl-op config check` |
| 6 | Step 14 again: the units, the wrapper and the timers. Each installed file it leaves alone is reported `unchanged` | `scripts/first-run.sh --from 14 --to 14` |
| 7 | Stop at the "Upgrading" notes of every release after `<old>` up to `<new>`: what only that release asks (a config key, a tool), done by you. Enter goes on | `docs/releases/` |
| 8 | Look: `status`, `audit`, `report failed-stages` | |
| 9 | Step 12 again: the rehearsal of the installed binary on the test cartridge, with the drive-poll timer stopped for it and started again | `scripts/first-run.sh --from 12 --to 12` |
| 10 | Step 9 again: regenerate the Heir Kit, and check that its `tapectl-<new>` is the installed binary and that `COVER.txt` names its sha256 | `scripts/first-run.sh --from 9 --to 9` |
| 11 | Start `tapectl-backup.service` once, so a copy made by `<new>` lands in the backup directory. The step says whether a copy was written, or that the service exited 75 (catalog busy) and wrote none | `sudo systemctl start tapectl-backup.service` |
| 12 | Tidy: list what earlier runs left behind, by group with its size (candidate build directories `~/tapectl-<version>-<commit>`, older rehearsal homes under the work directory, another Heir Kit under your home, catalog copies in a backup directory the daily backup no longer uses, rollback binaries older than the newest). A group is removed only when you type `remove`, never under `--auto`. The home, the kit directory, the backup directory, the checkout, the installed binary and the newest kept one are never listed | |
| 13 | Print the rollback | |

The backup goes where the daily backup goes: the profile's `BACKUP_DIR` or
`--backup-dir`, else the directory the installed `tapectl-backup.service` names.
With neither, the upgrade refuses before anything changes.

What the script does not know stays in each release's notes: the migration
numbers, config keys to set, new tool dependencies, which releases may be
skipped, and what an older reader of the tapes refuses. After step 10, print the
new `COVER.txt`, put the new `catalog.db.age`, `RESTORE.sh`, `tapectl-<new>` (and the
kit's `age`, `age-keygen` and `age-LICENSE`) on the media in each envelope ([Keys and recovery, "The Heir Kit"](keys-and-recovery.md#the-heir-kit)),
and destroy the sheets they replace: an older kit's tapectl may refuse the tapes
the new one writes.

**Rolling back.** Step 13 prints the commands. With the timers stopped, import
the backup from step 2 while the NEW binary is still installed, then put the
kept binary back and check the catalog with it. The order matters: an older binary
opens the catalog before every command, its `db import` included, and refuses a
catalog a newer one has migrated, so the old binary's own `db import` would be
refused. (This one's `db import` runs whatever state the catalog is in, §8a.) Whatever
the catalog recorded after step 2 is lost, and the old binary may refuse a tape
the new one wrote in between. If a tape was written, or a volume retired, erased or
quarantined, in between, §8a's "An older backup forgets" applies before anything else
is run.

The binary alone is not the whole rollback. Step 6 installed `<new>`'s wrappers
(`/usr/local/lib/tapectl/`, among them the daily backup's), and a wrapper may call
a spelling `<old>` does not have, as a release that renamed a flag did. After a rollback to `<old>` with `<new>`'s wrapper in place
every nightly backup fails, in the journal only. So `<old>`'s own step 14 puts its
wrappers back, from a checkout of `<old>`'s tag, before the timers start again.
Step 13 prints the commands with your arguments.

```bash
sudo systemctl stop tapectl-audit.timer tapectl-backup.timer tapectl-drive-poll.timer
tapectl-op db import <backup dir>/tapectl-pre-<new>.db
sudo cp -p /usr/local/bin/tapectl-<old> /usr/local/bin/tapectl
tapectl-op db fsck
git checkout v<old>
bash scripts/first-run.sh <your usual arguments> --tapectl /usr/local/bin/tapectl --skip-build --skip-tests --from 14 --to 14
sudo systemctl start tapectl-audit.timer tapectl-backup.timer tapectl-drive-poll.timer
```

---

## 11. Uninstall

Two layers. `install-systemd.sh --uninstall` removes what step 14 added and
nothing else; the rest is deliberate, by hand, in this order.

```bash
# 1. the timers, their wrappers and tapectl-op (disables and stops the timers,
#    removes the six units and any drop-ins, /usr/local/lib/tapectl/, the wrapper,
#    the bash completion and the man pages, daemon-reloads)
scripts/install-systemd.sh --uninstall

# 2. the binary, the older ones an upgrade kept (tapectl-<version>), the home
#    pointer (with the home it names; --uninstall keeps it) and its directory
sudo rm -f /usr/local/bin/tapectl /usr/local/bin/tapectl-[0-9]*
sudo rm -f /etc/tapectl/home
sudo rmdir /etc/tapectl
#    the tape lock's directory, and the tmpfiles.d rule that makes it again at
#    every boot (step 6)
sudo rm -f /etc/tmpfiles.d/tapectl.conf
sudo rm -f /run/tapectl/tape.lock && sudo rmdir /run/tapectl

# 3. the ACL grants on every unit tree (per tree; -b strips ALL ACLs from the
#    tree — use -x u:tapectl to remove only tapectl's entries)
sudo setfacl -R -x u:tapectl /data/alice/photos
sudo setfacl -R -d -x u:tapectl /data/alice/photos
#    ancestors got a traverse-only entry:
sudo setfacl -x u:tapectl /data/alice /data
#    so did each ancestor of the kit directory the service user could not enter
#    (step 9) — for ~/heir-kit, your home. Do this before step 6: once the user
#    is gone the entry shows as a bare uid and u:tapectl no longer names it.
sudo setfacl -x u:tapectl ~
#    the ops group (OPS_GROUP, step 7), where the profile named one: its
#    traverse entries on each directory above the home first, for the same
#    reason, then the group (here tapectl-ops, home /srv/archive_meta/tapectl)
sudo setfacl -x g:tapectl-ops /srv/archive_meta
sudo groupdel tapectl-ops
#    the unit dotfiles, if the trees are leaving tapectl for good:
sudo find /data -name .tapectl-unit.toml -delete

# 4. the staging directory (encrypted slices only; nothing here is the sole copy
#    of anything). [staging] directory names it; when that is inside the home
#    (a fresh init's <home>/staging), step 6 removes it and there is nothing to do
sudo sed -n '/^\[staging\]/,/^\[/s/^directory *= *//p' /var/lib/tapectl/.tapectl/config.toml
sudo rm -rf /scratch/tapectl-staging  # the directory printed above, when it is outside the home

# 5. the backups — ONLY once you hold a heir kit or another catalog copy you trust
sudo rm -rf /var/backups/tapectl

# 6. the operator's sudoers rule, where a prep script installed one (home2-prep.sh does),
#    then the service user and its home — the home holds every private key; the
#    heir kit and the paper are what remain of the archive's identity after this
sudo rm -f /etc/sudoers.d/tapectl-operator
sudo userdel --remove tapectl          # removes /var/lib/tapectl

# 7. your own state (log, rehearsal markers) and the kit files on disk
rm -rf ~/.local/state/tapectl
rm -rf ~/heir-kit                      # the PRINTED, sealed kit is the artifact; this was the source

# optional, and left alone by everything above: rustup (~/.cargo), age
# (/usr/local/bin/age, age-keygen), the apt packages, your membership of the
# tape group (sudo gpasswd -d $USER tape)
```

Tapes are not affected by any of this. A sealed volume is self-describing: with
`mt`, `dd`, `age` (1.3 or later for a tape 2.2.0 wrote), `tar`, a few more coreutils (File 1 lists them; `gzip`, `xz` or `zstd` for a unit stored compressed) and a key,
`RESTORE.sh` off the tape restores it on a machine that has never seen tapectl (operator guide, "Disaster Recovery").

---

## 12. After an install — the five-minute check

```bash
tapectl --version                                   # note it; the rehearsal marker is per binary
sudo -u tapectl -H tapectl config check             # config loads; the two device nodes name one drive
sudo -u tapectl -H tapectl db fsck
sudo -u tapectl -H tapectl audit                    # 0 clean, 1 warnings, 2 violations — all fine on day one
systemctl list-timers --all 'tapectl-*'             # the three timers, next elapse shown
sudo systemctl start tapectl-drive-poll.service && journalctl -u tapectl-drive-poll.service -n 20
sudo systemctl start tapectl-backup.service && sudo ls -l /var/backups/tapectl
ls -l ~/.local/state/tapectl/rehearsal-ok-*         # the step-12 marker for THIS binary
```

If `tapectl-op` is installed, the three `sudo -u tapectl -H tapectl` lines are
`tapectl-op …`.

Then one copy that neither the daily backup nor the Heir Kit makes: the private
keys, off this machine. Write it to a medium the service user can write and that
you keep as safe as the escrow paper, and again after each `key rotate` or
`tenant add` ([What your backups contain](keys-and-recovery.md#what-your-backups-contain)):

```bash
sudo -u tapectl -H tapectl db backup /media/usb/tapectl.db --include-keys
```
