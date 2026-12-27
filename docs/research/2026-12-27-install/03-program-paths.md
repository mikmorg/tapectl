# 03 — How tapectl finds and uses its paths today, and what `setup` and `init` do

Research for the tapectl 2.6.0 design (system layout: `/etc/tapectl`, `/var/lib/tapectl`,
`/var/log/tapectl`, `/var/cache/tapectl`, with a single-folder `--home` still working).

- Tree read: `/home/mikmorg/git/tapectl/.claude/worktrees/r65`, HEAD `e8a6d140`, `Cargo.toml:3`
  `version = "2.5.0"`. Read only: nothing was built, run or changed.
- Every `file:LINE` below is relative to that tree. "prod" means code outside a `#[cfg(test)]`
  item; counts of prod hits come from a scan that drops every column-0 `#[cfg(test)]` item.
- "(inferred)" marks a statement I concluded and did not read as a line of text.

## 0. The one-screen version

1. There is already one seam. `TapectlPaths` (`src/config.rs:2701-2712`) holds six paths, all
   derived from one `home` in `TapectlPaths::new` (`src/config.rs:2715-2724`). Production code
   constructs it in exactly four places, all in `startup::resolve_from`
   (`src/startup.rs:319, 331, 345, 359`). `config.toml`, the catalog, `keys/`, `stage-reports/`
   and `logs/` reach every command through its fields.
2. Four things do not go through it: the lock files (found from the catalog file's parent
   directory, and from the open SQLite connection's own path), `tmp/` (a string join on
   `paths.home` in two places and on the catalog's parent in a third), the default staging
   directory (`<home>/staging`, computed four times), and everything `db import` puts beside
   the live catalog. Section 3 names each.
3. Three behaviours treat "the home" as one directory whose children are all tapectl's: the
   per-command mode sweep (`ensure_dirs_shared` and `close_home_to_group`,
   `src/config.rs:2757-2844`), `db import`'s "the home must exist" check
   (`src/db/maintenance.rs:673`), and `config check`'s mode report (`src/cli/config.rs:1087`).
4. No text that reaches tape, and no Heir Kit text, names `first-run.sh`, `tapectl-op`,
   `/etc/tapectl` or `~/.tapectl`. The byte-pinned File 1 guide does name the home as a concept:
   "`init` makes a new home", "its home's `keys/`", "`--home DIR` ... (or set `TAPECTL_HOME`)".
   Those three spellings must keep meaning what they say, or the pin moves (section 6).
5. Every config struct is `deny_unknown_fields`, so any new table (`[paths]`) makes the file
   unreadable to a 2.5 binary, and `[staging] directory` has a serde default that ignores
   `--home` (section 7).

## 1. Home resolution today

### 1.1 Inputs

`startup::resolve(home_flag, config_flag)` (`src/startup.rs:258-272`) is the only impure
function of the module. It reads `TAPECTL_HOME` (259), `HOME` (260), `TAPECTL_HOME_POINTER`
(262) and the effective uid (263), then calls the pure `resolve_from` (286-360), "a function
of exactly five inputs" (274-275). The two flags are global clap options: `--config`
(`src/cli/mod.rs:103-104`) and `--home` (`src/cli/mod.rs:106-121`).

`main` resolves twice: once leniently to peek at `[logging]` before tracing starts
(`src/main.rs:81`, `.ok()`), once strictly for the command (`src/main.rs:333`).

### 1.2 Precedence (first match wins)

| # | Source | Code | Result | `HomeSource` |
|---|---|---|---|---|
| 1 | `--home DIR` | `src/startup.rs:310-312` | `TapectlPaths::new(DIR)`; checked before the environment "so an explicit flag must not be blocked by a broken `TAPECTL_HOME`" (307-309) | `HomeFlag` |
| 2 | `TAPECTL_HOME` | `src/startup.rs:313-315`, `tapectl_home_from_env` 677-692 | unset or empty falls through; a value is used as given | `TapectlHomeEnv` |
| 1+2 with `--config FILE` | | `src/startup.rs:318-326` | home from 1 or 2, and `paths.config_file = FILE` verbatim (323). No notice | as 1 or 2 |
| 3 | `--config FILE` alone | `src/startup.rs:328-335`, `config_home` 651-657 | home = FILE's parent directory (empty parent becomes `.`); `TapectlPaths::new(parent)`, so the config file is `<parent>/config.toml` and FILE's own basename is dropped (test at `src/startup.rs:1070-1087`); `ambiguous_config_home` is set and `main` prints `ambiguous_config_notice` (759-766; `src/main.rs:98-103`) | `ConfigFlag` |
| 4 | the home pointer | `src/startup.rs:341-351` | only when euid is not 0 (341) and `$HOME/.tapectl` does not exist (342, `own_home_exists` 340); `read_home_pointer` 590-638 | `Pointer(file)` |
| 5 | `$HOME/.tapectl`, existing | `src/startup.rs:353-359` | `OwnHome` when it exists | `OwnHome` |
| 6 | `$HOME/.tapectl`, not yet there | same | where `init` makes one | `Default` |

Notes on the table:

- The module doc states the order as "`--home` > `TAPECTL_HOME` > `--config`'s parent > an
  existing `$HOME/.tapectl` > the pointer > `$HOME/.tapectl`" (`src/startup.rs:19-23`). In
  code, rows 4 and 5 are one test: the pointer is consulted only when the account has no
  `~/.tapectl`, so an existing `~/.tapectl` outranks the pointer (comment 337-339).
- "Exists" means anything but `ENOENT` from `symlink_metadata` (`exists`, 575-580): a
  dangling symlink or a path the account cannot stat counts as present (571-574). It is the
  directory that is tested, not `tapectl.db`.
- No path is canonicalized or made absolute at resolution. A relative `--home` stays
  relative in `TapectlPaths`; only the printed command word makes it absolute
  (`std::path::absolute`, `src/startup.rs:179-180`).
- `HomeSource` is at `src/startup.rs:108-122`, its sentence for the operator at 126-139 and
  its `--json` key at 142-151.

### 1.3 Every refusal

| Condition | Where | Text begins |
|---|---|---|
| `--home ""` | `src/startup.rs:311`, `empty_path_error` 731-737 | "--home was given an empty path. An empty path resolves relative to the current working directory..." |
| `--config ""` | `non_empty_config` 724-729 | same text with `--config` |
| `TAPECTL_HOME` not UTF-8 | 683-689 | "TAPECTL_HOME is not valid UTF-8 ..." |
| `HOME` unset or empty, and nothing above named a home | `default_home` 712-722 | "HOME is not set (or is empty), so there is no ~/.tapectl to default to. Name the archive explicitly with --home <dir>, or set TAPECTL_HOME=<dir> ..." |
| pointer present, unreadable | 602 | "the tapectl home pointer FILE cannot be read (...)" |
| pointer not UTF-8 | 604-605 | "... is not valid UTF-8" |
| pointer empty | 607-609 | "... is empty; it must hold one absolute path" |
| pointer of more than one line | 610-614 | "... holds more than one line ..." |
| pointer names a relative path | 616-621 | "... which is not an absolute path ..." |
| pointer names a non-directory | 624-627 | "... which is not a directory" |
| pointer names a missing path | 628-631 | "... which does not exist" |
| pointer names a path this account cannot reach | 632-636 | "... which this account cannot reach (...); an `[ops] group` member can, anyone else is not meant to" |
| root, pointer file present, no `--home`, no non-empty `TAPECTL_HOME` | `root_refusal` 370-394 | "refusing to run as root: the home pointer FILE names this host's tapectl home (HOME), which belongs to the service user, and as root tapectl would open /root/.tapectl instead. Run it as the service user: tapectl-op <command> ..." |
| the home has no `tapectl.db` (any command past the gate) | `src/main.rs:418-420`, `not_initialized_message` `src/startup.rs:417-533` | names the path, the rule that chose it, and `tapectl init` only where no pointer and no `TAPECTL_HOME` is set (413-416) |
| `init` or `setup` on a home whose `keys/` holds key files and that has no catalog | `refuse_a_lost_catalog` 541-552, `archive_remains` 558-569 | names the ways to put the catalog back |

Every pointer refusal ends "fix or remove it, or name the home with --home <dir> (or
TAPECTL_HOME)" (`src/startup.rs:591-597`). Only `ENOENT` is "no pointer" (601).

### 1.4 The pointer: who reads `/etc/tapectl/home`, who writes it, and when

- Path: `DEFAULT_HOME_POINTER = "/etc/tapectl/home"` (`src/startup.rs:232`);
  `TAPECTL_HOME_POINTER` names another file (`pointer_path_from_env`, 249-254).
- The program never writes it. Readers in the binary:
  - `resolve_from` stats it on every command (296: "a stat of the pointer file (never a
    read, so a broken pointer still cannot break what outranks it)") and keeps the answer as
    `Startup.pointer_file` for messages.
  - `resolve_from` reads its content only at row 4 of the table (343).
  - `root_refusal` stats it, and reads it only to name the home in the refusal (377-386).
    `main` asks before resolving, for every command but `host` (`src/main.rs:317-321`);
    `completions` returns before that (`src/main.rs:300-310`).
- As root the pointer is never read (`pointer.filter(|p| p.euid != 0)`, 341).
- Writers, all shell: `scripts/install-systemd.sh:504-509` (`install -d -m 0755` its
  directory, `install -m 0644` the file; root-owned, one line, the home's absolute path),
  reached from `scripts/first-run.sh` step 14 and step 7 (`pointer_path`,
  `scripts/first-run.sh:435-440`: under `--home` only a pointer the caller names with
  `TAPECTL_HOME_POINTER`, never `/etc/tapectl/home`). The module doc says the same
  (`src/startup.rs:25-29`).
- Other shell readers: the acceptance scripts read it to refuse production's home
  (`scripts/span-acceptance.sh:319-321`, `scripts/shaping-drive-phase.sh:309-311`,
  `scripts/short-seal-acceptance.sh:247-249`, `scripts/lbp-acceptance.sh:314-316`);
  `scripts/record-recorded-tape.sh:98` refuses a work directory under `/etc/tapectl*`.
- `tapectl-op` does not depend on it: with a home that is not the service user's
  `~/.tapectl` it runs tapectl under `env TAPECTL_HOME=...`
  (`contrib/systemd/tapectl-op.in:22-27`).
- `/etc/tapectl` holds nothing else today. In 2.6.0 the same directory would hold
  `config.toml`; today it is root 0755 with one root 0644 file (`install-systemd.sh:508-509`).

### 1.5 What `Startup` carries, and who uses it

`Startup` (`src/startup.rs:79-104`): `paths`, `ambiguous_config_home`, `source`,
`pointer_file`, `tapectl_home_set`. Consumers:

- `home_line` (157-163): the "home: DIR (why)" line `status` and `config check` print.
- `command_word` (176-188): the spelling a printed next command needs so that it reaches
  the same home: `tapectl --home <DIR>` for `HomeFlag` and `ConfigFlag`, `tapectl-op` for
  `Pointer` (463-465), plain `tapectl` otherwise. `commands_for_this_home` (193-195) and
  `quoted_commands_for_this_home` (200-202) rewrite printed commands with it; `status` uses
  it for its `next:` block (`next_for_this_home`, `src/cli/status.rs:935-945`), `setup` for its last step.
- `not_initialized_message` (417-533): reads `paths.home`, `paths.keys_dir`,
  `paths.config_file`, the source and the pointer facts.
- `setup::refuse_who_and_where` (`src/setup.rs:343-352`) refuses when `source` is `Pointer`.

### 1.6 What happens before and after resolution in `main`

`run` (`src/main.rs:291-734`), in order: `completions` (300-310) → root refusal (317-321) →
`startup::resolve` (333) → `setup` (343-346) → `init` (349-364) → `host` (375-387; loads the
config when it exists) → `status` (396-400; before the gate and before any directory is made
or chmodded) → `db import` (408-414) → the initialization gate, `paths.is_initialized()`
which is `db_file.exists()` (418-420; `src/config.rs:2847-2849`) → `peek_ops_group`,
`ensure_dirs_shared`, `share_logs_with_group` (434-438) → the session log
(`progress::start_session(Some(&paths.logs_dir), ...)`, 456) → `config check` (485-496) →
`config set|add|remove` (502-511) → `Config::load(&paths.config_file)` (576-583) → `drive`
(599-603) → `db::open(&paths.db_file)` (613-626) → the command.

Two lenient reads of `config.toml` happen before the strict load: `peek_logging_config`
(`src/startup.rs:800-808`) and `peek_ops_group` (816-822). Both go through
`paths.config_file`.

## 2. The path map

Columns: what it is; where it is today; the code that computes the location; whether
config can move it today; how many places compute it on their own.

### 2.1 Inside the home

| File or directory | Location today | Computed by | Movable by config today | Independent computations |
|---|---|---|---|---|
| Config file | `<home>/config.toml` | `TapectlPaths::new`, `src/config.rs:2717` | No. Only `--config FILE` together with `--home`/`TAPECTL_HOME` (`src/startup.rs:323`) | 1. Every use reads `paths.config_file` (50 prod hits: `src/main.rs`, `src/startup.rs`, `src/setup.rs`, `src/cli/config.rs:51-232`, `src/cli/backend.rs:118-254`, `src/cli/collection.rs:1177-1307`, `src/cli/status.rs:916`) |
| Config edit temp file | `.config-edit-*.tmp` beside the canonicalized config file (through a symlink) | `config_edit::replace_file`, `src/config_edit.rs:2168-2198` (2171, 2181-2185) | follows the config file | 1 |
| Catalog | `<home>/tapectl.db`, mode 0600 | `src/config.rs:2718`; modes at `src/db/mod.rs:54-63` | No | 1 (`paths.db_file`, 104 prod hits) |
| Catalog sidecars | `tapectl.db-wal`, `tapectl.db-shm`, 0600 | SQLite; `sidecar_path`, `src/db/mod.rs:59-63` | follow the catalog | 1 |
| Kept catalog of `db import` | `<catalog's directory>/tapectl-replaced-<stamp>.db` | `kept_catalog_path`, `src/db/maintenance.rs:610-619` | follows the catalog | 1 |
| Incoming catalog of `db import` | a temp file beside the live catalog, renamed over it | `src/db/maintenance.rs:792`; `sync_parent_dir` 631-638 | follows the catalog | 1 |
| Keys | `<home>/keys/<tenant>-<alias>.age.key` (0600) and `.age.pub`; the escrow `.age.pub` only | `src/config.rs:2719`; `keys::key_paths(keys_dir, tenant, alias)` (`src/crypto/keys.rs`, named `{tenant}-{alias}` by `src/naming.rs:9`) | No | 1 for the directory (`paths.keys_dir`, 80 prod hits). Four spots build a `.age.pub` file name by hand instead of through `key_paths`: `src/cli/key.rs:595` (import), `:996` and `:1092` (escrow), `:1297` (reactivate) |
| Stage reports | `<home>/stage-reports/` | `src/config.rs:2720`; written at `src/staging/mod.rs:2408-2457` | No | 1 (`paths.stage_reports_dir`, 9 prod hits) |
| Session logs | `<home>/logs/<UTC>-<command>-<pid>.log`, 0600, or 0640 under `[ops] group` | `src/config.rs:2721`; `progress::start_session`, `src/progress.rs:767-793` (file name 787, `session_id_for` 728); mode `open_private_log` 885-897, set by `share_logs_with_group` 881 | No. `[logging]` has `level` and `format` only (`src/config.rs:1188`) | 1 writer (`src/main.rs:456`). Readers: `src/cli/status.rs:1161-1179`, `src/cli/config.rs:1087-1104`, `src/cli/drive.rs:1311` |
| Pipeline trace | `<session>.pipeline.tsv` beside the session log, the log's mode | `pipeline_trace::trace_path(log)`, `src/pipeline_trace.rs:516-523`; `open_beside` 527-539 | follows the log | 1 (derived from the log's path, not from `logs_dir`) |
| A child session's log | in the parent session log's directory | `src/progress.rs:1346-1348` (`self.log_path().and_then(Path::parent)`) | follows the log | 1 |
| Locks | `<catalog's directory>/locks/stage-<id>.lock`, `stage-admission.lock`, `volume-<id>.lock`, `drive-<node>.lock` | `src/staging/lock.rs:41-44`, `85-88`, `194-197`, `381-402`; directory listing at `533-536` and `597-600` | No | 7: the six in `lock.rs` plus `src/config.rs:2773` (`self.home.join("locks")`), which only creates and chmods it. None is a `TapectlPaths` field |
| Work files | `<home>/tmp/<prefix>XXXX/`, 0700: `.tar-probe-`, `.tar-list-`, `.catalog-snapshot-`, `.rebuild-`, `.static-probe-` | `staging::home_work_dir(paths, prefix)`, `src/staging/mod.rs:2143-2151` | No | 3: `src/staging/mod.rs:2144`, `src/config.rs:2774`, and `src/staging/clean.rs:1749-1753` (the sweep, from `db_file.parent()`) |
| Default staging directory | `<home>/staging/` | see 2.3 | Yes: `[staging] directory` | 4: `src/config.rs:1080-1085` (serde default, from `$HOME`), `src/main.rs:803`, `src/setup.rs:262`, `src/setup.rs:1180` |

Callers of `home_work_dir` (prod): `src/main.rs:914` (init's tar probe),
`src/cli/catalog.rs:511` (`catalog rebuild`: the decrypted operator envelope, plaintext
`catalog.db` and `MANIFEST.toml`), `src/cli/config.rs:316` (falls back to
`std::env::temp_dir()` at 323 when the home directory is not there),
`src/crypto/escrow_kit.rs:395` and `:1089`, `src/staging/mod.rs:1392` and `:1553`,
`src/volume/write.rs:2092` (the write's plaintext `catalog_snapshot.db`, with `index/` and
`tables/` beside it, `2120` and `2125`). The reason the work files are in the home is a
ruling: plaintext file names stay on the encrypted home device, never under staging and
never in `/tmp` (`docs/adr/0012-*.md:1124-1135`, 2026-10-06 items 4 and 6;
`src/cli/catalog.rs:500-504`; `src/volume/write.rs:2086-2090`).

### 2.2 Outside the home, written by the program

| File or directory | Location | Computed by | Movable | Notes |
|---|---|---|---|---|
| Staging (slices of each stage set, `sessions/<label>-<uuid>/`, read-slices and compaction folders) | `[staging] directory` | `config.staging.directory`, read or set at 19 prod sites: `src/staging/mod.rs:1411, 2329, 2488`; `src/staging/clean.rs:570, 1030, 1059, 1593, 1674, 1824`; `src/volume/write.rs:2426-2428`; `src/volume/recovery.rs:432`; `src/collection/plan.rs:191, 324`; `src/policy/depth_check.rs:235`; `src/cli/unit.rs:1269`; `src/cli/config.rs:329`; `src/setup.rs:268, 1179, 1253` | Yes | already one config value; the only path config moves today |
| Catalog backups | the operator's `PATH` argument to `db backup`; a directory gets `tapectl-YYYYmmddTHHMMSSZ.db` | `backup_file`, `src/db/maintenance.rs:37-43`; `check_backup_destination` 150-191 never creates a directory | argument only, no default | `--include-keys` copies `keys/` whole to `<dest>.keys` (`keys_backup_path` 29-31; `copy_dir_all`, 358-359). `config.toml` is never copied |
| Setup's backup directory | default `~/tapectl-backups`, 0700 | `src/setup.rs:2062`, created 2077-2081 | `--backup-dir` | baked into the unit file's `ExecStart` |
| Setup's unit files | `${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/` | `Facts::from_env`, `src/setup.rs:140-147`; `TAPECTL_SETUP_UNIT_DIR` overrides (`docs/configuration.md:1123`) | env only | four files, `UNIT_FILES` `src/setup.rs:34-39` |
| Heir Kit | the operator's `DIR` argument to `key escrow-kit`, made 0700 | `src/cli/key.rs:161-164, 610-640`; `escrow_kit::generate`, `src/crypto/escrow_kit.rs:457-483` | argument only | copies `current_exe` in as `tapectl-<version>` (464, 846) |
| Restore scratch | `.tapectl-restore-tmp` inside `--to` or `--scratch DIR` | `src/volume/restore.rs:173-176`; "Never `$TMPDIR`" (98-102, 231-234) | flag | `.tapectl-repair-tmp` likewise (`src/volume/restore/fill.rs:708`) |
| `sg_logs` decode input | a `NamedTempFile` in the system temp directory | `src/tape/log_pages.rs:236` | `TMPDIR` (inferred: `tempfile`'s default) | drive log page bytes, no file names |
| Setup's tar probe | `std::env::temp_dir()` | `src/setup.rs:469` | `TMPDIR` (inferred) | runs before the home exists |
| Per-unit dotfile | `.tapectl-unit.toml` in each archived directory | `src/unit/` | n/a | archive side, listed for completeness |

### 2.3 Host paths the program reads and never writes

`/etc/tapectl/home` (section 1.4); `/etc/login.defs` (`src/tenant/mod.rs:364`);
`/var/lib/systemd/linger/<user>` (`src/setup.rs:157`); `/dev/tape/by-id`
(`src/setup.rs:151`); `/sys/class/scsi_tape` (`src/tape/drive_identity.rs:64`); `/proc/*`
(`src/host_check.rs:310-320`, `src/pipeline_trace.rs:424-911`, `src/staging/jobs.rs:97`,
`src/staging/lock.rs:744` `/proc/locks`). The binary names no `/var/lib/tapectl`,
`/var/log/tapectl`, `/var/cache/tapectl` or `/run/tapectl` anywhere in `src/`
(`/run/tapectl/tape.lock` belongs to the scripts: `contrib/tmpfiles.d/tapectl.conf`).

Environment the path logic reads (prod): `TAPECTL_HOME`, `HOME`, `TAPECTL_HOME_POINTER`
(`src/startup.rs:259-262, 401-403`); `HOME` again for the staging default
(`src/config.rs:66-69`, falling back to `/root/.tapectl`); `USER` (`src/main.rs:787`,
`src/setup.rs:118`); `PATH` (`src/setup.rs:162`, `src/cli/key.rs:629`, `src/tar/probe.rs:184`);
`XDG_CONFIG_HOME` and `TAPECTL_SETUP_UNIT_DIR` (`src/setup.rs:140-147`). No
`XDG_STATE_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME` or `TMPDIR` is read by name.

### 2.4 The staging default in detail

- `StagingConfig.directory` defaults to `default_staging_dir()` = `default_home()/staging`
  (`src/config.rs:1080-1085`), and `default_home()` is `$HOME/.tapectl`, or
  `/root/.tapectl` when `HOME` is unusable (`src/config.rs:66-69`). This default knows
  nothing of `--home`: a `config.toml` with no `[staging] directory` stages under
  `$HOME/.tapectl/staging` whatever home is in use. Pinned by the test at
  `src/config.rs:3208`.
- `init` and `setup` avoid that by always writing the key: `make_home` sets
  `cfg.staging.directory = <home>/staging` before saving (`src/setup.rs:262-269`); `init`'s
  dry run prints the same join (`src/main.rs:803`); setup step 2 falls back to it
  (`src/setup.rs:1176-1180`). The comment at `src/setup.rs:252-257` says why (issue #140:
  "the home a fresh init is actually using may be `--home`/`TAPECTL_HOME` rather than the
  default one the serde default can see").

## 3. The seam

### 3.1 What exists

```rust
// src/config.rs:2701-2724
pub struct TapectlPaths {
    pub home: PathBuf,
    pub config_file: PathBuf,
    pub db_file: PathBuf,
    pub keys_dir: PathBuf,
    pub stage_reports_dir: PathBuf,
    pub logs_dir: PathBuf,
}
```

- Built in prod only by `resolve_from` (`src/startup.rs:319, 331, 345, 359`), always from one
  `home`. `--config` with `--home` is the single case where a field is overwritten after
  construction (323).
- Methods: `ensure_dirs` (2739-2741), `ensure_dirs_shared` (2757-2810),
  `close_home_to_group` (2823-2844), `is_initialized` (2847-2849).
- Tests build it directly from a temp directory: 189 constructions in `src/` test modules
  and 29 in `tests/` (14 files); 16 files in `tests/` pass `--home` (87 hits). All of them
  give one folder and expect the six children inside it.

So a layout type that is still constructed by `TapectlPaths::new(home)` for the
single-folder case, and by one new constructor for the system layout, leaves every one of
those tests as it is (inferred).

### 3.2 Call sites that bypass it

A. **Locks, from the catalog's path.** `src/staging/lock.rs`: `lock_path` 41-44,
`admission_lock_path` 85-88, `volume_lock_path` 194-197, `drive_lock_path` 381-402,
`live_volume_sessions` 529-536, `take_every_session_lock` 593-600. Each takes
`db_file.parent()` and joins `locks`. Several are reached with no `TapectlPaths` at all:
`db_file_of(conn)` (203-205) asks SQLite for the connection's file, and
`acquire_volume` (217-242), `volume_session_live` (310-337), `hold_drive_for_contact`
(446 on) and `staging/jobs.rs:299` use that. The stated reason (37-40): "derivable from the
DB path alone, because `db::open(path)` has no `Config` and thus no other source of truth".
`db::open` itself probes them: `recover_orphaned_sessions(&conn, path)`
(`src/db/mod.rs:52`), so every open of a catalog creates `<its directory>/locks/`.
Consequence: wherever the catalog goes, `locks/` goes with it, with no change, and a
`locks_dir` field would have to be threaded through `db::open` and every `&Connection`
caller to put it anywhere else.

B. **`tmp/`, three ways.** `src/staging/mod.rs:2144` (`paths.home.join("tmp")`),
`src/config.rs:2774` (`self.home.join("tmp")`, to create and chmod it), and the 24-hour
sweep `reclaim_home_leftovers(db_file)` (`src/staging/clean.rs:1748-1765`), which takes "the
directory holding the catalog" as the home (1747) and reads `home.join("tmp")`; called
from `src/cli/staging.rs:503` with `&paths.db_file`. In a split layout the first two
follow `home` and the third follows the catalog, so they stop agreeing unless `tmp` becomes
one field.

C. **The default staging directory**, four computations (section 2.4).

D. **`db import`.** `paths.home.is_dir()` is required (`src/db/maintenance.rs:673-680`,
message "beside its config.toml and keys/"); the kept and incoming files sit beside the live
catalog (610-619, 792); `take_the_session_locks(live)` (752, 1235-1250) goes to
`lock::take_every_session_lock(live, ...)`.

E. **The mode sweep.** `ensure_dirs_shared` chmods `home`, `keys`, `stage-reports`, `logs`,
`locks`, `tmp` on every command past the gate (`src/config.rs:2775-2805`; `src/main.rs:434-438`),
and with an `[ops] group`, `close_home_to_group` strips group and other bits from every
direct child of `home` except `logs_dir`, whatever made it (2823-2844). `config check`
reports on the same two directories (`src/cli/config.rs:1087`).

F. **Setup's own places**, from `$HOME`, not from the home: the unit directory
(`src/setup.rs:140-147`), the backup default (2062), and the test "is this the default
home" (`self.facts.user_home.join(".tapectl")`, 1968-1969), which decides whether the unit
files carry `Environment=TAPECTL_HOME=`. `same_disk(&backup_dir, &self.paths.home)` (2096)
compares the backup directory with the home, where the catalog is what matters.

G. **Messages that spell a child's name.** The word `keys/` is literal in
`src/crypto/keys.rs:697, 704, 781, 788`, `src/db/maintenance.rs:924`,
`src/startup.rs:471, 564`, `src/setup.rs:1439`; "`<home>/logs/`" in `src/main.rs:390`,
`src/cli/status.rs:14`, `src/pipeline_trace.rs:8`; "~/.tapectl/config.toml" in
`src/error.rs:1208` and `config_file_named` (`src/config.rs:2249-2254`: "by default
~/.tapectl/config.toml").

H. **Uses of the `home` field itself** (32 prod hits): the directory work in E
(`src/config.rs:2773-2776, 2785, 2825`); the joins in B and C; display in messages and
JSON (`src/main.rs:752, 822, 835, 924, 934`; `src/setup.rs:349, 1128, 1980, 1985, 2102`;
`src/startup.rs:160, 418`; `src/cli/config.rs:637, 1074`; `src/cli/status.rs:1091`); the
command word (`src/startup.rs:179-180`); existence tests (`src/cli/config.rs:315`,
`src/db/maintenance.rs:673`); F's two comparisons.

### 3.3 What a layout type would have to carry

Read from the above; the grouping is mine (inferred):

- The six fields it has, with `home` kept as "the folder the operator named" for the
  single-folder case and for every message that prints it.
- `locks_dir`: either a field threaded into `db::open` and the `&Connection` paths, or a
  stated rule that it is always `<catalog's directory>/locks` (what the code does now).
- `work_dir` (today `<home>/tmp`), read by `home_work_dir`, by `ensure_dirs_shared` and by
  the sweep in `clean.rs`. It holds plaintext file names, so the 2026-10-06 ruling on the
  encrypted home device applies to wherever it goes.
- `default_staging_dir`, to replace the four computations.
- The set of directories the program owns and chmods, each with its mode, and the one
  directory whose children are swept under `[ops] group`. Today that is "home and its
  children"; with config in `/etc/tapectl` the sweep must not be aimed at a directory that
  also holds the pointer or other files.
- The kind of layout and how it was chosen (today `HomeSource`), for `home_line`,
  `command_word`, `not_initialized_message`, and for setup's unit files
  (`environment_line`, `units_serve_home`, `src/setup.rs:935-960`), which today identify an
  archive by one `TAPECTL_HOME=` assignment.
- What "the archive's identity" is where code compares homes: `units_serve_home`
  (`src/setup.rs:949-960`), the default-home test (1968-1969), `escrow_kit`'s self-test,
  which runs the kit's binary with `--home <work>/h init` (`src/crypto/escrow_kit.rs:393-442`).

## 4. `setup` today

Source: `src/setup.rs` (2,750 lines), `src/cli/setup.rs` (125 lines). Help:
`src/cli/mod.rs:460-485`.

### 4.1 Who and where

- For one person on their own account: "runs as the person's own account, never root or
  sudo" (`src/setup.rs:1-18`); "a host with a service user is set up by scripts/first-run.sh
  instead" (`src/cli/mod.rs:462-463`; ADR-0012 items 228 and 229,
  `docs/adr/0012-*.md:2748-2753`).
- Dispatched before the initialization gate (`src/main.rs:343-346`).
- Refusals before any step (`refuse_who_and_where`, `src/setup.rs:324-354`): `--json`
  (325-331); root (332-339); a home chosen by the pointer (343-352: "it was named by the
  home pointer ..., so it is this host's service home, set up and upgraded by
  scripts/first-run.sh and used through `tapectl-op <command>`. For a home of your own,
  name it: `tapectl --home DIR setup`"); then `refuse_a_lost_catalog` (319).
- `run_steps` (356-451): no terminal and no `--yes`/`--dry-run` is refused (363-371); the
  tar floor is checked first, before a home is made (375; `tar_floor` 463-488); a bad
  `--escrow-public-key` is refused before step 1 (379-391); `signal::check` runs between
  steps; a failed collection sync or `config check` fails the run (432-449).

### 4.2 Flags

`SetupArgs` (`src/cli/setup.rs:30-108`): `--staging DIR`, `--device PATH`, `--generation`,
`--operator NAME`, `--escrow-public-key KEY_OR_FILE`, `--mint-escrow` (conflicts with the
former), `--location NAME` (repeatable), `--collection-root DIR`, `--collection NAME`,
`--tenant NAME`, `--backup-dir DIR`, `--no-timers`. Globals: `--yes`, `--dry-run`, `--home`,
`--config`. `Mode` is `Ask`, `Yes` or `DryRun` (`src/setup.rs:62-80`).

### 4.3 Steps, what each writes, and its "already done" test

| # | Step | Code | Writes | Skipped as done when |
|---|---|---|---|---|
| 1 | home | `src/setup.rs:1126-1167`; `make_home(paths, false)` 241-292 | the six directories at 0700 (`ensure_dirs`), `config.toml` (`Config::default()` with `staging.directory = <home>/staging`, then `LTO_BACKEND_EXAMPLE` and `HOST_CHECK_EXAMPLE` appended as comments), `tapectl.db`. A `config.toml` already there is kept and only the catalog is made (`existing_config` 195-220, issue #538); one that does not load is refused | `paths.is_initialized()` (1130) |
| 2 | staging | 1171-1262 | the directory at 0700; `config set staging.directory` through `cli::config::run_edit` (1253) | no `--staging`, a config exists and its directory is there (1181) |
| 3 | drive | 1266-1347 | a `[[backends.lto]]` entry through `cli::backend::add`; the device from `/dev/tape/by-id`, generation from the model, the tape never opened | the config has a backend (1268) |
| 4 | keys | 1435-1573 | the operator tenant and its two key pairs in `keys/`; the escrow public key row and `.age.pub`; the escrow secret printed once on stderr and stored nowhere | an operator tenant exists (1437-1440); an escrow key is registered (1482-1489). Under `--yes` minting needs `--mint-escrow` (1496-1505, item 320) |
| 5 | locations | 1610-1674; `arm_two_places` 1682-1726 | `location` rows (defaults `home`, `offsite`); `defaults.copies_at` in `config.toml` | no `--location` and two or more locations exist (1613) |
| 6 | collection | 1730-1904; `register_units` 1907-1953 | a `[[collections]]` entry; unit rows and `.tapectl-unit.toml` dotfiles on yes | the config has a collection (1736; it is synced again in preview so a refused folder is not called done, 1745-1751) |
| 7 | timers | 1957-2129 | the backup directory (default `~/tapectl-backups`, 0700); four unit files in the user unit directory: `tapectl-backup.service` (`ExecStart=<exe> db backup <dir> --keep 14`), `tapectl-backup.timer`, `tapectl-audit.service` (`<exe> audit`), `tapectl-audit.timer` (`unit_files` 1036-1083). Files only: it prints `systemctl --user daemon-reload && systemctl --user enable --now ...` (2124-2128) | all four exist and serve this home (2022-2026); `--no-timers` skips |
| 8 | check | 2156-2172 | nothing; runs `config check` | never |
| 9 | root block | 2176-2206; `root_lines` 864-906 | nothing; prints what needs root, as one block: `usermod -aG` for the drive's group, `apt install` for `sg3-utils` and `mt-st`, the pinned age by `curl` and sha256 into `/usr/local/bin`, `loginctl enable-linger` | n/a |
| 10 | next | 2210-2292 | nothing; prints the commands for the first two copies, spelled for this home | n/a |

Step 7 and the home: the unit files get `Environment=TAPECTL_HOME=<home>` only when the
home is not `$HOME/.tapectl` (`src/setup.rs:1968-1969`; `environment_line` 935-945). If the
four files exist and serve another home, setup refuses to overwrite them: "One account has
one pair of user timers" (1970-1990, #599 9-5). It replaces an older setup's unit text only
when the installed file is byte-identical to that older text (1991-2056; items 349 Q41 and
365 Q14).

### 4.4 The idempotence rule

Stated in the module doc (`src/setup.rs:8-11`) and the help (`src/cli/mod.rs:478-483`): each
step is skipped when its work is already done, so a stopped run is finished by running
setup again, and a run on a finished home changes nothing and says so ("setup: every step
was already done; nothing changed", 2214). `--yes` takes every default and refuses a
question that has none, naming its flag. `--dry-run` writes nothing.

### 4.5 Tests

- `tests/setup.rs` (1,330 lines). Its `World` harness (17-127) runs the binary with
  `--home <tmp>/archive`, `HOME=<tmp>/user`, `USER=friend`, `TAPECTL_HOME` and
  `XDG_CONFIG_HOME` removed, and `TAPECTL_SETUP_UNIT_DIR`, `TAPECTL_TEST_SETUP_GROUPS`,
  `TAPECTL_TEST_SETUP_BY_ID_DIR` set. Tests, by line: 152
  `yes_with_the_needed_flags_finishes_a_working_home`, 360
  `a_second_run_is_a_no_op_that_says_done`, 389, 414 `a_dry_run_writes_nothing`, 432, 446,
  498 `yes_without_mint_escrow_refuses_and_mints_nothing`, 529, 542, 559, 579, 611, 669
  `setup_keeps_a_config_toml_it_finds`, 686, 703, 724
  `setup_writes_its_two_places_to_copies_at`, 763, 780, 839, 863, 905
  `setup_refuses_a_home_chosen_by_the_pointer`, 961, 981, 991
  `timers_written_for_another_home_are_not_already_done`, 1037, 1096, 1149, 1169
  `first_run_step_12s_eject_hint_names_the_home_through_op_cmd`, 1239
  `a_tar_below_the_floor_stops_setup_before_it_makes_a_home`, 1264, 1287, 1306.
- Unit tests in `src/setup.rs:2306-2750` (the root block, the environment line, age
  versions, the unit files' text, the drive question, the escrow question, `absolute_dir`).

### 4.6 What it does not do that the shell installer does

Read from `scripts/first-run.sh:5-39` (its own step list), `scripts/install-systemd.sh:9-37`
(what that script installs), ADR-0012 item 229 (`docs/adr/0012-*.md:2750-2753`: "No service
user, ACLs, `tapectl-op` or `/etc/tapectl/home` pointer") and `src/setup.rs:1-18`:

| The installer | `setup` |
|---|---|
| step 1 Rust toolchain; step 3 release build and system-wide install (`/usr/local/bin/tapectl`); step 4 the test suite | none: it is the installed binary |
| step 2 installs `mt`, `sg3-utils`, `acl`, `python3`, `lsscsi`, the pinned age | prints the root lines for `sg3-utils`, `mt-st`, age and the drive group; runs none (`root_lines`, 864-906) |
| step 5 the service user (`useradd --system --create-home --home-dir /var/lib/<user>`, `scripts/first-run.sh:1859-1861`) | refuses root; works on the caller's account |
| step 6 finds the drive by serial and proves the service user can open it; installs `/etc/tmpfiles.d/tapectl.conf` for `/run/tapectl` | finds the drive under `/dev/tape/by-id`, never opens it |
| step 7 `init` as the service user, the `[ops] group`, the pointer | steps 1 and 4; no group, no pointer, and refuses a pointer-chosen home |
| step 9 the Heir Kit; step 10 a location; step 11 tenants, units and read ACLs on the sources | locations and one collection; no Heir Kit, no ACLs, no tenant beyond the operator |
| step 12 the rehearsal on a test cartridge; step 13 the first production tape | none: it prints the commands |
| step 14 through `install-systemd.sh`: system units in `/etc/systemd/system` (audit, backup, and `tapectl-drive-poll`), the wrappers in `/usr/local/lib/tapectl/`, `/usr/local/bin/tapectl-op`, `/etc/tapectl/home`, bash completion, man pages, the backup directory (`/var/backups/tapectl` by default, `scripts/install-systemd.sh:93`) | user units for backup and audit only, as files; no drive-poll timer, no wrapper, no completion or man install |
| `--upgrade` (item 192) | no upgrade path |
| `--profile` files (`contrib/hosts/*.profile`) | flags only |

One fact about the installer's default that the 2.6.0 layout meets head on: a new service
user's home directory is `/var/lib/<user>`, so the default tapectl home of a `first-run.sh`
install is `/var/lib/tapectl/.tapectl` (`scripts/first-run.sh:98, 219, 433, 1859`), and the
shipped units say `Environment=HOME=/var/lib/tapectl` and
`ReadWritePaths=/var/lib/tapectl/.tapectl` (`contrib/systemd/tapectl-audit.service:17, 41`;
`tapectl-backup.service:18, 57`; `tapectl-drive-poll.service:14, 53`). home2 is the
exception by profile: `/srv/archive_meta/tapectl/home` (`contrib/hosts/home2.profile:75, 81`).

Not found: I searched `src/`, `tests/`, `docs/` and `scripts/` for a comment or ruling that
says setup is "not fenced by `--home`" and found none. The nearest facts are that the unit
directory comes from the environment and not from the home (`src/setup.rs:99, 140-147`)
and the "one pair of user timers" refusal (1970-1990).

## 5. `init` today

`cmd_init` (`src/main.rs:737-987`), dispatched at `src/main.rs:349-364`, before the gate.
Flags (`src/cli/mod.rs:498-532`; the command's help 487-497): `--operator NAME`, `--no-escrow`, `--escrow-public-key
KEY_OR_FILE` (conflicts with `--no-escrow`), `--operator-key PATH`; globals `--json`,
`--dry-run`.

In order:

1. Refuses a home that is already initialized: "tapectl is already initialized at HOME"
   (751-753), then `refuse_a_lost_catalog` (754).
2. Parses `--escrow-public-key` (761-764) and `--operator-key` (770-777) before any side
   effect.
3. The operator's name, `operator_name_for_init` (785-790; `src/tenant/mod.rs:322-340`):
   `--operator`, else `$USER`, else "operator". Under a system account (uid below `UID_MIN`
   of `/etc/login.defs`, default 1000, `src/tenant/mod.rs:348-365`) it refuses without
   `--operator` (issue #357). So `init` already runs as a service user, and only asks for
   the person's name.
4. `existing_config` (796): a `config.toml` already in the home is kept, never replaced;
   one that does not load is refused before anything is made.
5. `--dry-run` (802-855) prints what would be made, with the staging directory as
   `paths.home.join("staging")` (803), and makes nothing.
6. `setup::make_home(paths, true)` (860-864; `src/setup.rs:241-292`): `ensure_dirs` (home,
   `keys`, `stage-reports`, `logs`, `locks`, `tmp`, all 0700); `config.toml` from
   `Config::default()` with `staging.directory = <home>/staging`, that directory created at
   0700, and the two commented examples appended; `db::open`, which makes the catalog and
   runs every migration.
7. The operator tenant: `add_tenant` mints `<name>-primary` and `<name>-backup` key pairs
   in `keys/` (`src/tenant/mod.rs:9-96`), or `add_tenant_adopting` stores the given identity
   byte for byte as `keys/<name>-primary.age.key`, 0600 (869-880).
8. Escrow (895-909): none with `--no-escrow`; `adopt_escrow_recipient`
   (`src/cli/key.rs:1043-1097`) for `--escrow-public-key`; otherwise
   `create_escrow_recipient` (`src/cli/key.rs:953-1004`), which writes only the public half
   (`keys/<operator>-escrow.age.pub` and a catalog row), and
   `print_escrow_secret_warning` (`src/cli/key.rs:1353-1357`): the secret once, on stderr,
   stored nowhere.
9. A tar probe in `home_work_dir(paths, ".tar-probe-")` (913-916).
10. Output (922-984): "tapectl initialized at HOME", the operator, "database: PATH",
    "config: PATH", the escrow line, the tar line, then `INIT_NEXT_STEPS` (992-1014): tenant
    add, drive add, collection add or unit init, location add, volume write. `--json` has
    `home`, `operator`, `operator_id`, `operator_key_adopted`, `config_kept`,
    `tar_available`, `escrow_public_key`, `next`. The JSON carries no `database` or `config`
    key, only `home`.

`init` makes no backend, location, collection or timer, and installs nothing outside the
home. It does not test who owns the home, and it does not write the pointer.

## 6. Generated texts that name host paths, the installer or the wrapper

### 6.1 On tape (byte-pinned)

`tests/on_tape_golden.rs` pins every generated plaintext. A change to any line below moves
a pin, which is a CTO decision in a commit of its own (`CLAUDE.md`).

| Text | Generator | Pin | What it names |
|---|---|---|---|
| File 1, the System Guide | `generate_recovery_guide_for_media`, `src/volume/layout.rs:678` on | `FILE_1_LTO8` (golden 1335, test 3379), `FILE_1_LTO6` (golden 3384, test 5427) | see below |
| RESTORE.sh (File 2) | `src/volume/heir/RESTORE.sh` | sha256, golden 6358-6377 | no home, no config, no installer: a search finds no `tapectl-op`, `first-run`, `/etc/tapectl`, `~/.tapectl`, `TAPECTL_HOME`, `--home`, `tapectl.db` or `config.toml`. It does have `apt install mt-st` (975), `~/kit` (1534) and the literal `tapectl 2.2.0` (10, 693, 828, 1446-1447, 1515) |
| Operator envelope `RECOVERY.md`, catalog section | `RECOVERY_CATALOG_DB`, `src/volume/build.rs:955-976` on | golden 6334, test 6345 | "the source `tapectl.db`" and "the `tapectl.db` it was generated from": the catalog's file name |

File 1's lines on the home (the same in both generations):

- `src/volume/layout.rs:855-857` (golden 1500, 3549): "**Installation**: one tapectl setup,
  with its own catalogue ... and its own keys". Here "setup" is the noun, not the command.
- `src/volume/layout.rs:2020` (golden 2853, 4902): "the repository's own documentation
  (`docs/keys-and-recovery.md`, runbook C) gives the commands".
- `src/volume/layout.rs:2033` (golden 2866, 4915):
  `tapectl init --operator OPERATOR_NAME --escrow-public-key ESCROW_PUBLIC`.
- `src/volume/layout.rs:2037-2040` (golden 2870, 4919): "`init` makes a new home for the
  recovery and registers the escrow PUBLIC key ... (Run as an ordinary user, `init` without
  `--operator` names the operator after your login; run as root, under `sudo`, it refuses
  without one.)"
- `src/volume/layout.rs:2050-2052` (golden 2885, 4934): "leave `--key` off the restore,
  which then reads the key from its home's `keys/`".
- `src/volume/layout.rs:2054-2056` (golden 2887-2889, 4936-4938): "Give `--home DIR` right
  after `tapectl` (or set `TAPECTL_HOME`) to name the recovery's home; under `sudo`, which
  drops the variable, give `--home DIR`."
- Also host commands: `sudo usermod -aG tape`, `apt` (golden 1850-1925).

What this fixes for 2.6.0 without a re-pin: `tapectl init` with no `--home` must still make
a working home for an ordinary user; `--home DIR` and `TAPECTL_HOME` must still name a
whole home; a home must still have a `keys/` the restore reads; `init` as root must still
refuse without `--operator`; the catalog file must still be `tapectl.db`. Tapes already
written say these things, and no later build can change them.

### 6.2 The Heir Kit (not on tape; its recovery lines are asserted by tests)

`render_cover_text` (`src/crypto/escrow_kit.rs:1563` on) and `render_cover_html` (2455 on):

- 1664: "`tapectl init` showed the secret ONCE, when this archive was created."
- 1785-1796: "Give tapectl a home of its own FIRST ... a plain `tapectl init` would make a
  NEW escrow identity ...", then `export TAPECTL_HOME="$HOME/tapectl-recovery"`,
  `age-keygen -y escrow.key > escrow.pub`, `tapectl init --operator ANY_NAME \
  --escrow-public-key escrow.pub`.
- 1907-1933: `~/kit`, `cp -r /media/usb/tapectl-heir-kit ~/kit`.
- The kit's self-test runs the kit's program as `--home <work>/h init --operator probe
  --no-escrow` with `HOME=<work>` and `TAPECTL_HOME_POINTER=/nonexistent` (393-442).

The `export TAPECTL_HOME="$HOME/tapectl-recovery"` line is asserted by a unit test
(`src/crypto/escrow_kit.rs:4382`).

A printed kit is paper in someone's drawer: the `TAPECTL_HOME` + `init` route on it has to
keep working in every later release (inferred from the kit's stated purpose, module doc
10-22).

A second guard covers 6.1 and 6.2 together: `tests/frozen_spellings.rs` (ADR-0012 item 203,
module doc 1-13) reads every `tapectl ...` command line out of the generated File 1, File 2
and cover sheet and parses each against the real clap tree, so `init --operator ...
--escrow-public-key ...`, `catalog rebuild --from-volume --device ... --key ...` and `restore
unit --unit ... --device ... --to ... --key ...` cannot be renamed. It builds its cover sheet
from a home made with `--home <tmp>/home init` and `TapectlPaths::new(<tmp>/home)`
(`tests/frozen_spellings.rs:108-129`).

### 6.3 Terminal and help text only (free to change, with the docs and man pages)

- `tapectl-op`: `src/startup.rs:390, 426, 465, 507`; `src/setup.rs:347`;
  `src/cli/status.rs:440` (`NEEDS_SERVICE_USER`); help at `src/cli/mod.rs:119, 680, 693,
  705`, `src/cli/key.rs:153-154` (an example with `/srv/archive_meta/heir-kit`).
- `scripts/first-run.sh`: `src/setup.rs:346, 851`; help `src/cli/mod.rs:463`.
  `scripts/install-systemd.sh`: help `src/cli/mod.rs:705`.
- `scripts/lto-profile.sh`: `src/config.rs:1380`, `src/setup.rs:2285`,
  `src/cli/config.rs:946`, and `src/config.rs:2221`, which is inside `LTO_BACKEND_EXAMPLE`
  and so is written into every new `config.toml` as a comment.
- `~/.tapectl`, `/etc/tapectl/home`: the `--home` help (`src/cli/mod.rs:106-119`; it still
  lists "catalogs" among the home's contents, a directory no code makes),
  `src/error.rs:1208`, `src/config.rs:2249-2254`, `src/startup.rs:762`.
- These reach `docs/man/*.1` and `docs/cli/*.md`, which `tests/man_fresh.rs` and
  `tests/cli_md_fresh.rs` hold fresh, and `scripts/check-docs.py` checks the docs against
  the binary (`CLAUDE.md`).

### 6.4 Where the version string enters bytes

- `build_info::PKG_VERSION` = `CARGO_PKG_VERSION` is the only version that reaches tape
  (`src/build_info.rs:13-39`): File 0's `tapectl_version` (`src/volume/write.rs:713`),
  `BuildInputs.tapectl_version` for `MANIFEST.toml` (`src/volume/write.rs:2131`;
  `src/volume/build.rs:175-182, 381`), and `stage_sets.tapectl_version`, which becomes
  MANIFEST's `staged_by_tapectl` and a column of the on-tape `catalog.db`
  (`src/staging/mod.rs:1799-1807`; `src/db/ontape_catalog.rs:139`).
- `build_info::VERSION` (package version plus commit and day, 51-58) goes to `--version`
  (`src/cli/mod.rs:48`), the session log's first line (`src/progress.rs:825`) and the
  catalog's journals (`src/tape/health.rs:489`, `log_pages.rs:696`, `mam_journal.rs:199`,
  `mtget_journal.rs:335`, `st_stats.rs:169`, `src/staging/tar_report.rs:59`). Never tape.
- The golden pins pass literal versions to the generators ("2.0.0" at golden 476 and 501;
  `staged_by_tapectl = "2.5.0"` at 549 and 625), so stamping 2.6.0 moves no golden pin.
  `tests/format_v3.rs:310, 795`, `tests/catalog_rebuild.rs:6907, 7389` and
  `tests/mhvtl_e2e.rs:1454` compare against `env!("CARGO_PKG_VERSION")` and follow the bump.
- The Heir Kit: the file names `tapectl-<version>` and `tapectl-<version>-x86_64-linux-musl`
  and the sheet's version lines (`src/crypto/escrow_kit.rs:168, 175, 336, 755, 761, 770, 846`).
- RESTORE.sh carries the literal `tapectl 2.2.0`, not the build's version (6.1).
- `docs/man/*.1` and `docs/cli/*.md` carry the version and must be regenerated at the bump
  (`tests/man_fresh.rs:14`, `tests/cli_md_fresh.rs:14, 68`; also `tests/help_text.rs:605`,
  `tests/cli_smoke.rs:2480`) (inferred from their use of the version constant).

## 7. Config keys and the unknown-key rule

`Config` (`src/config.rs:72-141`), `#[serde(deny_unknown_fields)]` (73). Top level:

| Table | Line | Struct | Keys |
|---|---|---|---|
| `[tar]` | 79 | `TarConfig` 295 | `binary` (default "tar", 304) |
| `[[backends.lto]]` | 82 | `BackendsConfig` 336, `LtoBackendConfig` 360 | `name`, `device_tape`, `device_sg`, `generation`, `capacity_override`, `fill_ceiling`, `enospc_buffer`, `post_warning_bytes` |
| `[[archive_sets]]` | 90 | `ArchiveSetConfig` 855 | per-set policy |
| `[defaults]` | 93 | `DefaultsConfig` 882 | exclusions, copy policy, `copies_at`, ... |
| `[staging]` | 96 | `StagingConfig` 1053 | `directory` (default 1080-1085), `jobs` |
| `[discovery]` | 99 | `DiscoveryConfig` 1097 | `watch_roots` |
| `[[collections]]` | 103 | `CollectionConfig` 1107 | `name`, `root`, `tenant`, `unit_depth`, `exclude`, `archive_set`, `dotfiles`, `snapshot_command`, `release_command` |
| `[compaction]` | 106 | `CompactionConfig` 1163 | |
| `[logging]` | 109 | `LoggingConfig` 1188 | `level`, `format` (no directory) |
| `[host_check]` | 119, optional | `HostCheckConfig` 197 | |
| `[health]` | 127, optional | `HealthConfig` 146 | |
| `[ops]` | 132, optional | `OpsConfig` 185 | `group` |

`source_file` (140) is `serde(skip)`: the path the file was loaded from, for messages.

The rule: every struct above is `deny_unknown_fields`, and the file is parsed by
`toml::from_str` (`src/config.rs:1586-1587`, comment 1582-1585), so an unknown table or key
anywhere refuses the whole file as "unknown field". Tests: `src/config.rs:3226-3318`
(`assert_refused_as_unknown` 3231; `[packing]`, `[labels]`, `[dar]` and retired keys are
refused). A `[locations]` table is refused the same way (locations are catalog rows).

Loaders: `load` 1506, `from_text` 1517, `load_tolerating_backend_ambiguity` 1561,
`from_text_without_backend_check` 1581-1596; `save` 2190-2198. Two lenient readers
(`policy::lenient_config`, used by `config check`, and the two `peek_*` functions) read a
file the strict loader refuses.

What follows for a `[paths]` table (inferred):

- A 2.5 binary refuses a `config.toml` that has it. That includes the old binary
  `first-run.sh --upgrade` keeps for its catalog backup step, and a Heir Kit's older
  `tapectl-<version>` pointed at the live home.
- The table has to be read before the paths it names are known: the config file's own
  location cannot come from the config file. Today `peek_ops_group` and
  `peek_logging_config` already read `config.toml` before the strict load; a third peek
  would sit beside them.
- The program edits `config.toml` itself: `config set|add|remove`
  (`src/cli/config.rs:160`), `backend add` (`src/cli/backend.rs:242`), `collection add` and
  its sibling (`src/cli/collection.rs:1238, 1307`), setup steps 2, 3, 5 and 6, and `init`
  (`src/setup.rs:269`). Each writes a temp file in the config file's directory and renames
  it (`src/config_edit.rs:2181-2192`). The account that runs tapectl therefore needs write
  permission on the directory that holds `config.toml`, not only on the file: a root-owned
  `/etc/tapectl` at 0755 stops every one of those commands.

## 8. Risks: what assumes `keys/`, `logs/` and the catalog are siblings

1. **Locks follow the catalog, silently** (3.2 A). Nothing breaks if the catalog moves:
   `locks/` appears beside it. What breaks is any design that puts locks elsewhere (say
   `/run/tapectl`) without threading a path into `db::open`, `db_file_of` and the six
   functions in `lock.rs`; two processes computing different lock directories for one
   catalog would not exclude each other. `/run/tapectl` is also already taken, 0700 and
   owned by the operator's account, for the scripts' `tape.lock`
   (`contrib/tmpfiles.d/tapectl.conf`).
2. **`tmp/` has two notions of "home"** (3.2 B). With the catalog in `/var/lib/tapectl` and
   work files in `/var/cache/tapectl`, `stage clean` would sweep `<catalog dir>/tmp` (empty)
   and never the real one, unless `clean.rs:1749` is changed with `home_work_dir`.
3. **The work directory holds plaintext file names.** `catalog_snapshot.db`, the index
   files, the file tables and a rebuild's decrypted envelope are written there
   (`src/volume/write.rs:2086-2125`, `src/cli/catalog.rs:500-512`). The 2026-10-06 ruling
   keeps them on the encrypted home device (`docs/adr/0012-*.md:1124-1135`). `/var/cache`
   on a host whose `/var` is not encrypted breaks it; on home2 `/var` was also 95% full
   (`contrib/hosts/home2.profile:74`).
4. **The mode sweep assumes it owns the home and all its children** (3.2 E). Run against a
   layout where `home` is `/etc/tapectl`, `ensure_dirs_shared` would chmod `/etc/tapectl`
   to 0700 (or 0710) on every command and `close_home_to_group` would strip group and other
   bits from the pointer file beside the config, making it unreadable to the `[ops] group`
   members it exists for. `secure_path` only warns when a chmod fails
   (`src/config.rs:14-24`), so under a root-owned `/etc/tapectl` it would warn on every
   command instead.
5. **`[ops] group` is built on the sibling layout.** The home is 0710 so that a member can
   reach `logs/` (2750) by name and nothing else (`src/config.rs:2757-2764, 2812-2822`);
   `status` is dispatched before the gate for that member and tells a forbidden catalog
   from a missing one by opening `paths.db_file` (`src/cli/status.rs:897-912`); `config
   check` reports both modes (`src/cli/config.rs:1087-1104`); the pointer exists so that a
   member's plain `tapectl status` finds the home (`scripts/install-systemd.sh:29-32`). With
   logs in their own directory the 0710 on the home has no purpose, but `status` still has
   to find the logs without reading a config file the member may not be able to read
   (`peek_ops_group` reads `config.toml`, which `close_home_to_group` closes to the group).
6. **`db backup` saves the catalog, and the keys only on request; never the config.**
   `--include-keys` copies `paths.keys_dir` whole to `<dest>.keys`
   (`src/db/maintenance.rs:29-31, 316, 358-359`). A restore today is "put `tapectl.db`,
   `keys/` and `config.toml` back in one folder"; `db import` says so in its refusal
   ("beside its config.toml and keys/", 673-680). In a split layout the three go to three
   places, and the runbooks in `docs/keys-and-recovery.md` that File 1 names
   (`src/volume/layout.rs:2020`) describe the one-folder shape (inferred: I did not read
   that file).
7. **`db import`** (3.2 D): `paths.home.is_dir()`; the kept and incoming files beside the
   live catalog, so its directory must be writable and on the same filesystem as the
   catalog for the rename; its key findings read `paths.keys_dir` (695) and its locks come
   from the catalog's directory.
8. **`catalog rebuild`** takes its scratch from `home_work_dir` (`src/cli/catalog.rs:510-514`)
   and otherwise only the open connection: it follows the work directory, risk 3.
   **`db fsck`** takes a connection alone (`db_fsck(conn)`, `src/db/maintenance.rs:1552`):
   no path assumption.
9. **The lost-catalog refusal reads two fields as one folder's remains.** `archive_remains`
   (`src/startup.rs:558-569`) lists `paths.keys_dir` and tests `paths.config_file`;
   `refuse_a_lost_catalog` (541-552) refuses `init` and `setup` when key files are there
   and the catalog is not. "A `config.toml` alone passes: a recovery restores it before
   `init`" (539-540), so a config file shipped by a package does not trip it. Its message
   (`not_initialized_message`) describes one folder holding `keys/` and `config.toml`.
10. **`is_initialized` is `db_file.exists()`** (`src/config.rs:2847-2849`), and `init`
    refuses on it alone. A package that creates `/var/lib/tapectl` empty is fine; one that
    ships a `config.toml` meets `existing_config`, which keeps it and refuses one that does
    not load (`src/setup.rs:195-220`). A shipped config with no `[staging] directory` gets
    the `$HOME`-based default of 2.4, since `make_home` sets the key only when it writes the
    file itself (`src/setup.rs:256-269`).
11. **The staging serde default ignores the home** (2.4): `$HOME/.tapectl/staging`, or
    `/root/.tapectl/staging`. Under a system layout with no `~/.tapectl` this default points
    into a directory whose existence then changes home resolution (risk 12).
12. **An existing `~/.tapectl` outranks everything but the two flags and the variable**
    (1.2 rows 4 and 5), and existence alone decides. Anything that creates
    `$HOME/.tapectl` for the account that runs tapectl (a stray `staging` default, an old
    install) takes the account away from the pointer, and would take it away from a system
    layout placed at the same rank. `install-systemd.sh` already refuses a `~/.tapectl`
    beside a named home for this reason (`scripts/install-systemd.sh:52-58`, the refusal at 284).
13. **`/var/lib/tapectl` is today the service account's home directory**, with the archive
    in `/var/lib/tapectl/.tapectl` (4.6). A 2.6.0 that puts the catalog and keys directly in
    `/var/lib/tapectl` shares that directory with the account's dotfiles on an upgraded
    host, and the old home sits inside the new state directory, found first by rule 12
    whenever `HOME=/var/lib/tapectl`.
14. **`--config` alone moves the whole home** to the file's directory and drops its
    basename (1.2 row 3). `tapectl --config /etc/tapectl/config.toml status` today means
    "the home is `/etc/tapectl`": catalog `/etc/tapectl/tapectl.db`, keys
    `/etc/tapectl/keys`. Many tests rely on this form (`src/cli/mod.rs:99-102`: "That is how
    every test harness gets an isolated home").
15. **Root.** Root is refused when a pointer file exists (1.3), and as root the pointer is
    never read. A system mode of `setup` must run as root to make `/etc`, `/var/lib`,
    `/var/log` directories, while today's `setup` refuses root outright
    (`src/setup.rs:332-339`) and refuses a pointer-chosen home (343-352); and `init` under
    a system account or root needs `--operator` (`src/tenant/mod.rs:322-340`).
16. **Setup's unit files identify a home by one variable** (`Environment=TAPECTL_HOME=`,
    `src/setup.rs:935-960`) and compare it with `$HOME/.tapectl` (1968-1969). The shipped
    system units set `HOME=` and `ReadWritePaths=<home>` (4.6); a split layout needs every
    written directory in `ReadWritePaths` (catalog, logs, work, and the config directory
    for the edits of section 7).
17. **`tapectl-op` scans for global options that take a value** and knows only `--config`
    and `--home` (`contrib/systemd/tapectl-op.in:29-41`): "If the CLI ever grows another
    global option that takes a value, add it beside --config". A new global path flag
    without that change runs a tape command at normal priority.
18. **Messages and help spell the children** (3.2 G): `keys/`, `<home>/logs/`,
    `~/.tapectl/config.toml`. They stay true for a single-folder home and become wrong for
    a system layout unless they print the field.
19. **Session logs are optional by design**: a log that cannot be created is a warning and
    the command continues (`src/progress.rs:788-797`). A wrong owner or mode on
    `/var/log/tapectl` would therefore lose the logs without failing anything, and `status`
    would show no sessions.
20. **The escrow kit's self-test and the paper kit** use `--home DIR` and `TAPECTL_HOME`
    with `init` (6.2): the single-folder path is not only a test convenience, it is the
    documented recovery route on paper and on tape.

## 9. Not determined, and what is inferred

- No comment or ruling says setup is "not fenced by `--home`" (4.6).
- I did not read `docs/keys-and-recovery.md`, `docs/install.md` or `docs/configuration.md`
  beyond single grep hits, nor the body of `scripts/first-run.sh` past its header, its
  variable block and the lines cited; the table in 4.6 rests on the script's own step list
  and on `install-systemd.sh`'s header.
- `TMPDIR` governing `NamedTempFile::new()` and `std::env::temp_dir()` is the libraries'
  behaviour, not read here.
- The 32 uses of the `home` field and the per-field hit counts come from a regex scan of
  prod code; a use spelled through another binding name could be missed.
- Whether any document outside this tree (home2's runbooks, printed kits) spells paths was
  out of scope.
