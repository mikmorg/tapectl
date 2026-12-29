# Configuration

This page covers everything you can configure in tapectl. That means every table and
key in `config.toml` with its default and the commands that read it, the per-unit
`.tapectl-unit.toml` dotfile, archive sets and how a unit's policy is worked out,
the environment variables tapectl reads, and how to check a configuration before you
rely on it. Defaults and behaviour here are taken from the source, not from the
original design document. Where the two disagree, this page describes what the
code does.

> [!NOTE]
> On a host installed from the package and set up with `tapectl setup --system`, tapectl
> runs as a service user, and every `tapectl …` command on this page is written
> `tapectl-op …` there. That install keeps its configuration at
> `/etc/tapectl/config.toml`, and the file's [`[paths]`](#paths) table says where the
> catalog, the keys and the logs are. See [Install](install.md).

## Contents

- [Where the configuration lives](#where-the-configuration-lives)
- [Rules for the whole file](#rules-for-the-whole-file)
- [Editing from the command line: `config get`, `set`, `add`, `remove`](#editing-from-the-command-line-config-get-set-add-remove)
- [`config.toml` reference](#configtoml-reference)
  - [`[paths]`](#paths) · [`[tar]`](#tar) · [`[staging]`](#staging) · [`[defaults]`](#defaults) ·
    [`[[backends.lto]]`](#backendslto) · [`[[archive_sets]]`](#archive_sets) ·
    [`[[collections]]`](#collections) · [`[discovery]`](#discovery) ·
    [`[compaction]`](#compaction) · [`[logging]`](#logging) ·
    [`[host_check]`](#host_check) · [`[health]`](#health) · [`[ops]`](#ops)
  - [Keys that are accepted but do less than their name says](#keys-that-are-accepted-but-do-less-than-their-name-says)
- [Example: a single-drive home setup](#example-a-single-drive-home-setup)
- [Example: collections, archive sets and a host check](#example-collections-archive-sets-and-a-host-check)
- [The per-unit dotfile: `.tapectl-unit.toml`](#the-per-unit-dotfile-tapectl-unittoml)
- [Policy resolution](#policy-resolution)
- [Host values outside `config.toml`: `/etc/default/tapectl`](#host-values-outside-configtoml-etcdefaulttapectl)
- [Environment variables](#environment-variables)
- [Validating a configuration](#validating-a-configuration)
- [Related pages](#related-pages)

## Where the configuration lives

tapectl keeps five things: `config.toml`, the catalog (`tapectl.db`), the keys (`keys/`),
its working folders (`stage-reports/`, `locks/`, `tmp/`) and the session logs. There are
two layouts, and the config file itself says which one an archive has.

**One folder, the home.** A `config.toml` with no `[paths]` table has everything beside
it. This is what `tapectl init` and `tapectl setup` make, in `~/.tapectl` by default, and
it is every archive made before 2.6.0. Nothing about it changes in 2.6.0.

**Standard places.** A `config.toml` with a [`[paths]`](#paths) table says where the rest
is. `tapectl setup --system` makes this layout on a host with a service user
([Install](install.md)).

| | One folder (a single-user home) | Standard places (a host with a service user) |
|---|---|---|
| `config.toml` | `~/.tapectl/config.toml` | `/etc/tapectl/config.toml` |
| the catalog, `keys/`, `stage-reports/`, `locks/`, `tmp/` | `~/.tapectl/` | `/var/lib/tapectl/`, or what `[paths] state` names |
| the session logs | `~/.tapectl/logs/` | `/var/log/tapectl/`, or what `[paths] logs` names |
| staging | `[staging] directory`, by default `~/.tapectl/staging/` | `[staging] directory`, where the setup was told |

On this page **the home** is the folder that holds the catalog and the keys: the one
folder of the first layout, the state folder of the second. Where an example on this page
prints `~/.tapectl/config.toml`, a host with a service user prints
`/etc/tapectl/config.toml`.

### Which archive a command works on

tapectl picks the config file, and with it the archive, in this order. The first rule
that applies wins:

| Order | Source | Notes |
|---|---|---|
| 1 | `--home <dir>` | Explicit, on any command. The config file is `<dir>/config.toml`. An empty value is refused. |
| 2 | `TAPECTL_HOME=<dir>` | Same as `--home`. An empty value counts as unset. A value that is not valid UTF-8 is refused, so tapectl never silently falls back to `~/.tapectl`. |
| 3 | `--config <file>` on its own | The config file is `<file>`. When it has no `[paths]` table the home becomes its **parent directory**, and tapectl prints a notice saying so; a file with a `[paths]` table prints none. Use `--home` when you mean a different archive. Give `--config` together with `--home` only to pick a different file for that home; when that file's `[paths] state` is another folder, two archives are named and the command is refused. `tapectl-op` and the scheduled jobs always pass `--config /etc/tapectl/config.toml`, so they never depend on the rules below. |
| 4 | `$HOME/.tapectl`, when it exists | The account's own home. If `HOME` is unset or empty, tapectl refuses and tells you to use `--home` or `TAPECTL_HOME`. It never guesses `/root/.tapectl`. This matters for cron, systemd and container runs. |
| 5 | the system config `/etc/tapectl/config.toml`, when it exists (2.6.0) | Only for an account with no `~/.tapectl` of its own. It is how a member of the [`[ops]`](#ops) group runs a plain `tapectl status` on a host with a service user. As root it is never used: on a host that has one, root is refused unless `--home` or `TAPECTL_HOME` names the home, the state folder itself. Run `tapectl-op <command>` instead. `host check`, `--help`, `--version` and `completions` are not refused. |
| 6 | the home pointer `/etc/tapectl/home` | As rule 5, for a host that a release before 2.6.0 installed: the file holds one absolute path, the home of that install. 2.6.0 reads it and never writes it, and step 1 of `tapectl setup --system` removes it after a yes, once it names no archive. `TAPECTL_HOME_POINTER` names another file. |
| 7 | `$HOME/.tapectl` | The default, where `tapectl init` makes a new archive. |

**After the config file is chosen, by any of these rules, its `[paths]` table is read**
and places the state and the logs. So `--home`, `TAPECTL_HOME` and `--config` mean what
they always meant for a file without the table, which is every file made before 2.6.0.

### What it refuses, and what to do

Each of these is a refusal that names the file or the folder. tapectl never falls through
to another archive instead.

| It says | Why | What to do |
|---|---|---|
| `the config file … is not valid TOML …, so tapectl cannot tell where this archive is`, or `[paths] is not a table of state and logs` | Without its `[paths]` table tapectl cannot tell where the archive is, and looking beside the file would be a guess. Every command stops, except `config check` and `setup`. A key at fault elsewhere in the file stops every command too, as before. | `tapectl-op config check` names every problem at once. Fix the key it names, by hand. |
| `the config file … cannot be read` | The system config is open to the service user and to members of `tapectl-ops`. | Run `tapectl-op <command>`, or log in again when you were added to the group just now. An archive of your own is named with `--home <dir>`. |
| `this host's system config … is not there` | A command named it with `--config`, as `tapectl-op` does, and it does not exist. | On a new host, `tapectl setup --system` writes it. On a host that was set up, the file is lost: put it back from a copy. |
| `the state folder … does not exist …: is its filesystem mounted?` | tapectl never makes the state folder. A missing one is most often a disk that is not mounted, and a new folder there would put a second, empty archive on the disk below. | Mount the filesystem, or correct `[paths] state`. On a new host, `tapectl setup --system` makes the folder. |
| `tapectl is not initialized at …: there is no catalog` | An archive is known by `<state>/tapectl.db`. | On a host with a service user, `tapectl setup --system`; in a single-user home, `tapectl init` or `tapectl setup`. If the folder holds `keys/` and no catalog, the catalog is lost, not new: see [Keys and recovery](keys-and-recovery.md#recovery-runbooks). |
| `two archives answer for this account` | The account that owns the state folder (the service user) also has a `~/.tapectl`. It is checked only where the `~/.tapectl` would win, so `tapectl-op` never meets it, and not when the two are the same folder: a config whose `[paths] state` names that `~/.tapectl` is one archive ([install.md](install.md) §10, "A host the old script installed"). | Name the one you mean, as the message shows, and move the stray `~/.tapectl` out of that account's home once you have looked at what it holds. |
| `this command names two archives` | `--home` (or `TAPECTL_HOME`) names one folder and the `[paths] state` of the file `--config` names is another. | Give one of the two. |
| refusing to run as root | Root never acts on the service user's archive: files it made there would lock the service user out. | `tapectl-op <command>`. |
| a `[paths]` value is not an absolute path, or `[paths]` has a key other than `state` and `logs` | The file does not load. | Give whole paths, starting with `/`. |
| the home pointer cannot be read, is empty, holds more than one line, or names a path that is relative, missing, not a directory or out of reach | A pointer that is there must be right. | Fix or remove `/etc/tapectl/home`, or name the home with `--home` or `TAPECTL_HOME`. |
| `HOME` is not set | There is no `~/.tapectl` to default to. | `--home <dir>` or `TAPECTL_HOME=<dir>`. |

`tapectl status` and `tapectl config check` print the home in use and the rule that
chose it (`home: /srv/tapectl (named by TAPECTL_HOME)`). On a host with a service user
a member of `tapectl-ops` sees `home: /var/lib/tapectl (named by the system config
/etc/tapectl/config.toml)`, and `tapectl-op`, which names the file itself, says `(placed by
[paths] in /etc/tapectl/config.toml)`. `config check` also reports each folder and its
mode. A command that finds no catalog there says the same in its error:

```text
error: tapectl is not initialized at /srv/tapectl: there is no catalog /srv/tapectl/tapectl.db there. The home was chosen because TAPECTL_HOME named it. TAPECTL_HOME is set, so the archive is meant to be there already: check that it names the directory holding tapectl.db.
```

`tapectl init` creates the home and writes a complete `config.toml` holding every
default. It also appends two commented-out examples: a `[[backends.lto]]` block and a
`[host_check]` block. It writes no drive, archive set or collection, so you can append
`[[backends.lto]]`, `[[archive_sets]]` and `[[collections]]` tables to the file as it
stands. Every other command needs an initialised home. The two exceptions are
`completions` and `host check`, which run without one. See [`init`](cli/init.md).

On a host with a service user you do not run `init` yourself: `tapectl setup --system`
writes `/etc/tapectl/config.toml` with its `[paths]` table, and runs `init` as the service
user at its step 5, which makes the catalog and the keys in the state folder
([Install](install.md#3-tapectl-setup---system)).

## Rules for the whole file

**Unknown keys are errors.** Every table rejects keys it does not declare. A typo
anywhere, such as `slize_size`, `[polcy]`, or a key from an older version, stops
every command with an error that names the file and the key. The one exception is
`config check`, which reports every problem at once instead. Values from closed sets
(`compression`, `checksum_mode`, `logging.level`, `logging.format`, a drive
`generation`), sizes and ranges are all checked when the file loads, not hours later
when a stage or a write reaches them. One thing loading cannot tell you is whether
the host's tar meets the writer's floor: `config check` probes it and says so, and
`stage create` refuses a tar below it (see [`[tar]`](#tar)).

```text
$ tapectl config check
config: INVALID
  - configuration error: ~/.tapectl/config.toml: TOML parse error at line 7, column 1
  |
7 | slize_size = "5G"
  | ^^^^^^^^^^
unknown field `slize_size`, expected one of `slice_size`, `compression`, `compression_level`, `checksum_mode`, `encrypt`, `preserve_xattrs`, `preserve_acls`, `dirty_on_metadata_change`, `global_excludes`, `large_file_warn_threshold`, `min_copies`, `min_locations`, `warehouse_copies`, `verify_interval_days`, `copies_at`

  - unknown key: defaults.slize_size
  - ~/.tapectl/config.toml: defaults.compression: invalid compression "zip": accepted values are none, gzip, xz, zstd
home: ~/.tapectl (this account's ~/.tapectl)
layout: one folder (mode 0700)
tar: tar (GNU tar) 1.35 at '/usr/bin/tar' (meets the writer's floor, GNU tar 1.35 with ACL support)
staging: '~/.tapectl/staging' exists and is writable
[defaults].slize_size is not a recognised setting — the config will not load while it is present; check the spelling, or remove it.
...
```

**Size units.** Two parsers are used, and they differ on purpose:

- *Data sizes* are **binary**: `slice_size`, `large_file_warn_threshold`,
  `enospc_buffer`, and an archive set's `slice_size`. `K`, `M`, `G` and `T` (or
  `KB`…`TB`, in any case) mean powers of 1024, so `1G` is 1,073,741,824 bytes. A
  bare number is bytes.
- *Cartridge capacities and measured tape room* are **decimal**, as printed on the
  cartridge and as log page 0x0c states them: `capacity_override` and
  `post_warning_bytes`. `K`…`T` mean powers of 1000, so `2.5T` is 2,500,000,000,000
  bytes and `99008M` is 99,008,000,000.
- From 1.9.0 both kinds also take `KiB`, `MiB`, `GiB` and `TiB` (in any case), which
  are always binary: `post_warning_bytes = "92GiB"` is 98,784,247,808 bytes. The
  bare `K`…`T` keep their field's meaning above, so a file written for an older
  version means what it meant. A value neither parser reads is refused naming the
  forms the field takes:

  ```text
  error: configuration error: config set defaults.slice_size refused (~/.tapectl/config.toml is unchanged): defaults.slice_size = configuration error: "2X" is not a valid size: a number with an optional unit, such as 2500G, 500M, 512MiB or a bare byte count (K, M, G and T are binary here)
  ```

  `slice_size` takes every one of these forms: a size must be a multiple of 512
  bytes (whole tar blocks), so `1.5G` and `512MiB` cut slices of that size.

**Adding array tables by hand.** Append `[[archive_sets]]`, `[[collections]]` and
`[[backends.lto]]` tables to the end of the file. A `config.toml` written by this
version's `init` has no line that gets in their way.

> [!NOTE]
> A `config.toml` written by an older `init` has the lines `archive_sets = []` and
> `collections = []` near the top. TOML refuses to have one of those lines
> and a `[[archive_sets]]` or `[[collections]]` table in the same file. If your file
> has them, **delete the matching `= []` line** before you add the first table.
> Otherwise the file will not load:
>
> ```text
> config: INVALID
>   - configuration error: ~/.tapectl/config.toml: TOML parse error at line 69, column 1
>    |
> 69 | [[archive_sets]]
>    | ^
> invalid table header
> duplicate key `archive_sets` in document root
> ```

Drives are not affected. `init` writes no `lto = []` stub, and
[`drive add`](cli/drive.md#tapectl-drive-add) appends a
`[[backends.lto]]` block for you without disturbing your comments.

## Editing from the command line: `config get`, `set`, `add`, `remove`

You can edit `config.toml` by hand and run `config check` afterwards, or let tapectl
make the edit. [`config set`](cli/config.md#tapectl-config-set),
[`config add`](cli/config.md#tapectl-config-add) and
[`config remove`](cli/config.md#tapectl-config-remove) change one thing in place and
leave the rest of the file as it was, comments and blank lines included:

```bash
tapectl config set defaults.slice_size 2G
tapectl config set host_check.max_load_per_cpu 2.5
tapectl config add defaults.global_excludes '*.bak'
tapectl config set 'collections[movies].unit_depth' 2
tapectl config remove defaults.slice_size
```

A collection is added and taken out by its own commands, which check the root, the
tenant and the access before they write the table:
[`collection add`](cli/collection.md#tapectl-collection-add) and
[`collection remove`](cli/collection.md#tapectl-collection-remove) (see
[`[[collections]]`](#collections)). From 1.9.0 `config add collections` and
`config remove 'collections[…]'` are refused, naming them:

```text
error: `tapectl config add collections` is refused since 1.9.0: use `tapectl collection add NAME ROOT --tenant TENANT`, which checks the root, the tenant and the access before it writes the table
error: `tapectl config remove 'collections[movies]'` is refused since 1.9.0: use `tapectl collection remove NAME`, which keeps the collection's units registered and untouched
```

[`config get`](cli/config.md#tapectl-config-get) answers "what is this key set to":
the value in force and where it comes from, `config.toml`, a default (the key is
not in the file) or derived (a drive's `device_sg`, from its `device_tape`):

```text
$ tapectl config get slice_size
defaults.slice_size = "1G"  # set in ~/.tapectl/config.toml
$ tapectl config get post_warning_bytes
backends.lto[lto6].post_warning_bytes is not set  # default
```

`tapectl --json config get KEY` gives `key`, `value` (`null` when nothing sets it)
and `source` (`config.toml`, `default` or `derived`).

- **Keys** are dotted paths, spelled as `config check` prints them. A table that is
  missing is created (`host_check` above). An entry of a list of tables
  (`[[collections]]`, `[[archive_sets]]`, `[[backends.lto]]`) is picked by its `name`,
  or by its position counting from 0: `collections[movies]`, `backends.lto[0]`. Quote
  a key with brackets in it, because the shell treats brackets as a pattern.
  From 1.9.0 a key may be shorter: a bare key names the one key of that name
  (`slice_size` is `defaults.slice_size`), and with one drive configured
  `post_warning_bytes` and `backends.lto.post_warning_bytes` both name that drive's
  key. A key that could be several is refused naming each, and a misspelt one names
  the key meant (`slise_size is not a config key — did you mean slice_size?`).
- **Values** are read as a TOML number, boolean or array when they look like one and
  that is what the key takes, and as a string otherwise: `3` is a number for
  `staging.jobs` and a string for a collection's `name`. To force a string, quote it
  as TOML: `'"3"'`.
- **`config add`** adds a table to a list of tables, as `field=value` pairs, or values
  to a list such as `global_excludes`. The new table's `name` must not already be
  taken, because names are how entries are picked. A drive added as
  `config add backends.lto name=… device_tape=… generation=…` gets the
  checks [`drive add`](cli/drive.md#tapectl-drive-add) makes, and `drive add`
  writes through the same editor.
- **`config remove`** removes a key, so its default applies, or one entry of a list
  of tables, or the values you name from a list. A whole list of tables goes one
  entry at a time. The comment lines directly above a removed key or table header
  stay in the file, joined to whatever follows; comments inside a removed table go
  with it.

Before anything is written, the edited file is loaded the way every other command
loads it. If it would not load, the edit is refused with one line naming the key and
what is wrong with it, and the file is left exactly as it was. That covers an unknown or renamed key, a bad
value and a required key removed. The file is replaced in one step, through a
temporary file next to it, so no command ever reads it half-written. It keeps its
permissions and its group, and a symlinked `config.toml` is written through to its target.

A file that already fails to load can be repaired one key at a time: on such a file
an edit that adds no new problem goes through and lists the problems that are left.
An edit that adds a problem is refused there too, naming only the problem it adds,
and so is a `set` or `add` at or
under an unknown key the file already has: `config remove` takes that key out, and
nothing is written under it. Each command accepts `--dry-run`
(shows the change, refuses what the real run would refuse, writes nothing) and
`--json`.

## `config.toml` reference

Every table is optional. A missing table, or a missing key inside one, takes the
default shown. "Read
by" names the commands whose behaviour the key changes.

### `[paths]`

Where the catalog, the keys and the logs are, when they are not beside this file (2.6.0).
A file without the table has everything beside it, as every file made before 2.6.0 does.
`init` writes no such table; `tapectl setup --system` writes it at its step 3
([Install](install.md)).

```toml
[paths]
state = "/var/lib/tapectl"     # tapectl.db, keys/, stage-reports/, locks/, tmp/
logs  = "/var/log/tapectl"     # the session logs
```

| Key | Type | Default | What it does | Read by |
|---|---|---|---|---|
| `state` | string (absolute path) | the folder this `config.toml` is in | The state folder: the catalog `tapectl.db`, `keys/`, `stage-reports/`, `locks/` and the work folder `tmp/`. They always stay together. The locks are found from the catalog's own path, and `tmp/` holds plaintext file names for the length of a write, so it stays on the catalog's device and never goes to `/var/cache`. | every command |
| `logs` | string (absolute path) | `<state>/logs` | The session logs, one file per long operation. (The setup's own log is always `/var/log/tapectl/setup.log`.) | every command that writes a session log, and [`status`](cli/status.md) |

- Both keys are optional, and each must be an absolute path. A relative one is refused
  when the file loads.
- tapectl never creates the state folder. One that is missing is reported as a
  filesystem that may not be mounted
  ([above](#what-it-refuses-and-what-to-do)).
- Changing a key moves nothing. To move an archive, stop every tapectl job, move the
  folder, then change the key ([Install, "Moving to a new host"](install.md#9-moving-to-a-new-host)).
- The file has no key for itself: where `config.toml` is, is decided by the rules of
  [Which archive a command works on](#which-archive-a-command-works-on).
- With `state` and no `logs` the session logs are inside the state folder, which is closed
  to everyone else: an [`[ops]`](#ops) group cannot read them, and `config check` says so.
- With `[paths]` the state folder is 0700 always, the logs folder is the one place an
  [`[ops]`](#ops) group reads, and `config.toml` keeps the group and mode it has when a
  command (`config set`, `drive add`, `collection add`) writes it.

### `[tar]`

| Key | Type | Default | What it does | Read by |
|---|---|---|---|---|
| `binary` | string | `"tar"` | The GNU tar that writes each unit's stream. A bare name is looked up on `PATH`. A path containing `/` is used as given. It must be **GNU tar 1.35 or later, built with ACL support** (the writer's floor): below 1.35 `--numeric-owner` does not reach an ACL entry, and a 1.35 built without libacl writes no ACL at all. The version is the early refusal; the proof is tapectl's own check of every stream. | [`stage create`](cli/stage.md#tapectl-stage-create), `init`, `setup` and `config check` (they probe it and print the version found) |

A host whose system tar is older builds the release into `/usr/local` and names it
here; see [install.md](install.md#the-writers-tar). Only the host that *writes* is held
to the floor: any tar reads a tape. An old `[dar]` table is refused as any unknown key is.

### `[staging]`

| Key | Type | Default | What it does | Read by |
|---|---|---|---|---|
| `directory` | string (path) | `<home>/staging`, as written by `init` | Where `stage create` puts the encrypted slices waiting for tape, and where write sessions keep their working files. It must be writable and, ideally, big enough for a full cartridge. `config check` warns when it is not. | [`stage create`](cli/stage.md#tapectl-stage-create), [`volume write`](cli/volume.md#tapectl-volume-write), [`volume read-slices`](cli/volume.md#tapectl-volume-read-slices), [`volume compact-read`](cli/volume.md#tapectl-volume-compact-read), [`stage list/clean`](cli/stage.md), [`collection run`](cli/collection.md#tapectl-collection-run) |
| `jobs` | integer, 1 to 16 | `1` | How many units are staged at once when several are staged together: `stage create` with several unit names and `collection run`. `--jobs` on `stage create` and `collection run` overrides it for one run. The largest units start first, each prints a line as it starts and ends, and after a failure no further unit is started (the ones running finish). Each stage in flight keeps up to 128 MiB of its source in the page cache, so fewer run when the host's available memory cannot hold that many, and it says so. | [`stage create`](cli/stage.md#tapectl-stage-create), [`collection run`](cli/collection.md#tapectl-collection-run) |

`init` always writes the real path, and `tapectl setup --system` writes the folder you
gave it; the one it offers is `<state>/staging`, with a line on how much room a unit
needs. If the key is missing, staging is `<home>/staging`, inside the home (the state
folder, with a `[paths]` table). Before 2.6.0 the fallback was `$HOME/.tapectl/staging`
whatever the home, which made a `~/.tapectl` in the account; it no longer is.

`stage create` (and `collection run`, which calls it) checks this
directory before it runs tar. A directory it cannot create or write to is refused by
path. Staging one unit needs room for its encrypted slices, and only those: no
plaintext is written there. That comes to about the unit's stream: its files plus tar's
headers, and about 1/4096 more for age's tags. When the free space is below that, the
stage only *may* not fit (with compression on, how far each slice shrinks cannot be
known in advance, and tar stores a hard-linked file once), so you are asked on a terminal. `--yes` proceeds, and a non-interactive run
without `--yes` refuses. Other stages running at the same time, in this command
or another, count against the free space: what each may still write is set
aside before this unit is checked.

### `[defaults]`

These are the system-wide defaults. They form the bottom layer of
[policy resolution](#policy-resolution).

| Key | Type | Default | What it does | Read by |
|---|---|---|---|---|
| `slice_size` | size (binary) | `"1G"` | Maximum size of one slice of the unit's tar stream, a multiple of 512 bytes. A slice begins at a member's start, so it holds whole files, and a file larger than `slice_size` gets a run of slices to itself. A slice is the unit that is compressed, encrypted, written, retried and restored. tapectl's own restore holds one whole slice in memory at a time, so its peak heap follows `slice_size`, not the largest file, and every buffer is made at the size the catalog gives, never grown by doubling: about 1× the slice uncompressed; for a compressed staging the frame and the decoded slice are alive together, about 2× the slice at worst (on data that does not compress the frame is a little larger than the cut; on data that compresses it is smaller), plus a fixed 0.2 MiB or so (measured at 2M, 3M and 8M slices by `tests/restore_memory.rs`). The frame is freed before tar is fed. `config check` warns when that figure for the largest `slice_size` among `[defaults]` and the archive sets (doubled where that level sets a `compression`) is more than the host's `MemAvailable`, and `--json` carries the line under `restore_memory`; a restore warns once, before it reads, from the largest slice it is about to read, on the same test. Both warnings are advisory: they change no exit code and refuse nothing. Can be overridden by an archive set or a dotfile. | `stage create`, `collection run` |
| `compression` | `none` \| `gzip` \| `xz` \| `zstd` | `"none"` | How each slice is compressed, alone, after the cut and before it is encrypted. tapectl compresses in-process: nothing on the host has to support an algorithm, and any other value is refused when the file loads. A unit stored compressed names its algorithm in the tape's `MANIFEST.toml`, and the heir needs that algorithm's tool (`gzip`, `xz` or `zstd`) only for such a unit. Off by default: whether it pays depends on the content (photos, video and archives rarely shrink). Overridden by an archive set and a unit's dotfile. | `stage create` |
| `compression_level` | integer | the algorithm's own | The level `compression` packs each slice at: gzip 1 to 9 (default 6), xz 0 to 9 (default 6), zstd 1 to 19 (default 3). A value outside the algorithm's range is refused, naming the key, when config.toml is loaded and when `stage create` resolves the unit's policy. Resolved like `compression`: a unit's dotfile, then its archive set, then here; but a layer that sets `compression` without a level takes that algorithm's default level, never a level another layer set (2.5.0). The level is recorded with the staging; no reader needs it. | `stage create` |
| `checksum_mode` | `mtime_size` \| `sha256` \| `sha256_on_archive` | `"mtime_size"` | How a unit's files are compared with its last snapshot to decide whether it is dirty. `mtime_size` compares each file's path, size and modification time. `sha256` also compares a content hash when those match. `sha256_on_archive` detects changes as `mtime_size` does. A new unit takes the resolved mode (dotfile, then archive set, then `[defaults]`) **when it is registered**, and keeps it. A later change here does not reach units already registered. See [below](#keys-that-are-accepted-but-do-less-than-their-name-says). | `unit init`, `collection sync`, `unit discover` (at registration) |
| `encrypt` | bool | `true` | Encryption **cannot** be turned off: the escrow recipient takes part in every write. When a unit's *resolved* `encrypt` is `false`, `stage create` prints a warning for it that `[logging] level` cannot silence, and encrypts anyway. `false` here is overridden by an archive set that sets `encrypt = true`, so that set's units stage with no warning. `audit` checks that a unit's stage sets on tape are encrypted, but only while the unit's resolved `encrypt` is `true`: `false` turns that check off for the unit. | `stage create`, `audit` |
| `preserve_xattrs` | bool | `true` | `true` gives tar `--xattrs`, so each file's extended attributes are archived; the raw POSIX ACL attribute is left out of that record (an ACL is stored once, by `preserve_acls`). `false` stores no extended attribute. | `stage create` |
| `preserve_acls` | bool | `true` | `true` gives tar `--acls`, so each file's POSIX ACL is stored once, as a text record with every user and group by number. tapectl checks that a file that had an ACL carries it, and refuses the stream otherwise. `false` stores no ACL. | `stage create` |
| `dirty_on_metadata_change` | bool | `false` | Resolved, but not read by any command in this version: dirty detection compares path, size and modification time only. `config check` prints a note when it is `true`. | `config check` (advisory) |
| `global_excludes` | list of globs | `[]` (written by `init`: nothing is left out by default, ADR-0012 item 252) | What is never archived from any unit, added to each unit's own `[excludes]` patterns. A pattern the matcher cannot read is refused at load, naming it (#542). Every snapshot records and reports what each pattern left out (`snapshot create`'s `left out:` lines and its `--json` key `left_out`), and a socket is always left out and reported the same way (item 270); `stage create` names them again and carries the same `left_out` key, and `collection status` counts the files and bytes each unit's newest snapshot left out (its `--json` lists them). Case never matters. A plain pattern (`*.tmp`) matches a file's **name only** and never a directory. A pattern ending in `/` (`.cache/`) excludes the directory of that name, at any depth in the unit, with everything inside it, and a file of that name too. That subtree stays out of the archive as well; the directory itself is archived empty. See [`[excludes]`](#excludes-yours-to-edit). | `snapshot create`, `stage create`, `unit info --dirty`, `report dirty`, `audit` (its dirty check), `collection sync/status/plan`, `unit mark-tape-only` |
| `large_file_warn_threshold` | size (binary) | `"100G"` | `snapshot create` warns about any file bigger than this. It only warns and never refuses. | [`snapshot create`](cli/snapshot.md#tapectl-snapshot-create) |
| `min_copies` | integer | `2` | The number of Copies each Version of a unit needs, unless the unit's archive set sets its own `min_copies` (a dotfile cannot set this key). It is the bottom layer of every unit's copy requirement. From 1.7.1 the unit's **copy floor** is the larger of its resolved `min_copies` and the sum of its resolved [`copies_at`](#defaults) targets, so a map asking for more copies in all raises it; with no map the floor is `min_copies`. A tape-only unit needs the floor times [`tape_only_safety_multiplier`](#compaction) everywhere it is judged. At least 1: 0 or below is refused by name at load, `config check` and `config set` (#453). | `audit`, `status`, `report needs`, `report reclaimable`, `stage list --owing`, `volume plan` (its default `--copies`), `collection status/run`, `stage clean`, `unit mark-tape-only`, `snapshot mark-reclaimable`, and the retire gate of `volume retire`, `cartridge retire` and `volume compact-finish` (see below the table) |
| `min_locations` | integer | `2` | How many distinct locations a tape-only unit's copies must span, as set. [`tape_only_safety_multiplier`](#compaction) never raises it (a tape-only unit needs more copies, not more places), and a unit that is not tape-only has no such floor: an active unit with every copy on one shelf is clean under `min_locations` alone. To hold every unit to two places, set [`copies_at`](#defaults) instead (`copies_at = { home-rack = 1, offsite = 1 }`); `audit` then reports a unit short at either place as a `location_presence` violation. [`unit mark-tape-only`](cli/unit.md#tapectl-unit-mark-tape-only) asks it before accepting a unit without consent. After that, `audit` holds the unit to it (`location_count`, a violation) and `snapshot mark-reclaimable` / `report reclaimable` ask it of the version that supersedes the one released. It exists only here: an archive set names places with `required_locations` instead. 0 or more: a negative value is refused by name (#453). | `unit mark-tape-only`, `audit`, `snapshot mark-reclaimable`, `report reclaimable` |
| `copies_at` | table: location name = count | none | How many copies each unit should hold at each named location, its **copy targets** (from 1.7.1; [ADR-0012](adr/0012-copies-are-identical-content-cartridges-are-known-by-serial.md) items 148-160). A copy *at* a location is an eligible tape whose recorded location is that one, or a recorded warehouse deposit there; it is counted per Version, at the Version's least-covered slice, as every copy count is. Write it inline, `copies_at = { home-rack = 1, offsite = 1 }`, or as a `[defaults.copies_at]` table with one `name = count` line each. **The most specific layer that sets `copies_at` wins whole**: a unit's dotfile [`[policy.copies_at]`](#policy-yours-to-edit), else its archive set's `copies_at` (where `required_locations` counts as one copy at each name), else this one. Maps never merge, and an empty map is a setting that hides the layers below. The copy floor becomes the larger of `min_copies` and the map's sum, and a tape-only unit's target at each location is multiplied by [`tape_only_safety_multiplier`](#compaction), as its floor is. Each count is 0 or more (0 asks for none there), refused by name at load and by `config check`. Each name must be a registered location, but that is checked when a unit's policy is resolved, not at load: a name with no [`location add`](cli/location.md#tapectl-location-add) behind it makes every unit that takes this map unresolvable, so add the locations first. [`location rename`](cli/location.md#tapectl-location-rename) rewrites the names stored in the catalog and in unit dotfiles, but not this key: change it here too. Absent, no unit has a target unless its archive set or dotfile gives one. `tapectl setup` writes it for the two places it asks for, one copy at each (from 2.5.0, review 15 Q5), unless the file already names a `copies_at`. This is how a host holds **every** unit, active ones included, to two places: [`min_locations`](#defaults) binds tape-only units only, so a `copies_at` naming two locations is what makes `audit` report an active unit whose copies all sit at one of them. | `audit` (`copy_count`, `location_presence`), [`report needs`](cli/report.md#tapectl-report-needs), [`stage for-location`](cli/stage.md#tapectl-stage-for-location), `volume write --for-location`, `volume plan --policy-aware`, and every reader of the copy floor (the `min_copies` row) |
| `verify_interval_days` | integer | `365` | The full-readback clock for every unit whose archive set gives none (#453): `audit` warns (`verify_age`, and per volume `volume_verify_age`) when a unit's copies, or a volume, have had no passing full readback within this many days. At least 1, refused by name otherwise. An archive set's own `verify_interval_days` overrides it; a dotfile cannot set it. Absent from the file means 365 (1.2.0); `init` writes it. There is no way to switch the clock off; a very large number is the nearest thing. `config check` prints the value in force. | [`audit`](cli/audit.md#tapectl-audit) |
| `drill_interval_days` | integer | `365` | How many days may pass after the newest [`drill record`](cli/drill.md#tapectl-drill-record) before `audit` warns (`drill_age`) that a heir drill is due; `audit` also warns when none is recorded at all. At least 1, refused by name otherwise at load and by `config check`. Absent from the file means 365, and `init` does not write it. | [`audit`](cli/audit.md#tapectl-audit) |
| `warehouse_copies` | integer | `0` | How many warehouse deposits each unit should have in addition to its tape copies ([ADR-0006](adr/0006-storage-interface-first-class-stores.md)). `0` means none are expected, and `audit` says nothing about warehouses. | `audit` |

`unit mark-tape-only` checks the unit against the floors of a tape-only unit, which
it is about to be: its copy floor (the larger of its resolved `min_copies` and its
`copies_at` sum) and its target at each location of its resolved `copies_at` map (an
archive set's `required_locations` counts as one copy at each name), both times
`[compaction] tape_only_safety_multiplier`, and the `[defaults] min_locations` floor as
set, which the multiplier never raises (ADR-0012, 2026-10-12). So at 2x an archive set
asking for three copies needs six, each named place needs two copies, and the default
location floor is still 2 places:
at the defaults a tape-only unit needs 4 copies in 2 places. Each fact whose floor the
multiplier raised names it: `(tape-only 2x)`. A unit that falls short of any of them, or is
dirty, is a Tier-2 shortfall ([ADR-0008](adr/0008-destructive-consent-tiers.md)): a
terminal is asked to confirm, `--force` or the global `--yes` confirms in advance, and
a non-interactive run without either refuses and lists the shortfalls. A unit whose
policy cannot be resolved is refused, and so is a unit that no tape holds (never
archived, never written, or every copy on a volume retired, erased or quarantined):
no flag passes either (Tier 3).

The retire gate uses the same resolved policy. [`volume retire`](cli/volume.md#tapectl-volume-retire),
[`cartridge retire`](cli/cartridge.md#tapectl-cartridge-retire) and
[`volume compact-finish`](cli/volume.md#tapectl-volume-compact-finish) refuse outright when a live version would be left with no copy,
and no flag gets past that. When a version would keep some copies but fewer than its
copy floor, or fewer copies at a location of its resolved `copies_at` map than its
target there (judged by name, as `audit` does; an archive set's `required_locations`
counts as one copy at each name), or, for a tape-only unit, would span fewer places
than `[defaults] min_locations`, that is a Tier-2 shortfall (#463). For a tape-only
unit the copy floor is multiplied by `[compaction] tape_only_safety_multiplier`
(ADR-0012, 2026-10-12), and so is each location's target; those facts end
`(tape-only Nx)`: `below its policy of 4 (tape-only 2x)`. The
number of places is not multiplied. The command lists the shortfalls and asks on a
terminal. `--yes` confirms in advance (`--force` too, for `cartridge retire` and
`volume compact-finish`), and a non-interactive run without it refuses.

### `[[backends.lto]]`

This declares one tape drive per block. Nothing can *write* to tape until a block
for the drive exists. Reading a tape needs no block: given `--device`, the read
commands open that device even when no block is configured (see below). The easy way
to add one is
[`drive add`](cli/drive.md#tapectl-drive-add), which validates its input and
adds the block in place, keeping the file's comments (`config add backends.lto`
does the same, see [Editing from the command line](#editing-from-the-command-line-config-get-set-add-remove)):

```bash
TAPE=/dev/tape/by-id/scsi-<SERIAL>-nst
tapectl drive add --name lto6 --device-tape "$TAPE" --device-sg /dev/sg1 --generation LTO-6
tapectl config check
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `name` | string | *required* | Your name for the drive. Must be unique among the blocks. |
| `device_tape` | path | *required* | The non-rewinding tape device. **Use the `/dev/tape/by-id/…-nst` path**, because `/dev/nstN` numbers can change after a reboot. Two blocks that resolve to the same device make the config invalid. |
| `device_sg` | path | derived from `device_tape` | The SCSI generic node of the **same** drive. It is used to read the cartridge memory chip (serial, generation) and the drive's health log pages. When the line is absent, tapectl derives it from `device_tape` (the node the kernel binds to that tape node, read from sysfs) every time the config loads, so a `/dev/sgN` renumbering never matters (issue #431). Set it only to override; a write refuses a configured node that is provably a different drive from `device_tape`. Absent and not derivable (the drive is not attached, or `device_tape` is not a tape node) is refused by name where a drive is needed, and `config check` warns. `device_sg = ""` is refused. To go back to deriving: `tapectl config remove 'backends.lto[NAME].device_sg'`. |
| `generation` | string | *required* | The generation the drive natively writes, such as `"LTO-6"` or `"LTO-8"`. `LTO-5`, `L5` and `lto5` are all accepted. `"LTO-7-M8"` is refused here: it is a cartridge format, and the drive that writes it declares `LTO-8`. |
| `capacity_override` | size (**decimal**; `KiB`…`TiB` binary) | unset | **Virtual drives only** (mhvtl, test harnesses). It overrides the capacity for every cartridge this drive touches. A real drive gets its capacity from the loaded cartridge's detected generation, so leave this unset. `config check` warns whenever it is set. |
| `fill_ceiling` | float | `0.97` | The **fill ceiling**: the fraction of a cartridge's capacity a write may fill, above 0 and at most 1. The pre-write capacity check of every write refuses a layout above it and says by how much; planning sizes tapes with it. `--fill-ceiling` on `volume write`, `volume plan`, `collection plan` and `collection run` overrides it for one command (`0.99` or `99%`). Each completed write records the capacity it used (a `write_capacity_used` event in `report events`), so the ceiling can be tuned from what writes really take. |
| `post_warning_bytes` | size (**decimal**; `KiB`…`TiB` binary) | unset | The room, measured by `scripts/lto-profile.sh`, from this drive's early warning to the hard end of the medium: the lower of the walk it makes to the hard end and the drive's own page 0x0c figure ("minimum native capacity from EW to EOP"). With it set on any drive, a slice plus the seal must fit in **half of the smallest such room** (ADR-0012 item 100): `config check` reports a `[defaults]` or archive-set `slice_size` that does not as an `error:` line and exits non-zero, `config set` refuses an edit that breaks it, and `stage create` refuses the slice size in force for the unit, naming the key, the drive and the numbers. Every other command still loads the file. Above zero. Absent means nothing is checked. See [`docs/lto-profiling.md`](lto-profiling.md). |
| `enospc_buffer` | size (binary) | `"50M"` | Headroom kept free before end of tape. The pre-write capacity check reserves it, and `collection plan` and `collection run` subtract it from each tape's budget. |

Which commands read which keys:

- **Every drive command** reads `device_tape` (and `device_sg`, derived from it unless set). Write paths
  ([`volume init`](cli/volume.md#tapectl-volume-init), `volume write`,
  `volume resume` and `collection run`) are
  **strict**: they need a block, and a `--device` that matches no block is an error
  (`no [[backends.lto]] entry has device_tape = …`). The planners
  ([`volume plan`](cli/volume.md#tapectl-volume-plan), `collection plan`) read the
  block's keys only and open nothing, so a drive that is not attached plans (1.9.0).
  With no block, `--generation` stands in for one; without either, `collection plan`
  refuses naming `--generation` and `drive add`, and `volume plan` prints its plan
  with `estimated tapes: not estimated: …` and exits 0. Read paths
  (`volume identify/verify/read-slices/compact-read`, `restore`, `catalog rebuild`)
  are **lenient**: they accept any `--device`, even with no block configured, so
  disaster recovery works on a machine that has keys but no drive set up yet.
  Without `--device`, both kinds use the only block. With no block and no
  `--device`, both refuse. With several blocks and no `--device`, both
  refuse at once with exit 2, and nothing is asked:
  `configuration error: multiple LTO drives configured (lto6 = /dev/nst0, second = /dev/nst1);
  pass --device to select one: it takes the drive's tape device path, not its name`.
- **`generation`** is what every write, and every read path named above, checks the
  loaded cartridge against. Every write refuses a cartridge this drive cannot write:
  `volume init`, `volume write`, `volume resume`, and through `volume write` also
  `collection run`.
  So a volume initialised on an LTO-6 drive and written from an LTO-5 drive is
  refused at the write, not only at init. `--force` does not override this. The read
  paths refuse a cartridge this drive cannot read, but only when the device is one a
  block names and the cartridge's generation can be detected. On a device no block
  names, they read without the check. `volume init` also takes this generation as
  the cartridge's own when nothing else says what the cartridge is: no detected
  generation, no `--generation`, no registered cartridge row. `volume plan` and
  `collection plan` use it to size a tape that is not loaded yet, and `config check`
  uses it to size the staging warning.
- **Capacity** is decided **once**, at `volume init`, from the loaded cartridge's
  generation: the detected one, or the fallbacks in the bullet above when none can
  be detected. It is stored on the volume. After that, no command reads
  capacity from `config.toml`.
- **`fill_ceiling`** is read by
  [`volume plan`](cli/volume.md#tapectl-volume-plan), `collection plan` and
  `collection run` budgeting, and by the pre-write capacity check of `volume write`
  (so also `collection run`).
- **`enospc_buffer`** is read by the pre-write capacity check of `volume write` (so
  also `collection run`), and by `collection plan` and `collection run` budgeting.
- **`post_warning_bytes`** is read by `config check`, `config set` and `stage create`, to refuse a
  `slice_size` whose slice plus the seal does not fit in half the room, and by a write's plan: only
  a drive that declares it may plan a tape past the fill ceiling, up to the cartridge's nominal
  capacity (ADR-0012 item 113). Without it the plan stops at the fill ceiling, and `config check`
  says so in a `note:` line. `Config::load` (every other command) does not refuse on it.
  `tapectl setup --system` writes it at its step 4, from `--post-warning-bytes` or the answers
  file, and never replaces a value the drive already has.

### `[[archive_sets]]`

An archive set is a named policy that units can share: "critical documents, three
copies, two named places, verify yearly". The *live* archive sets are rows in the
database, and [policy resolution](#policy-resolution) reads them from there.
`config.toml` entries are one way to fill those rows, through
[`archive-set sync`](cli/archive-set.md#tapectl-archive-set-sync). The other way is
[`archive-set create`](cli/archive-set.md#tapectl-archive-set-create) /
[`edit`](cli/archive-set.md#tapectl-archive-set-edit). A `config.toml` entry does
nothing until you run `sync`. `config set`, `add` and `remove` under `archive_sets`
say so after the edit, and `config check` notes a table whose keys differ from the
set's row, or that has no row yet. `config check` also holds the rows to the slice
cap (`post_warning_bytes`, below) as it holds the tables, and notes a set whose
`compression_level` and `compression` meet only after `[defaults]` fills one in and
are not a pair `stage create` packs with.

Every key except `name` is optional. When `sync` creates a set, a key you leave out
stays empty, which means "defer to `[defaults]`". Every key the table accepts is
written to the database, and each has a matching `archive-set create`/`edit` flag:

| Key | Type | What it does | `create`/`edit` flag |
|---|---|---|---|
| `name` | string | The set's name. `unit init --archive-set`, a dotfile's `archive_set`, and a collection's `archive_set` refer to it. `sync` matches existing sets by it. | the `<NAME>` argument |
| `min_copies` | integer | Copies each Version of the unit needs. Overrides `[defaults] min_copies`. The copy floor is the larger of it and the unit's `copies_at` sum (see [`[defaults] min_copies`](#defaults)). `audit`, the reports, `collection status/run`, `stage clean`, `unit mark-tape-only`, `snapshot mark-reclaimable` and the [retire gate](#defaults) all use it. At least 1 (`archive-set create`, `edit` and `sync` refuse less). | `--min-copies` |
| `required_locations` | list of location names | The places that must each hold a copy. Every current Version of the unit needs an eligible copy (or a warehouse deposit) at **each named location**: copies at two other places do not count. From 1.7.1 it is shorthand for a copy target of one at each name: it is folded into this set's `copies_at` map, whose own counts are laid over it name by name, and the names then count towards the copy floor. So a set whose `required_locations` name more places than its `min_copies` has a floor of the number of names. `audit` reports each missing place as a `location_presence` violation, and `unit mark-tape-only`, `snapshot mark-reclaimable` and the retire gate of `volume retire`, `cartridge retire` and `volume compact-finish` check the same names. A unit's dotfile `[policy.copies_at]` replaces the whole map, these names included. Every name must be a location registered with [`location add`](cli/location.md#tapectl-location-add). | `--required-locations a,b` |
| `copies_at` | table: location name = count | This set's copy targets per location (from 1.7.1; see [`[defaults] copies_at`](#defaults)), laid over `required_locations` name by name: `required_locations = ["home-rack", "offsite"]` with `copies_at = { home-rack = 2 }` is `{ home-rack = 2, offsite = 1 }`. Either key makes this set's layer set the map, which then hides `[defaults] copies_at`; a unit's dotfile `[policy.copies_at]` replaces it in turn. Each name must be a registered location and each count 0 or more: `create`, `edit` and `sync` refuse otherwise, by name. `--copies-at` replaces the set's whole map; it takes `NAME=N` and is repeated for each location. | `--copies-at NAME=N` (repeatable) |
| `encrypt` | bool | See `[defaults] encrypt`: `false` is warned about and the data is encrypted anyway, but `audit` stops checking this set's units for unencrypted stage sets. | `--encrypt true\|false` |
| `compression` | closed set, as in `[defaults]` | Overrides `[defaults] compression`. Set without a `compression_level`, it takes the algorithm's default level, not `[defaults] compression_level` (2.5.0). | `--compression` |
| `compression_level` | integer | Overrides `[defaults] compression_level`, in the range of the algorithm in force. | `--compression-level` |
| `checksum_mode` | closed set, as in `[defaults]` | Overrides `[defaults] checksum_mode` for units registered into this set. Units already registered keep their mode. | `--checksum-mode` |
| `slice_size` | size (binary) | Overrides `[defaults] slice_size`. | `--slice-size` |
| `verify_interval_days` | integer | `audit` warns (`verify_age`, and per volume `volume_verify_age`) when a unit with copies has had no passing full `volume verify` within this many days. Overrides `[defaults] verify_interval_days` (365 days when that is absent). It also bounds how old an interrupted full readback may be and still be continued: a full verify or `--full-confirm` does not continue one whose oldest read is older than the shortest interval among the units on that volume, and reads everything again (ADR-0012, 2026-10-07). It must be at least 1: `archive-set create`, `edit` and `sync` refuse a smaller value by name, and so do loading config.toml and `config check` (#422). A catalog row written with one before then keeps working; at 0 or below, no interrupted readback is continued. | `--verify-interval-days` |
| `preserve_xattrs`, `preserve_acls` | bool | Override their `[defaults]` namesakes for this set's units, with the same effect. | `--preserve-xattrs`, `--preserve-acls` (each `true\|false`) |
| `dirty_on_metadata_change` | bool | Stored and resolved, but read by nothing, as in `[defaults]`. `config check` names it when `true`. | `--dirty-on-metadata-change true\|false` |

An `[[archive_sets]]` table does not accept `warehouse_copies`: the key is refused as
unknown, and the config will not load. A set's `warehouse_copies` can be set only with
`archive-set create/edit --warehouse-copies`. The key is still valid in `[defaults]`
and in a dotfile's `[policy]`.

> [!IMPORTANT]
> `archive-set sync` writes **only the keys each `[[archive_sets]]` table names**.
> For those keys `config.toml` wins: a value you changed with `archive-set edit` is
> put back to the file's value at the next `sync`. A key the table does not name is
> left as it is in the database, so a value set with `create` or `edit` for that key
> survives every `sync`. Deleting a key from a table leaves the stored value in place,
> and no command clears a stored value back to "defer to `[defaults]`":
> `archive-set edit` can only set it to something else. Sets that are not named in the
> file are left alone, and `sync` never deletes a set.

`sync` validates every entry before it writes any row: compression,
checksum mode, slice size, and each `required_locations` and `copies_at` name against
the registered locations. A bad entry changes nothing:

```text
error: archive set "critical": required_locations names "offsite", which is not a registered location (registered locations: home-rack). Register a location first with `tapectl location add <name>`, or fix the spelling.
```

`create` and `edit` refuse an unregistered `--required-locations` name the same way,
and refuse an empty name (a stray comma). Both refuse under `--dry-run` too.

`sync` prints what it did. A set counts as updated only when one of its stored values
changed. With `--json`, the same three counts are `created`, `updated` and
`unchanged`:

```text
sync: 1 created, 0 updated, 0 unchanged from config.toml
```

### `[[collections]]`

A Collection is a source folder whose child folders each become a unit
automatically. It is meant for media libraries (movies, TV seasons, scanned
archives), where registering units one at a time would be a chore. See
[`collection`](cli/collection.md) and [Concepts](concepts.md).

Add one with [`collection add`](cli/collection.md#tapectl-collection-add), which
refuses a root that is not an absolute path to a directory, a tenant or archive set
that does not exist, an invalid name, and a tree the user tapectl runs as cannot
read (or, with dotfiles, write a dotfile into), printing the `setfacl` lines that
would grant it. It then writes the table, keeping the file's comments, and shows
the sync it would run:

```bash
tapectl collection add movies /media/movies --tenant family --archive-set media
tapectl collection sync
```

[`collection remove`](cli/collection.md#tapectl-collection-remove) takes the table
out again. The collection's units stay registered and untouched: no sync walks its
root after that, so none is marked missing for it. A table written by hand works as
well; `config check` then names a collection that cannot run (`note: collection
"movies" cannot run: tenant "nobody" does not exist …`).

| Key | Type | Default | What it does |
|---|---|---|---|
| `name` | string | *required* | The collection's name, and the prefix of every unit name it creates: a folder `root/Alien.1979` becomes the unit `movies/Alien.1979`. The collection name **and every folder name below `root` that becomes part of a unit name** must follow the unit-name rules: ASCII letters, digits, `.`, `_` and `-` only, no part starting with `-` or `.`, and at most 64 characters a part (200 in all). A space, parentheses or an accented letter is refused. `collection add` checks the collection's name; `config check` does not; `collection sync` checks each folder, one at a time (see below). |
| `root` | path | *required* | The folder to walk. |
| `tenant` | string | *required* | The tenant new units are registered under. The tenant must already exist. |
| `unit_depth` | integer | `1` | How deep below `root` a folder becomes a unit. `1` means the immediate children. `2` means grandchildren, as in `show/season`. |
| `exclude` | list of globs | `[]` | Unit folders to skip. Case never matters. A plain pattern is matched against the candidate **folder's own name**: `"*.partial"` skips an in-flight copy such as `Beta.PARTIAL`. A pattern ending in `/` (`"incoming/"`) skips a candidate folder of that name and, with `unit_depth` 2 or more, every candidate below one. The same patterns silence a loose file or symlink above the unit folders that `collection sync` and `status` would otherwise report as outside any unit. This is separate from `global_excludes`, which applies to files *inside* units. |
| `archive_set` | string | unset | The archive set new units are bound to. It must already exist in the database (run `archive-set sync` first). Unset means the units use `[defaults]`. |
| `dotfiles` | bool | `true` | `true`: each new unit gets a `.tapectl-unit.toml`, so renaming or moving the folder keeps its identity. `false`: units are identified by path, for read-only sources you cannot write to. A renamed folder then looks like a new unit. |
| `snapshot_command` | string | unset | Run once per `collection run`, before any unit is snapshotted or staged, under `sh -c` as the user tapectl runs as, with `TAPECTL_COLLECTION` and `TAPECTL_COLLECTION_ROOT` (the canonical root) in its environment and its stdin closed. It must print exactly one line on stdout: the absolute path of a read-only snapshot that mirrors the root's layout and is not inside the root. The run's snapshot and stage read each unit's folder there while every recorded path stays the real one. Any other outcome (a non-zero exit, no line or several, a relative path, a path that is not a directory, a path inside the root) refuses the run before any unit is read, naming the command and its stderr. An empty command is refused at load, in `config check` and in `config set`. `config check` validates the key and runs nothing; `collection run --dry-run` shows the command and runs nothing. See [a source that is in use](operator-guide.md#a-snapshot-hook-for-collection-run). |
| `release_command` | string | unset | Needs `snapshot_command` (the key alone is refused by name). Run when the run's staging is over, whether it succeeded or not, before any tape is touched, with the same variables plus `TAPECTL_SNAPSHOT_PATH`. Best effort: a failure is a warning on stderr (`snapshot_release_warning` in `--json`), never a reason to fail the run. It does not run when `snapshot_command` itself failed, because nothing was taken. |

Read by: [`collection sync`](cli/collection.md#tapectl-collection-sync),
[`status`](cli/collection.md#tapectl-collection-status),
[`plan`](cli/collection.md#tapectl-collection-plan) and
[`run`](cli/collection.md#tapectl-collection-run). Only `run` uses
`snapshot_command` and `release_command`; the other three never start either.

Ordinary media-library names such as `Alien (1979)` break the unit-name rules.
`collection sync` registers every folder whose name is valid, prints one `refused:`
line for each folder whose name is not, and exits 1:

```text
collection "movies": 3 created; 1 refused · 0 moved, 0 reactivated, 0 missing · 3 pending (3 never archived)
  refused: /media/movies/Alien (1979): invalid unit name "movies/Alien (1979)": the character ' ' is not allowed. Allowed: letters, digits, dot, underscore and dash, with / separating path segments — rename the folder, or exclude it: tapectl config add 'collections[movies].exclude' 'Alien (1979)'
```

Rename such folders (`Alien.1979`, `Alien_1979`), or skip them with `exclude` until
you do. A collection `name` that breaks the rules, such as `.movies`, is refused by
`collection add`; written by hand, it passes `config check` and fails the same way
at `collection sync`, for every folder not registered yet.

Only real folders at exactly `unit_depth` become units. A loose file or symlink
between `root` and that depth, and a symlinked folder at it, belongs to no unit
and is never archived; `collection sync` and `collection status` name each one
as `OUTSIDE ANY UNIT` and exit 1 (see the
[operator guide](operator-guide.md#a-typical-write-session)).

### `[discovery]`

| Key | Type | Default | What it does | Read by |
|---|---|---|---|---|
| `watch_roots` | list of paths | `[]` | Directories that [`unit discover`](cli/unit.md#tapectl-unit-discover) searches (at any depth) for `.tapectl-unit.toml` files. It registers units it has not seen and updates the path of units that moved. A root that does not exist is skipped with a warning. | `unit discover` |

### `[compaction]`

| Key | Type | Default | Allowed | What it does | Read by |
|---|---|---|---|---|---|
| `utilization_threshold` | float | `0.5` | greater than 0, at most 1 | A volume is flagged as a compaction candidate when its live archive data is below this share of its live plus reclaimable archive data (the data of snapshots marked reclaimable or purged). Fixed per-volume metadata does not count, and a volume with no reclaimable data is never flagged. | `audit` (warning), [`report compaction-candidates`](cli/report.md#tapectl-report-compaction-candidates) |
| `tape_only_safety_multiplier` | integer | `2` | 1 or more | Every copy floor of a tape-only unit is multiplied by this number: the required copies, and the copies each named required location must hold. The number of distinct locations (`[defaults] min_locations`, or the count of named places) is never multiplied (at `2` and the defaults, 4 copies in 2 locations, not 4 in 4; `required_locations = ["offsite"]` needs two copies at `offsite`). `1` means no extra margin. A shortfall is a Tier-2 question to confirm, never an absolute refusal. One rule applies it everywhere a tape-only unit is judged (ADR-0012, 2026-10-07 and 2026-10-12): `audit`'s `copy_count` and `location_presence`, [`unit mark-tape-only`](cli/unit.md#tapectl-unit-mark-tape-only) (the floors the unit is about to be held to), [`snapshot mark-reclaimable`](cli/snapshot.md#tapectl-snapshot-mark-reclaimable) and [`report reclaimable`](cli/report.md#tapectl-report-reclaimable), the retire family's below-policy facts, `stage clean`'s retention and `stage list --owing`. | `audit`, `unit mark-tape-only`, `snapshot mark-reclaimable`, `report reclaimable`, `volume retire`, `cartridge retire`, `volume compact-finish`, `stage clean`, `stage list --owing` |

### `[logging]`

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `level` | string | `"warn"` | `trace`, `debug`, `info`, `warn`, `error` | How much diagnostic logging goes to **stderr**. `--verbose` raises it to at least `debug` and never lowers it. |
| `format` | string | `"full"` | `full`, `compact`, `pretty`, `json` | The log line format. |

Logging never goes to stdout, so `--json` output stays clean. Log lines are coloured
only when stderr is a terminal and `NO_COLOR` is unset or empty, so a captured log
holds plain text. The warning about `--config` being used without `--home` is always
printed, whatever `level` says.

### `[host_check]`

The quiet-host check. `tapectl host check` runs it on demand, and `volume write`
runs it before every write (`volume resume` before its own). An LTO drive that is fed too slowly stops and restarts,
which wears it and uses more tape. A process killed for lack of memory in the middle
of a write loses that write session. When a limit is exceeded, tapectl **warns and
asks for confirmation**. It never refuses. `--yes` answers the question, and a
non-interactive run without `--yes` declines. See
[`host check`](cli/host.md#tapectl-host-check) and the
[Operator guide](operator-guide.md).

`init` writes this table commented out. Without the table, every key takes its
default.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `contender_units` | list of systemd unit names | `[]` | | Units that compete with a write while they are active. A timer counts as active while it is armed. List this host's own heavy jobs here. A unit systemd does not know (a typo, a missing `.timer`) is reported as "could not be checked" (#467). |
| `contender_processes` | list of process names | `["cargo", "rustc", "docker", "Runner.Worker"]` | | Process names, as in `/proc/<pid>/comm`, which the kernel truncates to 15 characters. Their presence counts as competition. A longer name is compared on its first 15 characters, and `config check` warns about it (#467). |
| `max_load_per_cpu` | float | `1.0` | greater than 0 | Above this 1-minute load average per CPU, the host counts as loaded. |
| `min_available_mb` | integer (MiB) | `2048` | `0` turns the check off | Below this much `MemAvailable`, the host counts as short of memory. |
| `max_memory_pressure_pct` | float | `10.0` | greater than 0, at most 100 | The limit for `/proc/pressure/memory` `full avg60`. |
| `max_io_pressure_pct` | float | `10.0` | greater than 0, at most 100 | The limit for `/proc/pressure/io` `full avg60`. |

`config check` prints the limits that are in force, and where they came from:

```text
host check (defaults, no [host_check] table): units none; processes cargo, rustc, docker, Runner.Worker; max load 1.00/CPU; min available 2048 MiB; max memory pressure 10.00%; max I/O pressure 10.00% — `tapectl host check` runs it
```

### `[health]`

What `tapectl audit` and `tapectl report health` flag in the drive's health
readings. Advisory only: a finding is an `audit` warning, never a refusal. Without
the table, every key takes its default. See
[Reading the corrected-error trend](operator-guide.md#reading-the-corrected-error-trend).

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `read_error_rise_factor` | float | `2.0` | at least 1 | A cartridge is flagged (`audit`'s `read_error_trend`, `RISING` in `report health`) when its newest `volume verify` corrected more read errors per GiB than this many times its previous verify's in the same drive, **and** more than 1 corrected error per GiB in all. That floor is fixed, not a key (ADR-0012, 2026-10-07): it keeps a first non-zero reading after a zero one, a rise past any factor, from being an alarm. **Provisional**: the factor's default is a starting point, to be set from the production host's recorded verifies (ADR-0012, 2026-10-06). |

### `[ops]`

Watching sessions from another account (issue #393). On a production host the
catalog, the keys and the session logs belong to the service user, so the
operator's own account cannot see whether a write is running or
how the last one ended without sudo. `[ops] group` names a group whose members
may read the session logs, and nothing else:

```toml
[ops]
group = "tapectl-ops"
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `group` | group name | *(no table: the logs stay private)* | Members of this group may read the session logs. What that takes depends on the layout, below. |

**With a [`[paths]`](#paths) table** (a host `tapectl setup --system` set up), the logs
have their own folder. Every command run as the service user keeps that folder at 2750
(setgid) with this group, and writes each session log 0640. The state folder stays 0700,
with no door for the group at all, and `/etc/tapectl` is 2750 with the group, its
`config.toml` 0640: a member reads the config to find the logs. The setup writes the
table at its step 3 and adds your login to the group at its step 1.

**In a single-folder home** the logs are inside the home, so every command run as the
service user keeps the home at 0710 and `logs/` at 2750 (setgid), both owned by this
group, and writes each session log 0640. Every other entry of the home — `config.toml`,
the catalog, the keys, `stage-reports/`, `locks/`, `tmp/`, a `staging/` inside it,
whatever else is there — has its group and other bits removed on every command, so a
member can open none of them even by name.

The service user must be a member of the group itself: giving a directory a
group (`chgrp`) is limited to one's own groups, and until it can, the logs folder (and
a single-folder home) stay 0700 rather than open to whatever group they already have. A
member then runs a plain
`tapectl status`. It finds the archive through the system config
`/etc/tapectl/config.toml` (or, on an install from before 2.6.0, the pointer
`/etc/tapectl/home`); `--home` and
`TAPECTL_HOME` still override both: see
[`status`](cli/status.md) and the operator guide's "Watching from another
account". Logs written before the table was added stay 0600, and `status` names
them unreadable. Removing the table takes the access back on the next command.
`config check` reports the group and anything not yet as it should
be:

```text
ops: group "tapectl-ops" may read the session logs (`tapectl --home /srv/archive_meta/tapectl/home status`), and nothing else in the home
warning: ops: this user is not a member of "tapectl-ops", so it cannot give the home and logs/ that group — usermod -aG tapectl-ops <service user>, then log in again
```

On a host with a `[paths]` table the line names both folders:

```text
ops: group "tapectl-ops" may read the session logs in /var/log/tapectl (`tapectl status`), and nothing in the state folder /var/lib/tapectl
```

### Keys that are accepted but do less than their name says

`config check` catches bad values, and it notes some valid keys that cannot do what
they say. This is the honest list for this version:

| Key | What actually happens |
|---|---|
| `encrypt = false` (any layer) | A warning at `stage create` for each unit whose *resolved* `encrypt` is `false`. `[defaults] encrypt = false` under an archive set with `encrypt = true` resolves to `true`, so it brings no warning. The data is encrypted anyway. `audit` also stops running its `encryption` check for the units whose resolved value is `false`. |
| `dirty_on_metadata_change = true` (any layer) | Resolved through the policy chain, but no command reads it. `config check` prints a note naming the key. |
| `checksum_mode` in `[defaults]` or an archive set | Read once, **when a unit is registered**. Dirty detection and version minting then use the mode recorded on the unit. Changing the key later does not change the mode of units already registered. `unit info` shows the recorded mode. |
| `capacity_override` on a real drive | It works, and that is the problem: it overrides capacity for every cartridge. `config check` warns. |

## Example: a single-drive home setup

This is one LTO-6 drive, two tenants' worth of folders under `/media`, and the
defaults for everything else. It is a complete file that you can check as it
stands. Replace `<SERIAL>` with your drive's name from `ls -l /dev/tape/by-id/`, and
the sg node with the one `lsscsi -g` shows for the same drive.

```toml
# ~/.tapectl/config.toml — one drive, defaults everywhere else.

[tar]
binary = "tar"                      # found on PATH; GNU tar 1.35 or later with ACL support

[staging]
directory = "/srv/tapectl-staging"  # needs room for a cartridge's worth of slices

[defaults]
slice_size = "1G"
compression = "none"
checksum_mode = "mtime_size"
encrypt = true
preserve_xattrs = true
preserve_acls = true
dirty_on_metadata_change = false
global_excludes = []
large_file_warn_threshold = "100G"
min_copies = 2                      # every unit wants two copies...
min_locations = 2                   # ...in two places (tape-only: copies x tape_only_safety_multiplier, places as set)
warehouse_copies = 0

[discovery]
watch_roots = ["/media"]            # `unit discover` finds moved units here

[compaction]
utilization_threshold = 0.5
tape_only_safety_multiplier = 2

[logging]
level = "warn"
format = "full"

[[backends.lto]]
name = "lto6"
device_tape = "/dev/tape/by-id/scsi-<SERIAL>-nst"
device_sg = "/dev/sg1"
generation = "LTO-6"
```

`config check` on this file reports `config: valid`. It then adds a `note:` if the
drive is not attached and another until `post_warning_bytes` is measured, and a
`warning:` if `/srv/tapectl-staging` does not exist yet or is smaller than one
cartridge. None of those makes the config invalid.

## Example: collections, archive sets and a host check

This home archives a media library as collections and keeps documents under a
stricter archive set. The host also runs a nightly backup job, which must not
overlap a tape write. Keys left out of `[defaults]` take their defaults;
`global_excludes` defaults to no excludes at all, which is why the example spells out
the whole list. The
`".cache/"` exclude keeps every `.cache` directory's contents out of every unit.

```toml
[tar]
binary = "tar"

[staging]
directory = "/scratch/tapectl-staging"

[defaults]
slice_size = "1G"
compression = "none"
global_excludes = ["*.nfo", "Thumbs.db", ".DS_Store", "*.tmp", "*.part", ".cache/"]
min_copies = 2
min_locations = 2

[compaction]
utilization_threshold = 0.5
tape_only_safety_multiplier = 2

[logging]
level = "info"
format = "compact"

[host_check]
contender_units = ["nightly-backup.timer", "nightly-backup.service"]
contender_processes = ["cargo", "rustc", "docker", "Runner.Worker", "ffmpeg", "HandBrakeCLI"]
max_load_per_cpu = 1.0
min_available_mb = 4096
max_memory_pressure_pct = 10.0
max_io_pressure_pct = 10.0

[[backends.lto]]
name = "lto6"
device_tape = "/dev/tape/by-id/scsi-<SERIAL>-nst"
device_sg = "/dev/sg1"
generation = "LTO-6"
fill_ceiling = 0.97
# post_warning_bytes = "99008M"   # measured by scripts/lto-profile.sh; absent = nothing is checked
enospc_buffer = "50M"

# Policies. These take effect after `tapectl archive-set sync`.
[[archive_sets]]
name = "critical"
min_copies = 3
required_locations = ["home-rack", "offsite"]
compression = "zstd"
slice_size = "4G"
verify_interval_days = 365

[[archive_sets]]
name = "media"
min_copies = 2
required_locations = ["home-rack", "offsite"]
verify_interval_days = 730

# Every folder directly under /media/movies becomes one unit.
[[collections]]
name = "movies"
root = "/media/movies"
tenant = "family"
archive_set = "media"
exclude = ["*.partial"]

# Seasons are the units: /media/tv/<show>/<season>.
[[collections]]
name = "tv"
root = "/media/tv"
tenant = "family"
unit_depth = 2
archive_set = "media"

# A read-only share: no dotfiles, units identified by path.
[[collections]]
name = "scans"
root = "/mnt/scans-ro"
tenant = "work"
archive_set = "critical"
dotfiles = false
```

To bring it into use, register the locations and the tenants, sync the archive
sets, then sync the collections:

```bash
tapectl location add home-rack -d "the shelf beside the drive"
tapectl location add offsite -d "a fire-safe box at a relative's house"
tapectl tenant add family -d "family photos and media"
tapectl tenant add work -d "business records"
tapectl archive-set sync
tapectl collection sync
tapectl collection plan
```

The order matters. `archive-set sync` refuses, and writes nothing, while a
`required_locations` name is not a registered location (see
[`[[archive_sets]]`](#archive_sets)). If a collection's tenant or archive set does not
exist yet, `collection sync` registers none of that collection's folders. It prints
one error for the collection, goes on with the others, and exits 2:

```text
collection "movies": error: tenant "nobody" does not exist (`tapectl tenant list` names the tenants); fix it with: tapectl config set 'collections[movies].tenant' TENANT
```

`config check` names the same collection in a `note:` line before you sync.
[`collection add`](cli/collection.md#tapectl-collection-add) refuses such a
collection before it writes the table, so the problem only arises in a file edited
by hand.

## The per-unit dotfile: `.tapectl-unit.toml`

`unit init` writes this file into the unit's directory. So does `collection sync`,
for a collection with `dotfiles = true`. It gives the directory a permanent identity
(the uuid), so a moved or renamed directory is recognised as the same unit, and it
is the top layer of [policy resolution](#policy-resolution). Here is the file `unit
init` wrote for a unit bound to an archive set:

```toml
[unit]
uuid = "d580a814-ce23-40e7-9c00-93a8fbab9459"
name = "family/letters"
created = "2026-09-28T21:48:18.261950335+00:00"
tags = ["letters"]
tenant = "family"
archive_set = "critical"

[excludes]
patterns = []
```

The file may contain only the tables `[unit]`, `[policy]` and `[excludes]`. Unknown
tables and unknown keys are refused by name, as in `config.toml`.

### `[unit]`: written by tapectl

| Field | Meaning | Editable? |
|---|---|---|
| `uuid` | The unit's permanent identity. | **Never edit it.** Changing it makes tapectl treat the directory as a different unit. |
| `name` | The unit's name. | Change it with [`unit rename`](cli/unit.md#tapectl-unit-rename), which updates both the database and this field. |
| `created` | When the dotfile was written. | No. It is informational. |
| `tags` | The unit's tags. | Tags live in the database. Change them with [`unit tag`](cli/unit.md#tapectl-unit-tag), which updates the database and rewrites this field to match, sorted. If the dotfile cannot be read or written, `unit tag` still succeeds and warns that the tags on disk are stale. |
| `tenant` | The owning tenant. | No. Change ownership with `tenant reassign`. |
| `archive_set` | The archive set the unit was registered with. | No. |

The database, not the dotfile, is the source of truth for a registered unit. The
`[unit]` fields are read only when tapectl **first** registers a unit from an
existing dotfile. That happens in `unit discover`, or in `collection sync` when it
meets a folder that already has one. Adoption refuses a dotfile whose `[policy]`
holds an invalid value, naming the file and the key. For a uuid tapectl already
knows, it updates only the path. Editing `tags`, `tenant` or `archive_set` by hand
changes nothing for a registered unit.

`unit tag` and `unit rename` rewrite the whole file, so comments you add to a dotfile
are not kept.

### `[policy]`: yours to edit

`unit init` never writes this table. Add it by hand to give one unit its own
policy. It is read from disk every time the unit's policy is resolved, which happens
at `stage create`, `audit`, `collection status/plan/run` and elsewhere. So a change
takes effect straight away. It accepts exactly six keys:

| Key | Type | Overrides |
|---|---|---|
| `slice_size` | size (binary) | the archive set, then `[defaults]` |
| `compression` | closed set, as in `[defaults]` | the archive set, then `[defaults]`. Set without a `compression_level`, it takes the algorithm's default level, not a level the archive set or `[defaults]` sets (2.5.0) |
| `compression_level` | integer | the archive set, then `[defaults]` |
| `checksum_mode` | closed set, as in `[defaults]` | Read when a unit is registered from this dotfile (`unit discover`, `collection sync`), where it wins over the archive set and `[defaults]`. Changing it later does not change the registered unit's mode (see [above](#keys-that-are-accepted-but-do-less-than-their-name-says)). It is still validated every time the policy is resolved, so a bad value makes every command that resolves the unit's policy refuse it. |
| `warehouse_copies` | integer | the archive set, then `[defaults]` |
| `copies_at` | table: location name = count | the archive set's map (its `required_locations` included), then `[defaults]`, **whole**. From tapectl 1.7.1, the unit's own copy targets per location (see [`[defaults] copies_at`](#defaults)): written as a `[policy.copies_at]` table with one `location = count` line each, or inline as `copies_at = { offsite = 2 }` under `[policy]`. A map that names only `offsite` drops a `home-rack` its archive set named, and an empty table means "no targets". Every name must be a registered location, or the unit's policy is unresolvable, naming the name. |

`min_copies`, `required_locations` and `verify_interval_days` are **not** dotfile
keys. The total copy requirement and the places an archive set names come from the
archive set or `[defaults]`; a dotfile names its places, with counts, through
`[policy.copies_at]`. If one of the three appears here, it is refused. So is any misspelled key. Then
`snapshot create`, `stage create` and `unit info --dirty` refuse that unit (exit 2).
`audit` reports it as a `policy_unresolvable` violation, skips its policy checks for
that unit, and exits 2. `report dirty` lists it as `UNREADABLE`. Plain `unit info`
still shows the unit. `config check` names the file:

```text
warning: unit 'family/letters' dotfile cannot be read, so every command that resolves policy for this unit will refuse: …/letters/.tapectl-unit.toml: TOML parse error at line 12, column 1
   |
12 | min_copies = 3
   | ^^^^^^^^^^
unknown field `min_copies`, expected one of `checksum_mode`, `compression`, `compression_level`, `slice_size`, `warehouse_copies`, `copies_at`
 (…/letters/.tapectl-unit.toml)
  hint: an unrecognised key under [policy] is refused by name; an ABSENT key is always fine and defers to the archive set or defaults
```

**A dotfile's `copies_at` is kept in the catalog.** A unit whose source is gone has
no dotfile to read, and it is exactly the tape-only unit whose places matter most. So
at `snapshot create`, `stage create` (once the unit's policy has resolved) and
`collection sync`'s adoption of a dotfile, and so at `collection run` through its own
snapshot and stage, tapectl stores the dotfile's own `copies_at` in the catalog
(`units.copies_at_frozen`) while the dotfile is present, logging a change as a
`copies_at_frozen` event. While the dotfile is absent (its source unmounted, moved or
deleted), the stored map stands in for it. A dotfile that
is present always wins: one without the key means "no targets of its own", whatever
was stored. Only the dotfile's own map is kept; the archive set and `[defaults]` stay
live and are read at use, as every other key is. `unit discover` and `collection
sync`'s re-finding of a known unit do not store it.

Here is a dotfile that keeps two copies at `offsite` and one at `home-rack`:

```toml
[unit]
uuid = "d580a814-ce23-40e7-9c00-93a8fbab9459"
name = "family/letters"
created = "2026-09-28T21:48:18.261950335+00:00"
tags = ["letters"]
tenant = "family"
archive_set = "critical"

[policy.copies_at]
offsite = 2
home-rack = 1

[excludes]
patterns = []
```

### `[excludes]`: yours to edit

| Key | Type | Meaning |
|---|---|---|
| `patterns` | list of globs | What in this unit is never archived, added to `[defaults] global_excludes`. Case never matters. A plain pattern matches a file's **name** only (never its path) and never a directory: `"*.iso"` excludes every ISO file anywhere in the unit, but `"cache"` does not exclude a directory called `cache`. A pattern ending in `/` does: `"cache/"` excludes every directory named `cache` at any depth in the unit, with everything inside it, and a file named `cache` too. Only paths inside the unit are matched, never the directories above it. |

The exclusions reach every part of tapectl alike: the snapshot's file list, dirty
detection, and the archive itself (tar is given the exact list of what is left, so
nothing excluded is written to tape).
An excluded directory is archived as an empty directory. A pattern that is not a
valid glob, a plain pattern containing `/`, and a directory pattern with a `/` inside
its name (`a/b/`) match nothing. In `[defaults] global_excludes` and a collection's
`exclude`, such a pattern is named, with the spelling that works (for `"build/cache"`,
`"cache/"` for a folder and `"cache"` for a name; for `"Downloads/*.iso"`, `"*.iso"`
alone, since a folder spelling is never offered from a component with a wildcard,
which would leave out every folder), by `config check` and by a warning each time a
command loads the file; it is never refused (a config that holds one loads as
before).

There is no command for this table. Edit it by hand. A unit with its own policy and
excludes looks like this:

```toml
[unit]
uuid = "d580a814-ce23-40e7-9c00-93a8fbab9459"
name = "family/letters"
created = "2026-09-28T21:48:18.261950335+00:00"
tags = ["letters"]
tenant = "family"
archive_set = "critical"

[policy]
slice_size = "2G"

[excludes]
patterns = ["*.iso", "*.bak", "cache/"]
```

## Policy resolution

Each policy field of a unit is resolved separately. The first layer that sets the
field wins, with one exception: `compression` and `compression_level` resolve as a
pair. A layer that sets `compression` without a `compression_level` takes that
algorithm's default level, never a level a lower layer set (2.5.0):

```mermaid
flowchart LR
    D[".tapectl-unit.toml<br/>[policy]"] -->|not set| A["archive set<br/>(database row)"]
    A -->|not set| S["config.toml<br/>[defaults]"]
```

A layer being present does not mean every field is set. An archive set that sets
only `min_copies` still lets `compression` fall through to `[defaults]`. The table
shows which layer can carry which field:

| Field | Dotfile `[policy]` | Archive set | `[defaults]` |
|---|---|---|---|
| copies required | — | `min_copies` | `min_copies` |
| places required | — | `required_locations` (names) | — (none named) |
| copies at each place (from 1.7.1) | `[policy.copies_at]` | `copies_at`, with `required_locations` at one copy each | `copies_at` |
| verify interval | — | `verify_interval_days` | `verify_interval_days` (365 when absent) |
| slice size | `slice_size` | `slice_size` | `slice_size` |
| compression | `compression` | `compression` | `compression` |
| compression level | `compression_level` | `compression_level` | `compression_level` |
| checksum mode (at registration) | `checksum_mode` | `checksum_mode` | `checksum_mode` |
| warehouse deposits | `warehouse_copies` | `warehouse_copies` (CLI only) | `warehouse_copies` |
| encryption | — | `encrypt` (always on) | `encrypt` (always on) |
| xattrs, ACLs | — | `preserve_xattrs`, `preserve_acls` | `preserve_xattrs`, `preserve_acls` |

`copies_at` resolves as one value, not name by name: the most specific layer that sets
it wins whole, and the layers below it are not read for any name. An archive set sets
it when it has a `copies_at` or a non-empty `required_locations`. The unit's **copy
floor** is then the larger of its resolved `min_copies` and the map's sum, and its
target at each location is the map's count there, both multiplied for a tape-only unit
by `[compaction] tape_only_safety_multiplier`.

`[defaults] min_locations` is not a layer of this chain. It is a separate floor on the
number of distinct places, which only a tape-only unit has: `unit mark-tape-only` applies it to the unit it marks, `audit` (`location_count`) to every tape-only unit afterwards, and `snapshot mark-reclaimable` and `report reclaimable` to the version that supersedes the one released, always as set:
`[compaction] tape_only_safety_multiplier` raises copy floors, never this one.

A unit with no dotfile, or whose dotfile has no `[policy]` table, simply defers to
the next layer. That is normal. What is *not* normal is a dotfile that is present
but cannot be used: it cannot be read, it is not valid TOML, it has a table other
than `[unit]`, `[policy]` and `[excludes]`, or its `[policy]` holds an unknown key or
a bad value. Then policy resolution fails loudly: `audit` reports it as a
`policy_unresolvable` violation, and `stage create` refuses. tapectl never quietly
falls back to the weaker defaults.

The archive set layer comes from the unit's binding in the database, never from the
dotfile. A dotfile's `[unit] archive_set` is read only when the unit is first
adopted (see [`[unit]`](#unit-written-by-tapectl)), so editing it, or naming a set
that does not exist, changes nothing for a registered unit.

### A worked example

Start from `config.toml` `[defaults]` at their defaults: `min_copies = 2`,
`slice_size = "1G"`, `compression = "none"`, `warehouse_copies = 0`. Add the
archive set `critical` from the second example above: `min_copies = 3`,
`required_locations = ["home-rack", "offsite"]`, `compression = "zstd"`,
`slice_size = "4G"`, `verify_interval_days = 365`. The unit `family/letters` is
bound to `critical`, and its dotfile adds `[policy] slice_size = "2G"`.

| Field | Resolved value | From |
|---|---|---|
| copies required | 3 | archive set |
| places required | a copy of every current version at `home-rack` **and** at `offsite` | archive set |
| copy targets | one at `home-rack`, one at `offsite` (its `required_locations`) | archive set |
| copy floor | 3, the larger of `min_copies` (3) and the targets' sum (2) | archive set |
| verify interval | 365 days | archive set |
| slice size | 2 GiB | dotfile |
| compression | zstd | archive set |
| warehouse deposits | 0 | defaults |

Suppose the dotfile also had a `[policy.copies_at]` table with `offsite = 2`. That
map replaces the archive set's whole: the unit's targets become two copies at `offsite`
and none named at `home-rack`, so `audit` no longer asks for a copy at `home-rack`, and
the floor stays 3 (the larger of 3 and 2). With `offsite = 2` and `home-rack = 2` the
floor would be 4.

Now suppose the dotfile also set `compression = "none"`. The unit would archive
uncompressed, and `config check` would point out that the dotfile overrides the
archive set:

```text
warning: unit 'family/letters' dotfile sets [policy] compression — this overrides its archive set (…/letters/.tapectl-unit.toml)
  hint: remove the shadowing keys from each dotfile's [policy] table to defer to the archive set
```

### Managing archive sets

Create one from the CLI, bind units to it, and check it. The locations it names
must be registered first:

```bash
tapectl location add home-rack -d "the shelf beside the drive"
tapectl location add offsite -d "a fire-safe box at a relative's house"
tapectl archive-set create critical -d "documents we cannot lose" \
    --min-copies 3 --required-locations home-rack,offsite \
    --compression zstd --slice-size 4G --verify-interval-days 365
tapectl unit init /media/family/letters --tenant family --archive-set critical
tapectl archive-set edit critical --warehouse-copies 1
tapectl archive-set list
tapectl archive-set info critical
```

`info` shows every stored value. A `-` means the set does not set that field, so it
defers to `[defaults]`:

```text
Archive set: critical
  Description:      documents we cannot lose
  Min copies:       3
  Req. locations:   ["home-rack","offsite"]
  Encrypt:          -
  Compression:      zstd
  Checksum mode:    -
  Slice size:       4.0 GiB
  Verify interval:  365 days
  Warehouse copies: 1
  Preserve xattrs:  -
  Preserve ACLs:    -
  Dirty on metadata change: -
  Copies at:        -
  Units using:      1
  Created:          2026-09-29 08:33:13
  Updated:          2026-09-29 08:33:13
```

Or declare sets in `config.toml` and run `tapectl archive-set sync`. Remember that
`sync` sets every key a table names to the file's value, and leaves the keys it does
not name alone (see [`[[archive_sets]]`](#archive_sets)).

| Command | Flags that set policy |
|---|---|
| [`archive-set create <NAME>`](cli/archive-set.md#tapectl-archive-set-create) | `--min-copies`, `--required-locations a,b` (registered locations only), `--copies-at NAME=N` (repeatable, registered locations only), `--encrypt true\|false`, `--compression`, `--compression-level`, `--checksum-mode`, `--slice-size`, `--verify-interval-days`, `--warehouse-copies`, `--preserve-xattrs true\|false`, `--preserve-acls true\|false`, `--dirty-on-metadata-change true\|false`, `-d/--description`. A flag you leave out stays empty and defers to `[defaults]`. |
| [`archive-set edit <NAME>`](cli/archive-set.md#tapectl-archive-set-edit) | the same flags. Only the ones you pass change, and each change is recorded in the event log. |
| [`archive-set sync`](cli/archive-set.md#tapectl-archive-set-sync) | none. It reads `[[archive_sets]]` from `config.toml` and writes the keys each table names. `--dry-run` is refused. |
| [`archive-set list`](cli/archive-set.md#tapectl-archive-set-list) / [`info <NAME>`](cli/archive-set.md#tapectl-archive-set-info) | none. These show what is stored. |

A unit is bound to an archive set when it is registered: with `unit init
--archive-set`, a collection's `archive_set`, or the dotfile's `archive_set` when
the unit is adopted.

## Host values outside `config.toml`: `/etc/default/tapectl`

A host with a service user has a few values that are not the archive's but the host's:
where the daily backup goes and how many copies are kept, the priority the tape commands
run at, and what the setup was told. They are in
`/etc/default/tapectl`, root's, mode 0644. `tapectl setup --system` writes the file; the
three scheduled jobs read it (`EnvironmentFile=-/etc/default/tapectl` in each unit), and
so do `tapectl-op` and `tapectl rehearse`. tapectl itself does not read it, and a single-user home has no such
file.

```
TAPECTL_BACKUP_DIR=/var/backups/tapectl
TAPECTL_BACKUP_KEEP=14
TAPECTL_TAPE_NICE=-10
TAPECTL_TAPE_IONICE=-c2 -n0
TAPECTL_OPERATOR_SUDO=yes
TAPECTL_REHEARSE_WORK=/var/cache/tapectl/rehearsal
TAPECTL_SETUP_ANSWERS=/home/alice/myhost.toml
```

| Variable | Default | What it does | Set with |
|---|---|---|---|
| `TAPECTL_BACKUP_DIR` | `/var/backups/tapectl` | Where the daily `tapectl-backup.service` writes its dated catalog copies. It belongs on another disk than the state folder's: the setup refuses one inside the state folder, and warns and asks once about one on the state folder's filesystem or disk. | `tapectl setup --system --backup-dir DIR` |
| `TAPECTL_BACKUP_KEEP` | `14` | How many dated copies the backup job keeps. | `--backup-keep N` |
| `TAPECTL_TAPE_NICE` | `-10` | The CPU priority (`nice`, -20 to 19) `tapectl-op` gives a tape command. Empty: never raised. The drive poll gets the same value through its drop-in, below. | `--tape-nice N` |
| `TAPECTL_TAPE_IONICE` | `-c2 -n0` | The I/O priority of the same commands: `-c 1` or `-c 2` with `-n 0` to `-n 7`, or `-c 3`. | `--tape-ionice ARGS` |
| `TAPECTL_OPERATOR_SUDO` | `yes` or `no`, as you answered | The answer to the setup's question whether operators may run tapectl as the service user without a password. On `yes` the setup installed `/etc/sudoers.d/tapectl-ops`. | `--operator-sudo`, `--no-operator-sudo` |
| `TAPECTL_REHEARSE_WORK` | `/var/cache/tapectl/rehearsal` | Where `tapectl rehearse` makes its throwaway homes, when `--work DIR` names no other folder. | `--rehearse-work DIR` |
| `TAPECTL_SETUP_ANSWERS` | *(not set)* | The answers file this host was set up with, as an absolute path. While it is set, a `tapectl setup --system` without `--answers` is refused and names the file (`--answers none` runs without it). A run given another file says which one the host was set up with, and records the new one. | `--answers FILE` |

This file is the one place for these values. A drop-in for a unit cannot change one:
systemd lets an `EnvironmentFile=` win over a drop-in's `Environment=` for the same
name. Change a value by running `tapectl setup --system` again with its flag, not by
editing the file: the setup writes the file again, and names each value it would change
before it writes. `tapectl-op` checks a tape priority before it uses it: with one it cannot
use, the command runs at normal priority and one line on stderr says what is wrong.

Two more things reach the scheduled jobs from outside `config.toml`:

- **One generated drop-in per service**,
  `/etc/systemd/system/tapectl-<name>.service.d/10-paths.conf`, written by the setup. It
  holds `ReadWritePaths=` and `RequiresMountsFor=` for the state, logs, staging and backup
  folders of this host, so a job can write them inside its sandbox and never runs against
  a volume that is not mounted. Run the setup again after you move one of those folders.
  The drive poll's also holds this host's tape priority, as `Nice=` and `IOScheduling…=`
  lines: systemd sets a unit's priority itself, before the program starts, and takes no
  such setting from an `EnvironmentFile`. So the two priority values are in both files, and
  the setup writes them together.
- **Your own drop-ins** beside it (a healthcheck URL, another timer time). The package,
  an upgrade and the setup leave them alone:
  [Install, "The timers and the operator wrapper"](install.md#7-the-timers-and-the-operator-wrapper).

The units themselves are the package's and are never edited.

## Environment variables

| Variable | Read by | Effect |
|---|---|---|
| `TAPECTL_HOME` | every command | Selects the home, like `--home`. `--home` wins if both are given. An empty value counts as unset. A value that is not valid UTF-8 is refused. |
| `HOME` | every command | The default home is `$HOME/.tapectl`. If `HOME` is unset or empty and no `--home`/`TAPECTL_HOME` is given, tapectl refuses to run. |
| `TAPECTL_SYSTEM_CONFIG` | every command | Names the system config file in place of `/etc/tapectl/config.toml` ([which archive a command works on](#which-archive-a-command-works-on)). A path that does not exist switches that rule off. It is there for tests; a host has no use for it. |
| `TAPECTL_HOME_POINTER` | every command | Names the home pointer file in place of `/etc/tapectl/home` ([which archive a command works on](#which-archive-a-command-works-on)). |
| `USER` | `init` | The default operator name when `--operator` is not given. Falls back to `operator`. Under a system account (a uid below `UID_MIN` from `/etc/login.defs`, or below 1000 if the file does not set it; this includes root and a `tapectl` service user), `init` refuses without `--operator` rather than name the operator after the account. |
| `NO_COLOR` | every command | When it is set to a non-empty value, tapectl never colours its log lines on stderr. They are plain anyway whenever stderr is not a terminal. |
| `PATH` | `stage create`, `init`, `config check`, … | Used to find a bare `[tar] binary` such as `tar`. `init` and `config check` print where it was found. |
| `TAPECTL_PIPELINE_TRACE` | every command that writes a tape (`volume write`, `volume resume`, `collection run`) | When it is `1`, the write records a trace of its feed beside the session log, `<session>.pipeline.tsv`: one row every 250 ms with the queue, the threads' waits and CPU, the host's load and the staging disks' activity ([operator guide](operator-guide.md)). It changes nothing the write does. |
| `TAPECTL_PROGRESS_INTERVAL` | every long operation | Whole seconds (at least 1) between the plain `progress:` lines printed when stderr is not a terminal, in place of 30 ([operator guide](operator-guide.md)). Any other value is ignored. |
| `TAPECTL_SETUP_UNIT_DIR` | `setup` (single-user) | Where `setup` writes its systemd user units, in place of `${XDG_CONFIG_HOME:-~/.config}/systemd/user`. `setup --system` writes no unit: the package carries them. |

That is the complete list an operator can use. The source also reads test hooks,
every one named `TAPECTL_TEST_*`: `TAPECTL_TEST_PAUSE_AFTER_PLAN` and
`TAPECTL_TEST_PAUSE_AFTER_SEAL` stall a tape write partway through,
`TAPECTL_TEST_EARLY_WARNING_AT` makes the write refuse blocks as if the drive had
reported its early warning, so the tape seals short where it says,
`TAPECTL_TEST_LBP_CORRUPT_BLOCK` sends chosen blocks with a damaged protection CRC,
`TAPECTL_TEST_BACKUP_CHECK_FAILS` fails `db backup`'s check, and
`TAPECTL_TEST_SETUP_GROUPS` and `TAPECTL_TEST_SETUP_BY_ID_DIR` replace what `setup`
reads of the account's groups and the drive listing. **Never set them.** A hook that
is set says so on stderr and in the session log.
`TAPECTL_SYSTEM_ROOT` is a seam of the same kind for `setup --system`'s own tests: it puts
a folder in front of `/etc`, `/var`, `/usr/lib` and `/run`, and is empty on a host.
A build with the cargo feature `research` (never a production build) also reads the
`TAPECTL_EXP_*` experiment knobs of `docs/research/2026-10-20-write-shaping.md` §9.1;
any other build ignores them and says so once.
`TAPECTL_MHVTL`, `TAPECTL_GATE_TAPE` and `TAPECTL_PERF_TESTS` belong to the test
suites, not to the `tapectl` binary.

## Validating a configuration

### `config check`

[`config check`](cli/config.md#tapectl-config-check) is the command to run after
every hand edit. Unlike every other command, it does not stop at the first problem.
It parses the file leniently and reports all problems at once, then tests whether
the configuration will actually *work*. From the walkthrough session, on a fresh
home with no drive configured yet:

```text
$ tapectl config check
config: valid
home: /srv/tapectl (named by TAPECTL_HOME)
layout: one folder (mode 0700)
tar: tar (GNU tar) 1.35 at '/usr/bin/tar' (meets the writer's floor, GNU tar 1.35 with ACL support)
staging: '/srv/staging' exists and is writable
host check (defaults, no [host_check] table): units none; processes cargo, rustc, docker, Runner.Worker; max load 1.00/CPU; min available 2048 MiB; max memory pressure 10.00%; max I/O pressure 10.00% — `tapectl host check` runs it
note: no drive is configured, so every write refuses: add it with `tapectl drive add --name lto6 --device-tape /dev/tape/by-id/<drive>-nst`
defaults: verify_interval_days = 365 (`audit` warns when a unit has gone longer without a passing full `volume verify`; an archive set that names its own interval overrides this for its units)
```

How to read it:

| Line | Meaning |
|---|---|
| `config: valid` / `config: INVALID` followed by `- …` lines | Whether every other command can load the file. With the slice cap's `error:` line below, it is what sets the exit code: **0** when valid, **2** when invalid. |
| `layout: one folder (…)`, or `layout: split by [paths]` and the folders of the config, the state and the logs | Where the archive's files are, and each folder's mode (2.6.0). A folder that is `not there, or closed to this account` is said so. `layout: unknown until the config is mended` when the config cannot say. |
| `error: … defaults.slice_size = … is too large for backends.lto["…"].post_warning_bytes = …` (after `config: valid`) | The file loads and every command runs, but a `slice_size` cannot be sealed after the drive's early warning (ADR-0012 item 100); `config check` exits non-zero. The line names the largest `slice_size` that fits (`Set slice_size = N`: a multiple of 512 that the check itself accepts; with a `compression` set, the check holds the slice to its packed bound, and `config check` applies the same bound as `stage create`); lower it (`config set defaults.slice_size 512M`) or correct a mis-measured `post_warning_bytes`. `stage create` and `config set` refuse the same value. |
| `home: … (…)` | The home this checked, and the rule that chose it ([which archive a command works on](#which-archive-a-command-works-on)). With a [`[paths]`](#paths) table that placed the home, it names the file that holds the table. |
| `tar: …` | The tar `stage create` would run was found and meets the writer's floor (GNU tar 1.35 with ACL support). Otherwise `warning: stage create would refuse this tar: …` names what was found and the floor. |
| `staging: …` | The staging directory exists and is writable. |
| `warning: staging … has N GB free; one LTO-6 cartridge is up to 2.5 TB — a tape filled in one session will not fit …` | Staging is smaller than one cartridge of the configured drive's generation, so you cannot stage a full tape's worth before a write. `stage create` checks each unit before it runs tar: it refuses when the space is certainly too small, and asks when it may be (see [`[staging]`](#staging)). A stage can run out of space partway only if you answer yes, or pass `--yes`, at that question. |
| `note: drive "…" device path(s) not present: …` | The drive's device nodes do not exist right now. This is normal if the drive is switched off or detached. With no `device_sg` line, the note says instead that `device_sg` cannot be derived from a `device_tape` that does not exist. |
| `warning: drive "…" sets capacity_override …` | See [`[[backends.lto]]`](#backendslto). |
| `warning: unit '…' dotfile sets [policy] …` | A dotfile overrides its archive set's `compression` or `checksum_mode`. |
| `warning: unit '…' dotfile cannot be read …` | That unit's dotfile has a syntax error or an unknown key. `stage create` and `snapshot create` refuse the unit, and `audit` reports a `policy_unresolvable` violation (see [`[policy]`](#policy-yours-to-edit)). |
| `note: ….dirty_on_metadata_change = true is parsed but not consumed …` | That key does nothing in this version. See [above](#keys-that-are-accepted-but-do-less-than-their-name-says). |
| `[defaults].… is not a recognised setting …` | A misspelled or unknown `[defaults]` key. |
| `host check (…)` | The quiet-host limits in force, and whether they came from a `[host_check]` table or the defaults. |
| `ops: …` / `warning: ops: …` | Only with an [`[ops]`](#ops) table: the group that may read the session logs, and anything about the group, its membership or the home's modes that is not yet as it needs to be. |
| `note: no drive is configured, so every write refuses …` | No `[[backends.lto]]` block yet. Add the drive with [`drive add`](cli/drive.md#tapectl-drive-add). |
| `note: drive "…" has no post_warning_bytes, …` | The drive's room past its early warning is not measured, so a write's plan stops at the fill ceiling and no slice cap applies. `scripts/lto-profile.sh` measures it ([lto-profiling.md](lto-profiling.md)); the line ends with the `config set` that records it. |
| `note: collection "…" cannot run: …` | A collection's root, tenant or archive set is wrong, so its `sync`, `plan` and `run` would refuse. The line names the fix. |
| `defaults: verify_interval_days = N (…)` | The full-readback clock in force: the file's value, or 365 when the key is absent (1.2.0). It is the last line of the report. |

On a host with a service user the first lines of `tapectl-op config check` are:

```text
config: valid
home: /var/lib/tapectl (placed by [paths] in /etc/tapectl/config.toml)
layout: split by [paths]
  config: /etc/tapectl (mode 2750)
  state: /var/lib/tapectl (mode 0700)
  logs: /var/log/tapectl (mode 2750)
```

Everything after the first line is advice (the `note:` lines are new in 1.9.0). It
never changes the exit code, except an `error:` line (the slice cap's, and from 2.6.0 a
state folder that is not there), and
`config check` never edits your files or touches a tape. `--json` gives the same
report as one object, with fields such as `valid`, `problems`, `home`,
`home_source`, `layout` (from 2.6.0: `kind`, `single`, `split`, or `null` when it is not known; each folder's `path` and
`mode`; and `problem`, why the archive could not be found, else `null`), `notes`, `tar`, `staging`, `staging_space`, `tape_devices` (each
row names its drive as `drive`), `shadowing_dotfiles`, `unreadable_dotfiles` (one row per unit dotfile that cannot be
read, with `unit`, `dotfile_path` and `reason`; `[]` when none), `unknown_keys`,
`decorative_keys` (keys that do nothing, such as `dirty_on_metadata_change = true`),
`host_check` (with `warnings`
for contender names longer than 15 characters), `ops`, `defaults` (its
`verify_interval_days` is the value in force; the object is `null` only when the file did not load) and more.

Other commands fail on an invalid config with the first problem only, and exit 2:

```text
error: failed to load config: configuration error: ~/.tapectl/config.toml: defaults.compression: invalid compression "zip": accepted values are none, gzip, xz, zstd
```

### `config show`

[`config show`](cli/config.md#tapectl-config-show) prints `config.toml` exactly as
it is on disk, comments included. With `--json`, it prints the parsed TOML as JSON
instead, without the comments. It shows only what the file contains, not the
defaults filled in for keys you left out: a file that lacks `verify_interval_days`
does not show the 365 in force (`config check` does). Unlike `config check`, it loads the
config strictly first, so it fails on a file that is invalid.

```bash
tapectl config show
tapectl --json config show
```

## Related pages

- [Documentation index](README.md) and the [project README](../README.md)
- [Concepts](concepts.md): tenants, units, collections, copies and policy
- [Walkthrough](walkthrough.md): one complete session with real output
- [Operator guide](operator-guide.md): day-to-day operation, including the quiet host
- [Install](install.md): the package, `tapectl setup --system`, and every path they make on a host
- [Keys and recovery](keys-and-recovery.md)
- [Troubleshooting](troubleshooting.md): exit codes and refusals
- [Command reference](cli/README.md): [`config`](cli/config.md),
  [`archive-set`](cli/archive-set.md), [`drive`](cli/drive.md),
  [`collection`](cli/collection.md), [`host`](cli/host.md), [`unit`](cli/unit.md)
