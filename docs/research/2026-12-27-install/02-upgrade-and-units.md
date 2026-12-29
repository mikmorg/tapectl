# 02 — The upgrade path and the installed service pieces (inventory for 2.6.0 packaging)

Read-only research. Source tree: `/home/mikmorg/git/tapectl/.claude/worktrees/r65`, HEAD `e8a6d140`
(`v2.5.0-2-ge8a6d140`, Cargo version 2.5.0). Nothing was built, run or edited.

Abbreviations used in citations (all paths relative to the worktree root):

| short | file |
|---|---|
| FR | `scripts/first-run.sh` |
| IS | `scripts/install-systemd.sh` |
| IV | `scripts/lib/install-values.sh` |
| TL | `scripts/lib/tape-lock.sh` |
| UM | `scripts/upgrade-mhvtl.sh` |
| OP | `contrib/systemd/tapectl-op.in` |
| CK | `scripts/check-tapectl-op.sh` |
| SA / SB / SD | `contrib/systemd/tapectl-scheduled-{audit,backup,drive-poll}.sh` |
| DOC | `docs/install.md` |
| QS | `docs/quick-start.md` |
| PREP | `contrib/hosts/home2-prep.sh` |

Anything not read directly in the tree is marked **(inferred)**.

Scope note: the fresh-install steps (`hdr 1..14`) are a colleague's. They appear here only where the
upgrade runs three of them again as child processes (14, 12, 9) and behaves differently because it is an
upgrade.

---

## 0. The short version

- The upgrade is `scripts/first-run.sh --upgrade`, thirteen steps, run by the **operator** from a git
  checkout that sits **exactly on an annotated `vX.Y.Z` tag**. It builds the release binary itself.
  Root work is `sudo`; every tapectl command is `sudo -u <svc> -H`.
- Its two load-bearing records are a **catalog backup made by the OLD binary** and a **copy of the OLD
  binary**; steps 4 and 5 refuse to run without both (`need_rollback`, FR:1214-1222).
- Only one step touches a tape (step 9, the rehearsal on a cartridge the catalog has never seen). It is
  interactive by design (a typed serial).
- `install-systemd.sh` creates **no user, no group and no sudoers file**. It renders six units, three
  wrapper scripts, `tapectl-op`, the home pointer, bash completion and man pages, and the backup
  directory.
- `/run/tapectl` (tmpfiles) is the **operator's** 0700 directory for the harness scripts' tape lock. The
  binary, the units and the service user never use it.
- A second, shorter upgrade procedure already exists for hosts installed by the present (user-mode)
  `tapectl setup`: QS:355-424. `first-run.sh --upgrade` refuses such a host (QS:359-360).

---

## 1. The upgrade flow, step by step (`uhdr 1` .. `uhdr 13`)

### 1.0 Before step 1: what runs for every invocation, `--upgrade` included

| what | cite |
|---|---|
| Every run's first log line: arguments, profile, `git describe --always --dirty`, appended to `${XDG_STATE_HOME:-$HOME/.local/state}/tapectl/first-run.log` | FR:146-156, FR:467 |
| A profile that sets an unknown variable is refused by name, exit 2 | FR:157-183 |
| Step range check: under `--upgrade`, `--from`/`--to` take 1..13 ("under --upgrade, --$_flag takes an upgrade step from 1 to 13"), exit 2 | FR:353-371 |
| **Recorded profile**: a host installed with a profile refuses a run that names none ("this host was installed with the profile … and this run names none"), exit 2 | FR:381-392 |
| `INSTALL_BIN="${TAPECTL_INSTALL_BIN:-/usr/local/bin/tapectl}"` (test seam) | FR:404-408 |
| **`install_values_check`** on every value step 14 will hand `install-systemd.sh` (service user, homes, backup dir, binary path, nice/ionice), "before `--upgrade` swaps the binary"; refusal exits 2 | FR:443-461, IV:1-30 |
| **Escrow secret never confirmed as written down**: asked again before anything else, `--upgrade` too ("--upgrade never runs step 7, whatever number it starts at"). Under `--auto` it dies | FR:1126-1131, FR:1160-1170 |
| `FWD_ARGS`: the arguments passed on to the three child steps: everything except `--upgrade`, `--skip-build`, `--skip-tests`, and `--profile X`, `--from N`, `--to N`, `--tapectl P`, `--kit-out D` | FR:199-212 |

Seams and helpers the upgrade steps call (all defined above line 1240):

| helper | what it is | cite |
|---|---|---|
| `as_svc` | "THE privilege seam": `sudo -u "$SVC_USER" -H "$@"` (or plain under `--no-service-user`) | FR:421-424 |
| `svc_test` | `test` as the service user through bash's builtin, never `/usr/bin/test` (uutils ignores groups and ACLs, #617) | FR:425-430 |
| `tc` | `as_svc "$TAPECTL" [--home "$EFFECTIVE_HOME"] "$@"`; `--home` is passed only when `--home` or `TAPECTL_HOME_DIR` is in play | FR:575 |
| `compute_home` | `EFFECTIVE_HOME="${HOME_DIR:-${TAPECTL_HOME_DIR:-${h:-/var/lib/$SVC_USER}/.tapectl}}"` | FR:433 |
| `confirm` | y/N from `/dev/tty`; **`--auto` answers yes** | FR:511-517 |
| `confirm_destructive` | the user must type a word; under `--auto` it counts only when the word came from a command-line flag | FR:518-529 |
| `tty_read` | `read -e -r -p … </dev/tty` | FR:497-503 |
| `run` | echo, log, execute, tee to the log | FR:530-535 |
| `ustate` / `ustate_set` | the upgrade's record, `KEY=VALUE` lines appended, last wins | FR:1189-1191 |
| `db_facts FILE [version]` | `PRAGMA user_version` and `PRAGMA integrity_check`, read-only, by **python3's sqlite3** as the service user. "Never by tapectl: its first open of a catalog applies the migrations." | FR:1192-1206 |
| `installed_is_new` / `need_new` | the installed binary's `--version` starts with `tapectl $NEW_VER ($TAG, ` | FR:1207-1209 |
| `need_rollback` | step 2's backup recorded and readable by the service user; `$KEEP` exists and its `--version` is `$OLD_VER` | FR:1210-1222 |
| `upgrade_child N` | re-runs this script as `--tapectl "$INSTALL_BIN" --skip-build --skip-tests --from N --to N` with `FIRST_RUN_UPGRADE_CHILD=1`; a non-zero exit stops the upgrade | FR:1223-1237 |
| `look` | a tapectl command whose exit status is shown, never acted on | FR:1238-1239 |
| `build_release` | `flock -w 1200 -E 99 "$BUILD_LOCK" cargo build --release --locked`, after `toolchain_check` | FR:1048-1063 |
| `vercmp_ge` | `sort -V` comparison | FR:1026 |
| `install_tape_lock_dir` | renders and installs the tmpfiles.d file, see section 5 | FR:650-686 |
| `drive_poll_pause` / `drive_poll_resume` | stop `tapectl-drive-poll.timer` for the rehearsal, restart on any exit (EXIT trap) | FR:687-726 |
| `known_cartridge` | fail-closed lookup of a serial in the production catalog | FR:1064-1093 |
| `kit_dir_check`, `kit_prepare`, `kit_finish`, `kit_failed` | Heir Kit directory hand-over to the service user and back (root `chown -R`) | FR:783-827 |

The upgrade's record file: `U_STATE="$(dirname "$LOG")/upgrade-$NEW_VER"`, i.e.
`${XDG_STATE_HOME:-~/.local/state}/tapectl/upgrade-<new>` in the **operator's** home (FR:1286). Keys
written: `old`, `started`, `unit_backup_dir` (FR:1296-1299), `backup`, `schema_before` (FR:1403-1404),
`finished` (FR:1698). "What a step has done is recorded … and checked when the upgrade runs again, never
done twice: a run that stopped is resumed by running --upgrade again." (FR:1177-1179)

### 1.1 Step 1 — Preflight (always runs, whatever `--from` says)

Purpose (FR:1244): "An upgrade replaces the binary and keeps the home, the keys, the catalog and the
tapes; the new binary's first open moves the catalog forward, and there is no downgrade past a migration.
So before anything changes: nothing of tapectl may be running, the checkout must be exactly a release tag,
and the release must be newer than what is installed."

Actions in order (all as the **operator** unless noted; nothing is changed except the state file):

1. `pgrep -a -x -u "$U_RUN_USER" tapectl`: a tapectl process of the service user (or of `$USER` under
   `--no-service-user`) refuses: "a tapectl command is running as …" (FR:1246-1251).
2. `systemctl is-active` on `tapectl-audit.service`, `tapectl-backup.service`,
   `tapectl-drive-poll.service`; `active | activating | deactivating | reloading` refuses (FR:1252-1257).
   Note: it checks, it does **not stop or mask the timers** (see 1.15).
3. `[ -x "$INSTALL_BIN" ]` else "nothing is installed at $INSTALL_BIN, so there is nothing to upgrade"
   (FR:1258). `"$INSTALL_BIN" --version` must parse as `tapectl <ver>` (FR:1259-1261).
4. **Refusal, item 337**: installed `>= 2.0.0` and `< 2.2.0` dies before the checkout is looked at:
   "there is no upgrade from 2.0 or 2.1 to 2.2.0 or later (ADR-0012 item 337): its home holds X25519
   tenant, operator and escrow keys, and tapectl 2.2.0 writes only to post-quantum (mlkem768x25519) keys,
   reads such a home and never writes from it, and no command replaces an escrow identity. The way is a
   fresh start … Nothing was changed" (FR:1262-1270).
5. The checkout: `git describe --exact-match HEAD` must give a tag (FR:1271-1272), of the form
   `^v[0-9]+\.[0-9]+\.[0-9]+$` (FR:1273), an **annotated** tag (`git cat-file -t` = `tag`, FR:1274), with
   no change to a tracked file (`git status --porcelain --untracked-files=no`, FR:1275-1280).
   `Cargo.toml`'s version must equal the tag (FR:1281-1283). `docs/releases/<new>.md` must exist
   ("…has no release notes …, and step 7 stops at them", FR:1284-1285).
6. Reads the installed backup unit's directory:
   `UNIT_FILE="${TAPECTL_UNIT_DIR:-/etc/systemd/system}/tapectl-backup.service"`, then
   `sed -n '/^Environment=TAPECTL_BACKUP_DIR=/{s///p;q;}'` (FR:1288-1290).
7. First run of this upgrade (`old` not recorded): refuses the same version ("already $NEW_VER … there is
   nothing to upgrade", FR:1292), refuses installed `< 2.0.0` ("there is no upgrade from a release before
   2.0.0 (ADR-0012 item 258(c))", FR:1293), refuses a downgrade ("there is no downgrade past a
   migration", FR:1294). Records `old`, `started`, `unit_backup_dir` (FR:1295-1299).
   A resumed run accepts the installed version being either old or new, anything else is "stop and look"
   (FR:1300-1305).
8. `--skip-build` requires an executable `--tapectl PATH` as the binary to install (FR:1306-1313). "A
   profile's TAPECTL alone is not a build to install."
9. From here `TAPECTL="$INSTALL_BIN"`: "every tapectl command is the installed one: the old binary until
   step 4 replaces it, then the new" (FR:1314-1316).
10. The catalog `$EFFECTIVE_HOME/tapectl.db` must be readable by the service user (FR:1317-1318).
11. The backup directory: `U_BDIR="${BACKUP_DIR:-$UNIT_BDIR}"`; neither given refuses: "no backup
    directory: neither --backup-dir nor the profile names one, and no installed tapectl-backup.service
    does" (FR:1319-1321; #502 "never the default unasked").
12. `KEEP="$(dirname "$INSTALL_BIN")/tapectl-$OLD_VER"` (FR:1322). `MIG_TOP` = the highest migration
    number under `src/db/migrations` **in the checkout** (FR:1323-1324).
13. `U_OP`: `tapectl-op` when `/usr/local/bin/tapectl-op` is executable and no `--home`, else the
    `sudo -u … -H <bin> [--home …]` spelling (FR:1325).
14. **Interrupted write session** (only while the OLD binary is still installed; run as the **service
    user** with the old binary): `tc --json status`, parsed by python3. `interrupted` a non-empty list
    refuses: "a write session is interrupted on …: finish it first with the installed $OLD_VER,
    `… volume resume <label>` (or end it with `… volume abort <label>`) … An upgrade now would migrate a
    catalog that holds the open session, and the tape would be finished by another build". It **fails
    closed**: exit code 75 ("the catalog is busy … most likely the daily backup timer"), no list, or no
    JSON all refuse (FR:1326-1360).

### 1.2 Step 2 — Back up the catalog with the OLD binary

- Who: the **service user** runs `tapectl db backup` with the old binary (`run tc db backup "$U_BACKUP"`,
  FR:1400); python3 (as the service user) checks the copy (FR:1401-1402).
- Where: `$U_BDIR/tapectl-pre-$NEW_VER.db`; if that name exists,
  `tapectl-pre-$NEW_VER-<UTC %Y%m%dT%H%M%SZ>.db` (FR:1395-1399).
- Checks: the service user can write `$U_BDIR` (FR:1394); the copy passes `PRAGMA integrity_check`
  ("do not go on" otherwise, FR:1402). Records `backup=` and `schema_before=` (FR:1403-1404).
- Refused: the installed binary is no longer the old one and no backup is recorded: "the catalog may have
  moved on already. Do not go on without a backup: stop and look" (FR:1393).
- Reuse rule (#543): a backup recorded by an earlier run is reused with its age stated; **while the old
  binary is still installed** a backup older than `TAPECTL_UPGRADE_BACKUP_MAX_AGE` seconds (default 3600)
  is not reused and a new one is taken (FR:1370-1386). Once the new binary is installed the recorded
  backup is the only possible one, so it is reused whatever its age, with "a rollback to it loses whatever
  the catalog recorded in those …" (FR:1387-1391). A non-numeric max age is refused (FR:1375).

Why the old binary: every tapectl command opens the catalog and the first open by a new binary applies
its migrations (FR:1192-1194); the old binary cannot open a migrated catalog
(`src/db/mod.rs:71-93`: "it is a catalog of schema version N, newer than this tapectl's M: a newer tapectl
wrote it, and this one cannot open it").

### 1.3 Step 3 — Keep the old binary

- Who: **root**: `sudo cp -p "$INSTALL_BIN" "$KEEP"` (FR:1418). Destination
  `/usr/local/bin/tapectl-<old>` (FR:1322; DOC:1029).
- Already there: its `--version` must be `$OLD_VER`, else "stop and look" (FR:1412-1415).
- Refused: installed is already new and no kept copy exists: "a rollback would have no binary. Stop and
  look" (FR:1417).

### 1.4 Step 4 — Build and install the tag

- Gate: `need_rollback` first (FR:1426).
- Build (**operator**, their own rustup toolchain): `confirm "Build the release binary from $TAG now
  (cargo build --release --locked)?"`, then `build_release` under the build lock (FR:1432-1437). "It is a
  new artifact whatever an earlier build proved, which is why step 9 rehearses it on a test cartridge."
  With `--skip-build`, the `--tapectl PATH` binary is installed instead (FR:1429-1430).
- Identity check: the candidate's `--version` must match `tapectl $NEW_VER ($TAG, …`: "only a build of the
  tag is installed" (FR:1439-1443). The version string comes from `git describe --tags --always --dirty`
  at build time (`build.rs:10-13`, `src/build_info.rs:53-54,86-87`); a build outside git says `unknown`.
- Install (**root**): `confirm "Install it to $INSTALL_BIN (sudo)?"`, then
  `sudo install -m 0755 "$NEW_BIN" "$INSTALL_BIN"`, then `need_new` (FR:1444-1447).

### 1.5 Step 5 — The new binary's first open: the migrations

- Gates: `need_new`, `need_rollback` (FR:1454-1455).
- Who: the **service user**: `run tc config check` (FR:1458). A refusal: "A key a release renamed or
  removed is named there; the release notes say what to do (…, "Upgrading"). Fix it, then run --upgrade
  again".
- Schema read before and after by python3, read-only (FR:1456-1459); the result must equal the checkout's
  `MIG_TOP` ("the catalog is at schema $_after, but $TAG's migrations end at $MIG_TOP", FR:1461). No change
  is a note, not an error (FR:1462).

### 1.6 Step 6 — Step 14 again: the units, the wrapper and the timers

- Gate: `need_new` (FR:1468).
- First `install_tape_lock_dir` (operator confirms, **root** installs `/etc/tmpfiles.d/tapectl.conf` and
  runs `systemd-tmpfiles --create`), because the tape lock moved from `/tmp/tapectl-tape.lock` to
  `/run/tapectl/tape.lock` (#603) and step 9's rehearsal takes it (FR:1469-1475).
- Then `upgrade_child 14` (FR:1476). Step 14 builds
  `INSTALL_ARGS=(--tapectl "$TAPECTL" --tape-nice … --tape-ionice …)`, plus `--tapectl-home` when the
  installed home is not `~/.tapectl`, plus `--backup-dir` **only when a profile or flag chose one**, plus
  `--user` (FR:3247-3254). It passes no `--keep` and no `--home`.
- Under `--home` (a throwaway home) it only runs `install-systemd.sh --dry-run` (FR:3256-3260).
- Otherwise `confirm "Install the audit and backup timers and /usr/local/bin/tapectl-op now (sudo)?"`
  then `bash scripts/install-systemd.sh "${INSTALL_ARGS[@]}"` (FR:3261-3264).
- Upgrade-only strictness: a failed installer or a declined prompt is a `die` under
  `FIRST_RUN_UPGRADE_CHILD` ("so --upgrade's step 6 installed nothing"), where a first install only notes
  it (FR:3266, FR:3270).

### 1.7 Step 7 — The release's own steps

- Prints the `## Upgrading` section of `docs/releases/<v>.md` for every `v` with `old < v <= new`, in
  version order; a file with no such section gets "(no "Upgrading" section: read the notes whole)"
  (FR:1485-1496). No notes in range is fatal (FR:1497).
- Then waits: "Press Enter once they are done (or type q to stop here; --upgrade --from 8 goes on
  later)". Under `--auto`: "--auto does not stop here: the steps above are yours to do" (FR:1498-1504).
- Design statement: "What only one release needs (a config key, a tool, a skip rule) stays in its notes;
  step 7 stops at them." (FR:1179-1180; DOC:1045-1047)

### 1.8 Step 8 — Look

`look status`, `look audit`, `look report failed-stages`, as the **service user** with the new binary; exit
codes are printed, never acted on (FR:1508-1517). "audit is advisory (exit 1 warnings, 2 violations): a
check a release added may report something that was always true".

### 1.9 Step 9 — Step 12 again: rehearse the installed binary on a test cartridge

- Gate: `need_new`. The marker is
  `$(dirname "$LOG")/rehearsal-ok-$(sha256sum "$INSTALL_BIN" | cut -c1-16)` (FR:1523), i.e. per binary, in
  the **operator's** state directory. If present, the step is done (FR:1524-1525).
- Else `upgrade_child 12`, then: no marker is fatal: "The upgrade is not done without one: load a test
  cartridge and run --upgrade again" (FR:1527-1529).
- What child step 12 does (FR:2566-2615):
  - Runs **as the operator**, not the service user, "with throwaway homes under the work directory"
    (FR:2571). It needs the operator's login to open `/dev/nstN` and `/dev/sgN`; if it cannot, it offers
    `sudo usermod -aG <device group> $USER` and wraps the run in `sg <group> -c` (FR:2578-2584).
  - Skipped (so the upgrade then dies at FR:1528) when the `age` CLI is missing (FR:2574) or under
    `--auto` with no `--barcode` ("erasing a cartridge is never a default", FR:2575).
  - `drive_poll_pause`: refuses while `tapectl-drive-poll.service` runs; stops
    `tapectl-drive-poll.timer` with sudo after a confirm; sets an EXIT trap that starts it again
    (FR:699-726). Reason (item 190): "A poll during the rehearsal records the test cartridge in the
    PRODUCTION catalog" (FR:687-692).
  - `mam_preview` reads the chip (`sg_read_attr`) before the serial is asked for, and refuses an empty
    drive (FR:737-774).
  - The serial is asked, then **typed again as the destructive word**
    (`confirm_destructive "ERASE $TEST_BARCODE and run the rehearsal" "$TEST_BARCODE"
    "$BARCODE_FROM_FLAG"`, FR:2587-2589).
  - **Refusal, item 192**: `known_cartridge` looks the serial up in the production catalog (barcode, chip
    serial, claimed serial; FR:1070-1093). Unreadable catalog refuses ("nothing proves … is not one of
    them"), a known cartridge refuses: "the rehearsal erases the cartridge it is given, so it never takes
    one the catalog has recorded. Nothing was erased." (FR:2590-2601)
  - The run: `TAPECTL_LIFECYCLE_OUT='$WORK_DIR/tapectl-lifecycle' TAPECTL_BIN='$TAPECTL' bash
    scripts/lifecycle-suite.sh --scenario first-year --device '$DEVICE' --erase short --single-cartridge
    --i-will-lose-the-cartridge '$TEST_BARCODE'` (FR:2605). "It runs the INSTALLED binary (TAPECTL_BIN),
    not a build of its own" (FR:2569). Red is fatal: "rehearsal RED — do not write real data until this is
    understood" (FR:2606).
  - On green the marker is written: `<UTC> <serial> <version line>` (FR:2608-2609).
  - `drive_poll_resume` at the step's end "whatever happened in it" (FR:2613-2614).

### 1.10 Step 10 — Step 9 again: the Heir Kit

- Gate: `need_new`. `KIT_OUT="${KIT_OUT:-$HOME/heir-kit}"`, then `upgrade_child 9 --kit-out "$KIT_OUT"`
  (FR:1536-1540).
- Child step 9 under the upgrade regenerates **without asking** a kit that has no
  `tapectl-<installed version>` file ("it was made by an older release", FR:2304-2313). The write:
  `kit_dir_check`, `kit_prepare` (root `chown -R` to the service user, `setfacl u:<svc>:x` on ancestors),
  `tc key escrow-kit "$KIT_OUT"` as the **service user**, `kit_finish` (root `chown -R` back to the
  operator) (FR:2314-2322, FR:785-795).
- Then the upgrade checks: `$KIT_OUT/tapectl-$NEW_VER` exists (FR:1541-1542), its sha256 equals the
  installed binary's (FR:1543-1544), and `COVER.txt` names that sha256 (FR:1545).
- Left to the operator: "print $KIT_OUT/COVER.txt, put the new catalog.db.age, RESTORE.sh and
  tapectl-$NEW_VER on the media in each envelope, and destroy the sheets they replace." (FR:1547;
  DOC:1047-1051: "an older kit's tapectl may refuse the tapes the new one writes")

### 1.11 Step 11 — A catalog backup made by the new binary

- Skipped for a `--home` (FR:1556-1557) and when `tapectl-backup.service` is not installed
  (FR:1558-1559).
- Else `confirm`, then **root**: `sudo systemctl start tapectl-backup.service` (FR:1560-1562).
- It then says which of three things happened, because the unit has `SuccessExitStatus=75`
  (FR:1563-1574): a new `tapectl-*.db` newer than the start appeared in `$U_BDIR` ("wrote a copy"), or
  `ExecMainStatus` is 75 ("catalog busy … wrote NO copy"), or nothing appeared.

### 1.12 Step 12 — Tidy

- Lists five groups with sizes; a group is removed only on the typed word **`remove`**
  (`confirm_destructive "Remove these $# ($title)" remove`, FR:1618); under `--auto` "lists only: nothing
  removed" (FR:1617).
- Never listed (FR:1584, `tidy_kept` FR:1586-1601): the home, the kit directory, the backup directory, the
  checkout, and anything that is or contains the installed binary, the kept binary `$KEEP`, or `$HOME`.

| group | what | removed by | cite |
|---|---|---|---|
| candidate build directories | `$HOME/tapectl-<X.Y.Z>-<7..40 hex>` with version <= new | operator | FR:1629-1637 |
| rehearsal homes | `$WORK_DIR/tapectl-lifecycle/run-*`, all but the newest | operator | FR:1638-1644 |
| other Heir Kit directories | `$HOME/*/COVER.txt` whose directory also holds `catalog.db.age` or `escrow-kit.html` | operator | FR:1645-1654 |
| stale catalog copies | `tapectl-*.db` in the backup directory the unit named before this upgrade, or in `/var/backups/tapectl`, when that is not the directory in use | service user | FR:1655-1666 |
| old rollback binaries | `tapectl-<X.Y.Z>` beside the installed binary, all but the highest version | root | FR:1667-1675 |

### 1.13 Step 13 — The rollback (always printed; no `uskip`)

Text (FR:1683): "with the timers stopped, import the backup step 2 took with $OLD_VER while $NEW_VER is
still installed, then put the kept binary back and check the catalog with it. In that order: every tapectl
command opens the catalog first, and $OLD_VER cannot open one $NEW_VER has migrated, so $OLD_VER's own
import would be refused. Whatever the catalog recorded after that backup is lost, and $OLD_VER may refuse a
tape $NEW_VER wrote in between. The binary alone is not the whole rollback: step 6 installed $NEW_VER's
wrappers (the daily backup's among them), and a wrapper may call a spelling $OLD_VER does not have, so
$OLD_VER's own step 14 puts its wrappers back before the timers start again."

Printed commands, in order (FR:1685-1697):

```
sudo systemctl stop tapectl-audit.timer tapectl-backup.timer tapectl-drive-poll.timer     # not for a --home
<U_OP> db import <the backup from step 2>
sudo cp -p <KEEP> <INSTALL_BIN>
<U_OP> db fsck
git -C <REPO> checkout v<OLD>
bash <REPO>/scripts/first-run.sh <--profile …> <FWD_ARGS> --tapectl <INSTALL_BIN> --skip-build --skip-tests --from 14 --to 14
sudo systemctl start tapectl-audit.timer tapectl-backup.timer tapectl-drive-poll.timer    # not for a --home
```

Then `ustate_set finished …` and "upgraded to $TAG" (FR:1698-1699).

The docs add (DOC:1053-1069): `db import` of the new binary "runs whatever state the catalog is in"; if a
tape was written, or a volume retired, erased or quarantined in between, §8a's "An older backup forgets"
applies first; "After a rollback to `<old>` with `<new>`'s wrapper in place every nightly backup fails, in
the journal only."

### 1.14 Who runs what, in one table

| step | operator (the invoking account) | root (via `sudo`) | service user (via `sudo -u … -H`) | touches a tape |
|---|---|---|---|---|
| 1 | pgrep, systemctl is-active, git, version checks, state file | — | `tapectl --json status` (old binary), read test of the catalog | no |
| 2 | — | — | `tapectl db backup` (old binary), python3 integrity check | no |
| 3 | — | `cp -p` old binary to `tapectl-<old>` | — | no |
| 4 | `cargo build --release --locked` | `install -m 0755` | — | no |
| 5 | — | — | `tapectl config check` (new binary; migrations), python3 schema read | no |
| 6 | renders tmpfiles and units | installs `/etc/tmpfiles.d/tapectl.conf`, `systemd-tmpfiles --create`, everything in section 2 | — | no |
| 7 | reads release notes, presses Enter | — | — | no |
| 8 | — | — | `status`, `audit`, `report failed-stages` | no |
| 9 | **the lifecycle suite, with the installed binary**; types the serial | stop/start `tapectl-drive-poll.timer`; maybe `usermod -aG` | `cartridge list/info --json` (the known-cartridge check) | **yes: erases and writes the test cartridge** |
| 10 | owns the kit directory | `chown -R` both ways, `setfacl` | `tapectl key escrow-kit` | no |
| 11 | — | `systemctl start tapectl-backup.service` | the unit runs as it | no |
| 12 | removes own leftovers on `remove` | removes old rollback binaries | removes stale catalog copies | no |
| 13 | reads the printed rollback | — | — | no |

### 1.15 Things the upgrade does not do (by absence in FR:1172-1701)

- It **never stops the timers** for the upgrade itself. Step 1 only refuses if a unit is running at that
  moment (FR:1252-1257). The only stop is `tapectl-drive-poll.timer` during the rehearsal (FR:709). So
  between step 4 (new binary) and step 6 (new wrappers) a timer can fire the **old wrapper with the new
  binary**, and between steps 4 and 5 a timer's open can apply the migrations before `config check` does
  **(inferred from absence; the only `systemctl` calls in the upgrade are FR:1254, 1558, 1562, 1567 and
  the printed ones at 1686/1697)**. The user-mode procedure does stop them first (QS:376-380), and so
  does the printed rollback.
- The preflight's process check sees only processes of the service user (FR:1246-1247), not a tapectl
  the operator runs as themselves (the lifecycle suite does).
- It does not touch config.toml, keys, the home pointer, the service user, groups, ACLs, or sudoers.

### 1.16 The harness, `scripts/upgrade-mhvtl.sh`

What it proves (UM:1-57), 30 named checks:

| phase | checks | cite |
|---|---|---|
| P: the previous tag's own `first-run.sh --from 5 --to 11` installs into a throwaway home; the old binary writes sealed volume `UPG-1` on cartridge P | `install_previous`, `production_tape`, `production_cartridge_known` | UM:387-418 |
| A: step 2's records, each in its own state dir | `a_step_2_backs_up_with_the_old_binary`, `a_backup_reused_states_its_age`, `a_backup_past_max_age_is_taken_again`, `a_max_age_not_a_number_refused`, `a_step_4_refuses_without_step_3`, `a_step_4_refuses_without_step_2`, `a_step_5_refuses_without_step_2` (new binary installed by hand, catalog stays unmigrated), `a_cleared_for_u1` | UM:423-513 |
| U1: `--upgrade --barcode <P's serial>`: steps 1-8 run, step 9 refuses P by name | `u1_rehearsal_refuses_the_production_cartridge`, `u1_catalog_backed_up_by_the_old_binary` (log order: backup line before the install line), `u1_old_binary_kept_new_installed`, `u1_migrations_applied`, `u1_steps_6_to_8_ran`, `u1_tape_lock_directory_installed`, `u1_production_cartridge_untouched_timer_restarted` | UM:515-586 |
| U2: cartridge T loaded, `--upgrade --barcode <T> --to 11` resumes | `load_test_cartridge`, `u2_upgrade_resumes` (backup taken exactly once across both runs), `u2_rehearsal_green_timer_stopped_and_restarted`, `u2_kit_regenerated_with_the_new_binary` | UM:588-644 |
| S: step 11 against three stand-in backup units | `s_step_11_names_the_copy_written`, `s_step_11_says_exit_75_wrote_nothing`, `s_step_11_says_no_copy_appeared` | UM:646-714 |
| U3: `--upgrade --from 12` with planted leftovers; then the rollback **run as printed** | `u3_tidy_lists_and_keeps`, `rollback_as_printed_restores_the_old_install` (import line printed before the `cp`; old binary reads the restored catalog; `UPG-1` still sealed) | UM:716-761 |
| R: refusals | `r_same_version_refused`, `r_untagged_checkout_refused`, `r_step_out_of_range_refused` (exit 2) | UM:763-789 |

What it stands in for (so a package's tests must supply the real thing):

| stand-in | cite |
|---|---|
| Two throwaway **clones** (never worktrees); a candidate not newer than the previous tag is stamped X.Y.(Z+1) with a stub release note and tagged in its clone only | UM:10-16, UM:186-235 |
| **Debug** builds of both, installed through `--skip-build --tapectl` (no release build is ever tested) | UM:237-251, UM:354 |
| The installed binary path: `TAPECTL_INSTALL_BIN="$RUN/install/tapectl"` | UM:258 |
| `XDG_STATE_HOME`, `TAPECTL_HOME_POINTER`, `TAPECTL_UNIT_DIR`, `TAPECTL_TMPFILES_DIR` all aimed into the run directory | UM:256-264 |
| A stand-in "previously installed" `tapectl-backup.service` under `TAPECTL_UNIT_DIR` that only names `old-backups` | UM:267-274 |
| A transient `tapectl-drive-poll.timer` + `.service` (`ExecStart=/bin/true`, calendar 2099) in `/run/systemd/system` | UM:277-307 |
| For phase S, a stand-in `tapectl-backup.service` + never-firing timer in `/run/systemd/system` (the timer is there because "systemd unloads an inactive unit nothing references, and its ExecMainStatus … goes with it") | UM:654-681 |
| The throwaway home is a `--home`, so **step 14 only plans** (`--dry-run`): neither release's wrappers or units are ever installed | UM:65-69, FR:3256-3260 |

It refuses to run on a host that has real tapectl units in `/etc/systemd/system` (UM:160-162), on a
non-mhvtl drive (UM:142-153), and while the newest earlier tag is below v2.0.0 (UM:119-140).

Not covered, on purpose (UM:65-70): tidy's removal (needs a typed word), the host's real
`tapectl-backup.service`, a rollback that puts the previous release's wrappers back (#543 3b), a real
release build; with no migration between the two versions "the schema check proves N -> N".

Ungated companion: `tests/first_run_upgrade_records.rs` reads the script's **text** (e.g. that steps 4 and
5 contain `need_rollback`), lines 1-40.

---

## 2. `scripts/install-systemd.sh`

Header promise (IS:2-5): "Idempotent: run it again after changing an option and only what differs is
rewritten; run it with nothing changed and it reports every file unchanged."

What it never does (IS:81-84): "create the service user (scripts/first-run.sh step 5), install the tapectl
binary (step 3), touch a tape or a device node, or — under --uninstall — remove the service user, its home,
the binary, the backups or the home pointer."

### 2.1 Arguments

| flag | default | effect | cite |
|---|---|---|---|
| `--user NAME` | `tapectl` | `User=` in the units, `@SVC_USER@` in the wrapper; **must already exist** (refused otherwise, except in a dry run) | IS:90, 156, 259-266 |
| `--home DIR` | the account's home from `getent passwd` (dry-run fallback `/var/lib/<user>`) | `Environment=HOME=` | IS:91, 157, 261-267 |
| `--tapectl-home DIR` | empty = `<home>/.tapectl` | a tapectl home elsewhere: `Environment=TAPECTL_HOME=` in the services, `@TAPECTL_HOME@` in the wrapper, the pointer's content; refused while `<home>/.tapectl` exists beside it | IS:92, 158, 268, 278-287 |
| `--backup-dir DIR` | `/var/backups/tapectl` | `TAPECTL_BACKUP_DIR=`, second `ReadWritePaths=` entry; sets `BACKUP_DIR_GIVEN=1` | IS:93-94, 159 |
| `--keep N` | 14 | `TAPECTL_BACKUP_KEEP=`; must be an integer >= 1 | IS:95, 160, 246 |
| `--tapectl PATH` | `/usr/local/bin/tapectl` | `Environment=TAPECTL_BIN=` in the services, `@TAPECTL@` in the wrapper, and the binary asked for `completions bash` | IS:96, 161, 376, 402, 410 |
| `--tape-nice N` | env `TAPE_NICE`, else `-10` | wrapper `@TAPE_NICE@`; drive-poll `Nice=`. Empty turns the raise off | IS:97-100, 162, 384-397 |
| `--tape-ionice ARGS` | env `TAPE_IONICE`, else `-c2 -n0` | wrapper `@TAPE_IONICE@` (normalised); drive-poll `IOSchedulingClass=`/`IOSchedulingPriority=` | IS:100, 163, 389-394 |
| `--render-dir DIR` | — | render six units, `tapectl-op` (0755) and, when the binary prints one, `tapectl.bash-completion` (0644) into DIR and stop; forces dry mode; needs no sudo, no systemd, no service user | IS:164, 174, 422-433 |
| `--no-wrapper` | — | no `/usr/local/bin/tapectl-op` | IS:165 |
| `--no-start` | — | `enable` the timers without `--now`, no restart | IS:166, 514-518 |
| `--dry-run` | — | every host-changing command is printed as `would:`; refusals become notes "the real run refuses: …" | IS:167, 188-193 |
| `--uninstall` | — | section 2.8 | IS:168, 217-241 |
| `-h`, `--help` | — | usage | IS:169 |

### 2.2 Environment variables

| variable | effect | cite |
|---|---|---|
| `TAPE_NICE`, `TAPE_IONICE` | defaults for the two priority flags; a set-but-empty `TAPE_NICE` disables the raise; a flag overrides | IS:97-100 |
| `TAPECTL_UNIT_DIR` | where the six units go and where the "installed" backup unit is read from (default `/etc/systemd/system`). A seam for dry runs and tests | IS:107-109 |
| `TAPECTL_HOME_POINTER` | the pointer file (default `/etc/tapectl/home`); "The same variable the tapectl binary reads to find it" | IS:113-115; `src/startup.rs:230-232,246-262` |
| `TAPECTL_COMPLETION_DIR` | default `/usr/local/share/bash-completion/completions` | IS:118 |
| `TAPECTL_MAN_DIR` | default `/usr/local/share/man/man1` | IS:119 |

Hard-coded, no override: `LIBDIR=/usr/local/lib/tapectl` (IS:110),
`WRAPPER_PATH=/usr/local/bin/tapectl-op` (IS:111).

`TAPECTL_INSTALL_BIN` is **not** this script's: it is `first-run.sh`'s seam for where the binary is
installed and kept (FR:404-408). Other first-run seams met on the upgrade path:
`TAPECTL_TMPFILES_DIR` (FR:653-658), `TAPECTL_TAPE_LOCK` (TL:27-31, 41),
`TAPECTL_UPGRADE_BACKUP_MAX_AGE` (FR:1374), `TAPECTL_UPGRADE_BACKUP_UNIT_FOR_HOME` (FR:1553-1556),
`FIRST_RUN_UPGRADE_CHILD` (FR:1233-1235), `XDG_STATE_HOME` (FR:151, 386, 467).

Root: `SUDO=""; [ "$(id -u)" = 0 ] || SUDO="sudo"` (IS:184); every host change goes through
`as_root` → `run` (IS:188-195).

### 2.3 Every file it writes

| destination | source | owner, mode | when | cite |
|---|---|---|---|---|
| `$UNITDIR/tapectl-audit.service`, `-audit.timer`, `-backup.service`, `-backup.timer`, `-drive-poll.service`, `-drive-poll.timer` | rendered copies of `contrib/systemd/*` | root (installed by root with no `-o`), 0644 (`install -D -m 0644`) | bytes differ | IS:120, 462-465; DOC:262 |
| `/usr/local/lib/tapectl/tapectl-scheduled-{audit,backup,drive-poll}.sh` | copied **unrendered** from `contrib/systemd/` | root, 0755 (`install -D -m 0755`) | bytes differ | IS:122, 441-443 |
| `/usr/local/bin/tapectl-op` | `contrib/systemd/tapectl-op.in`, five substitutions | root, 0755 | bytes differ; skipped with `--no-wrapper` and when the service user is the invoking account ("it would sudo to yourself") | IS:402-405, 466-471 |
| `<backup dir>` | — | `install -d -m 0700 -o "$SVC_USER"` (group left to root's default **(inferred)**) | only when missing **and** its parent exists | IS:347-351 |
| `$COMPLETION_DIR/tapectl`, `$COMPLETION_DIR/tapectl-op` (the second only with the wrapper) | `"$BIN" completions bash` plus an appended `complete -F _tapectl … tapectl-op` block | root, 0644 | bytes differ; skipped with a note when the binary is absent or prints no `_tapectl()` | IS:406-421, 473-481 |
| `$MAN_DIR/tapectl.1`, `$MAN_DIR/tapectl-*.1` | the **checkout's** `docs/man/` | root, 0644 | bytes differ; a page the checkout no longer has is **removed** | IS:482-496 |
| `/etc/tapectl/` (directory) | — | root, 0755 (`install -d -m 0755`) | when the pointer is (re)written | IS:508 |
| `/etc/tapectl/home` | one line: the tapectl home's absolute path + newline | root, 0644 | bytes differ; a different existing value is announced and replaced | IS:498-510 |

It does **not** write: a sudoers file, a tmpfiles.d file (that is `first-run.sh`, section 5), a group, a
user, `/usr/share/doc/tapectl/*`.

Existing backup directory rules (IS:330-357, review 15 #35): an existing directory is accepted only when
it is "already the service user's at 0700"; any other owner or mode is refused, "never chowned and
chmodded in silence". A missing directory is created only as the last path component under an existing
parent; a missing parent is refused ("Is its filesystem mounted? … making the whole path would put the
catalog's copies on the filesystem below it").

### 2.4 Every substitution and where its value comes from

Units, by `sed` on whole lines (IS:361-399). The contrib copies carry the defaults for user `tapectl`,
home `/var/lib/tapectl`.

| pattern in the contrib unit | rendered | value from | cite |
|---|---|---|---|
| `^User=.*` | `User=$SVC_USER` | `--user` (default `tapectl`) | IS:367 |
| `^Environment=HOME=.*` | `Environment=HOME=$SVC_HOME` | `--home`, else `getent passwd` field 6 | IS:368, 261 |
| `^Environment=TAPECTL_BACKUP_DIR=.*` | `…=$BACKUP_DIR` | `--backup-dir` (default `/var/backups/tapectl`) | IS:369 |
| `^Environment=TAPECTL_BACKUP_KEEP=.*` | `…=$KEEP` | `--keep` (default 14) | IS:370 |
| `^ReadWritePaths=.*` | `$THOME`, and for the backup service `$THOME $BACKUP_DIR` | `THOME="${TAPECTL_HOME_DIR:-$SVC_HOME/.tapectl}"` | IS:363-366, 371, 268 |
| `^ExecStart=.*/<name>$` | `ExecStart=/usr/local/lib/tapectl/<name>` | `LIBDIR` (fixed) | IS:372 |
| (appended after the `HOME=` line, `*.service` only) | `Environment=TAPECTL_BIN=$BIN` | `--tapectl` | IS:374-376 |
| (appended after the `HOME=` line, `*.service` only, when given) | `Environment=TAPECTL_HOME=$TAPECTL_HOME_DIR` | `--tapectl-home` | IS:377 |
| drive-poll `^Nice=.*` | `Nice=$TAPE_NICE`, or the three priority lines deleted when `TAPE_NICE` is empty | `--tape-nice` / env | IS:384-388 |
| drive-poll `^IOSchedulingClass=.*`, `^IOSchedulingPriority=.*` | `realtime` / `best-effort` / `idle`, and the level; deleted when no ionice args (and the level line deleted for class 3) | `--tape-ionice` / env, parsed by `iv_tape_priority` | IS:389-394; IV:78-115 |

The three timers contain none of those lines, so they are installed byte-for-byte as in `contrib/`
**(inferred from the patterns and the timer files, which have no `User=`, `Environment=`,
`ReadWritePaths=` or `ExecStart=`)**.

Wrapper (IS:401-405), "the five values validated above, nothing else":

| token | value |
|---|---|
| `@SVC_USER@` | `$SVC_USER` (`--user`) |
| `@TAPECTL@` | `$BIN` (`--tapectl`) |
| `@TAPE_NICE@` | `$TAPE_NICE` |
| `@TAPE_IONICE@` | `$IONICE_ARGS`, the normalised `-cN -nM` (IV:113), empty when the raise is off |
| `@TAPECTL_HOME@` | `$TAPECTL_HOME_DIR` (`--tapectl-home`; empty = tapectl's own resolution) |

tmpfiles tokens `@OPERATOR@` and `@OPERATOR_GROUP@` are rendered by `first-run.sh`, not here (section 5).

Values it refuses before rendering (`install_values_check`, shared with `first-run.sh`; IS:254, 276;
IV:39-147; DOC:521-542): relative home or backup paths; whitespace, quotes, `%`, `|`, `&`, `\` in paths;
whitespace, quotes, `%`, `\`, `$`, backtick, `|`, `&` in the user or binary path; a backup directory
inside the tapectl home ("a backup on the disk that holds the original is not a backup", IV:137-145);
nice outside -20..19; ionice other than `-c 1|2|3` with `-n 0-7` (none for class 3).

### 2.5 The sudoers file and the groups

- **`install-systemd.sh` writes no sudoers file.** Its header says so: the raise is made "as root, then
  dropped to the service user: no limits.d grant, no new sudoers line" (IS:62-65).
- The only sudoers file in the repository's install path belongs to a host prep script,
  `contrib/hosts/home2-prep.sh` part 8 (PREP:212-225):
  - name: `/etc/sudoers.d/tapectl-operator` (PREP:214)
  - exact content, one line: `RULE="$(id -un) ALL=($SVC) NOPASSWD: ALL"` with `SVC=tapectl` (PREP:45,
    215), i.e. `<operator login> ALL=(tapectl) NOPASSWD: ALL`
  - validated with `sudo visudo -cf` and installed `-m 0440 -o root -g root` (PREP:220-222); skipped when
    `sudo -n -u tapectl true` already works (PREP:216)
  - scope, in its own words: "Scoped to the service user only: root-level sudo (setfacl, install,
    usermod, systemctl) still asks" (PREP:218-219). DOC:216-221 gives the reason: every tapectl call goes
    through `sudo -u tapectl`, and after a days-long write a password prompt "would otherwise wait … until
    sudo gives up".
  - It does **not** cover the priority raise, which needs root's sudo (DOC:223-234, OP:79-84).
- **Groups: `install-systemd.sh` creates none and adds nobody to any.** The groups in play are made
  elsewhere (colleague's steps): the service user is added to the group owning `/dev/nst*` and `/dev/sg*`
  (usually `tape`) by `usermod -aG` in step 6 (FR:1944, DOC:254); an optional ops group
  (`groupadd --system "$OPS_GROUP"`, e.g. `tapectl-ops`) in step 7 (FR:2152-2156, DOC:255); the operator
  may be added to the tape group by step 12 (FR:2581, DOC:260). The service user itself is
  `useradd --system --create-home --home-dir … --shell /usr/sbin/nologin --comment "tapectl archival
  service"` in step 5 (FR:1861).
- The drive-poll unit depends on that tape-group membership: "The poll needs the service user in the
  group that owns the sg node — step 6 (§3) already put it there." (DOC:590-592)

### 2.6 `systemctl` calls

| call | when | cite |
|---|---|---|
| `command -v systemctl` | always; missing is fatal except in a dry run | IS:215 |
| `systemctl daemon-reload` | every install | IS:513 |
| `systemctl enable --now tapectl-audit.timer tapectl-backup.timer tapectl-drive-poll.timer` | install (with `--no-start`: `enable` only) | IS:514 |
| `systemctl restart <the three timers>` | only when a **unit file** changed and not `--no-start`: "A timer whose unit file changed keeps its old schedule until restarted." | IS:515-518 |
| `systemctl list-timers --all 'tapectl-*'` | end of a real install, unprivileged | IS:525 |
| `systemctl list-unit-files "$t"`, `disable --now "$t"`, `is-active --quiet "$u"`, `stop "$u"`, `daemon-reload`, `reset-failed 'tapectl-*'` | `--uninstall` | IS:220-236 |

Only the **timers** are enabled. The three `.service` files carry `[Install] WantedBy=multi-user.target`
(audit.service:44-45, backup.service:60-61, drive-poll.service:56-57) but the script never enables a
service (IS:121, 514).

### 2.7 How it is made idempotent

- `same_as PATH FILE` = `[ -f "$1" ] && cmp -s "$1" "$2"`; each wrapper script, unit, `tapectl-op`,
  completion, man page and the pointer is installed only when its bytes differ, else reported
  "unchanged" (IS:196-197, 440-443, 462-471, 477, 486, 504-505).
- Everything is rendered into a `mktemp -d` and compared, never edited in place (IS:360).
- The backup directory is created only when missing (IS:337-351).
- `enable --now` is repeatable; restart happens only on `CHANGED=1`, which tracks the six units only
  (IS:461-465, 515).
- Guards against a re-run silently changing the host:
  - **#502**: over an installed backup unit that names another directory, a run **without**
    `--backup-dir` refuses ("would move it to the default …. Pass --backup-dir <installed> to keep it, or
    --backup-dir <new> to move it"); with it, the move is announced and "The copies already in … are no
    longer pruned" (IS:298-317).
  - **item 191**: `dropped_env` prints one note per `Environment=` line of the installed unit that the
    new render would drop ("move it to a drop-in (sudo systemctl edit …), which a reinstall leaves
    alone") (IS:444-460). Drop-ins are never touched by an install.
  - Same-filesystem and same-disk warnings for backup vs home (through LVM, dm-crypt, md via `findmnt`
    and `lsblk -s`) (IS:198-212, 318-329).
  - `--tapectl-home` beside an existing `<home>/.tapectl` is refused (item 197; IS:278-287).

### 2.8 `--uninstall`

In order (IS:217-241): `disable --now` each installed timer; stop each active service; remove the six
units **and their `<unit>.d` drop-in directories**; remove the three wrapper scripts and `rmdir` the lib
dir if empty; remove `tapectl-op`; remove both completions; remove `tapectl.1` and `tapectl-*.1`;
`daemon-reload`; `reset-failed 'tapectl-*'`. Then: "left in place on purpose: the service user, its home,
$BIN, the backups in $BACKUP_DIR, and the home pointer $POINTER_PATH" (IS:238).

---

## 3. The units, timers and scheduled wrappers

Common to the three services: `Type=oneshot`; `After=network-online.target` ("Ordering only", no
`Wants=`); `User=tapectl`; `Environment=HOME=/var/lib/tapectl` because "tapectl resolves its config root
purely from $HOME … A systemd service has no inherited $HOME" (audit.service:10-17); `ProtectSystem=strict`
with `ReadWritePaths=` the tapectl home ("The home itself must be writable: the database is in WAL mode, so
even a read-only open writes the -wal/-shm sidecars", backup.service:50-52); `NoNewPrivileges=true`; **no
`ProtectHome=`** on purpose (audit "walks each active unit's source directory, so reads must stay broad",
audit.service:36-38; "a --user of a regular account would put the home under /home", backup.service:53-54).
All three name `Documentation=file:/usr/share/doc/tapectl/{operator-guide,install}.md`, **which nothing in
the tree installs** (grep: the six unit files are the only mentions of `/usr/share/doc/tapectl`).

Common to the three timers: `Persistent=true`, `WantedBy=timers.target`, `Unit=` its service.

Common to the three wrappers: `set -uo pipefail`, deliberately **no `set -e`** (exit codes are data);
`TAPECTL=${TAPECTL_BIN:-tapectl}`; healthchecks pings are fail-open (`curl -fsS -m 10 --retry 3 -o
/dev/null … || true`, skipped when the URL is unset or `curl` is missing: "Monitoring must never be able
to break the thing it monitors"). **None of them takes a lock**; contention is tapectl's own exit 75.
They never pass `--home`: the unit's `HOME=` (and `TAPECTL_HOME=` when rendered) is how the home is found.

### 3.1 `tapectl-audit.service` + `.timer`

| | value | cite |
|---|---|---|
| schedule | `OnCalendar=Mon *-*-* 09:00:00`, `Persistent=true`, `RandomizedDelaySec=30m` | audit.timer:8-16 |
| runs | `ExecStart=/usr/local/lib/tapectl/tapectl-scheduled-audit.sh` | audit.service:27 |
| as | `User=tapectl` (rendered) | audit.service:16 |
| hardening | `PrivateDevices=true`, `ProtectSystem=strict`, `ReadWritePaths=/var/lib/tapectl/.tapectl`, `NoNewPrivileges=true` | audit.service:39-42 |
| exit | `SuccessExitStatus=1 75` (1 = advisory warnings, ADR-0004; 75 = catalog busy, #470) | audit.service:29-34 |
| drop-in settings | `TAPECTL_HEALTHCHECK_URL`, `TAPECTL_WARNINGS_HEALTHCHECK_URL` | audit.service:19-24 |

The wrapper (SA): pings `/start` (SA:66); runs `tapectl audit` and keeps its code (SA:68-70); runs
`tapectl report verify-status || true` "for the journal record only" (SA:32-36, 72-74); then:

| audit exit | log | main check | warnings check | cite |
|---|---|---|---|---|
| 0 | "audit: clean" | success | success | SA:77-81 |
| 1 | "warnings only (advisory — not a failure)" | success | `/fail` | SA:82-86 |
| 75 | "catalog busy … no verdict this run, retry later" | no ping | no ping | SA:87-92 |
| 2 | "VIOLATIONS" | `/fail` | `/fail` | SA:93-97 |
| 70 | "no verdict … the audit stopped on an error" | `/fail` | untouched | SA:98-103 |
| other (e.g. 101 panic) | "no verdict … did not complete" | `/fail` | untouched | SA:104-108 |

It exits with the audit's own code (SA:111).

### 3.2 `tapectl-backup.service` + `.timer`

| | value | cite |
|---|---|---|
| schedule | `OnCalendar=*-*-* 03:00:00`, `Persistent=true`, `RandomizedDelaySec=15m` | backup.timer:19-26 |
| runs | `ExecStart=/usr/local/lib/tapectl/tapectl-scheduled-backup.sh` | backup.service:44 |
| as | `User=tapectl` | backup.service:17 |
| environment | `TAPECTL_BACKUP_DIR=/var/backups/tapectl`, `TAPECTL_BACKUP_KEEP=14` (both rendered) | backup.service:28-29 |
| hardening | `PrivateDevices=true`, `ProtectSystem=strict`, `ReadWritePaths=<home> <backup dir>`, `NoNewPrivileges=true` | backup.service:55-58 |
| exit | `SuccessExitStatus=75` | backup.service:46-48 |
| drop-in settings | `TAPECTL_BACKUP_INCLUDE_KEYS=1` (issue #40: off by default, "a key copy makes the backup destination a key-escrow point"), `TAPECTL_HEALTHCHECK_URL`, a keep count other than 14 | backup.service:31-41; DOC:597-623 |

"Safe during an overnight write": the open sweeps only sessions whose volume lock is free, and the backup
is a single-step online copy (backup.timer:13-18).

The wrapper (SB), in order:

1. `TAPECTL_BACKUP_KEEP` must be an integer >= 1, else `fail` (`/fail` ping, exit 1) (SB:79-82, 73-77).
2. `/start` ping (SB:84).
3. The directory must exist and be writable; it is **never created**: "a backup disk that is not mounted
   would otherwise quietly grow the directory on the filesystem below" (SB:86-92).
4. `OUT="$DIR/tapectl-$(date -u +%Y%m%dT%H%M%SZ).db"`; `tapectl db backup "$OUT"` (with
   `--include-keys` when `TAPECTL_BACKUP_INCLUDE_KEYS=1`) (SB:94-102).
5. Exit 75: `rm -f "$OUT"`, log "catalog busy", **exit 75, no ping** (SB:104-111). Any other non-zero:
   `fail` (SB:112).
6. The copy must be non-empty and start with `SQLite format 3`, else it is removed and the run fails
   (SB:114-119). `chmod 0600` (SB:120).
7. `tapectl db fsck` on the **live** catalog (SB:123-126). If it fails (not 0, not 75): retention is
   **skipped** ("older copies may be the only ones from before the damage"), `/fail`, exit the fsck code
   (SB:129-136).
8. Retention: only files named `tapectl-[0-9]*T[0-9]*Z.db` at depth 1, newest first by name; the copy
   just written is always kept and counts as one; a pruned copy's `<name>.keys/` goes with it; a copy
   named later than this run's is reported (clock skew) (SB:137-157). The pattern does not match
   `tapectl-pre-<version>.db`, so the upgrade's step-2 backup is never pruned by the daily job
   **(inferred from the glob)**.
9. The copy must still exist (SB:158). fsck 75: "backup: ok; db fsck skipped — catalog busy", success
   ping, exit 0 (SB:160-164). Else "backup: ok", success ping, exit 0 (SB:170-172).

What is not backed up (SB:12-28): the private keys (unless opted in) and `config.toml`.

Note: the binary can now do steps 4 and 8 itself: `tapectl db backup <DIR> --keep <N>` writes
`tapectl-YYYYmmddTHHMMSSZ.db` into an existing directory and prunes dated copies beyond N
(`docs/cli/db.md:29-45`); the user-mode units `tapectl setup` writes call exactly that,
`ExecStart=<exe> db backup <dir> --keep 14` (`src/setup.rs:1009-1020, 1036-1063`). The header check, the
live `db fsck`, "skip retention when fsck fails" and the pings exist only in the shell wrapper.

### 3.3 `tapectl-drive-poll.service` + `.timer`

| | value | cite |
|---|---|---|
| schedule | `OnCalendar=*-*-* 06:30:00`, `Persistent=true`, `RandomizedDelaySec=30m` | drive-poll.timer:10-16 |
| runs | `ExecStart=/usr/local/lib/tapectl/tapectl-scheduled-drive-poll.sh` | drive-poll.service:24 |
| as | `User=tapectl` | drive-poll.service:13 |
| priority | `Nice=-10`, `IOSchedulingClass=best-effort`, `IOSchedulingPriority=0` (rendered from the two knobs; "systemd applies these as root before it drops to User=, so no grant is needed"; "This is the only unit that runs a tape command") | drive-poll.service:26-34 |
| devices | `DevicePolicy=closed`, `DeviceAllow=char-sg rw`: every `/dev/sg*` whatever its number, read-write because `sg_logs` and `sg_read_attr` open the node read-write; "The st driver's nodes (/dev/nst*, /dev/st*) … stay closed, so this unit cannot move a tape even by mistake. Do NOT set PrivateDevices=true here (it hides /dev/sg* too)" | drive-poll.service:40-51 |
| other hardening | `ProtectSystem=strict`, `ReadWritePaths=<home>`, `NoNewPrivileges=true` | drive-poll.service:52-54 |
| exit | `SuccessExitStatus=75` | drive-poll.service:36-38 |
| drop-in setting | `TAPECTL_DRIVE_HEALTHCHECK_URL`, "a second check, with its own UUID, separate from the audit's" | drive-poll.service:16-21 |

The wrapper (SD): `/start` (SD:49); `out=$("$TAPECTL" drive poll 2>&1)` (SD:52); the poll's output, cut to
10,000 bytes, is sent as the ping's **body** (`--data-binary @-`, SD:41-47):

| poll exit | meaning | ping | cite |
|---|---|---|---|
| 0 | reading recorded, nothing reported | success + body | SD:57-60 |
| 1 | "THE DRIVE REPORTED A PROBLEM" (TapeAlert or unrecovered error): a **failure** here, unlike the audit's warnings | `/fail` + body | SD:61-64 |
| 75 | a tapectl command holds the drive or the catalog; "nothing was read" on purpose ("reading page 0x2E now could take the alerts that command's own reading is owed") | none | SD:65-71 |
| other | no reading | `/fail` + body | SD:72-75 |

### 3.4 What is baked in at install time

In the units: the service user's name; its passwd home; the tapectl home (in `ReadWritePaths=`, and
`TAPECTL_HOME=` when it is not `~/.tapectl`); the backup directory (twice in the backup service); the keep
count; the absolute binary path (`TAPECTL_BIN=`); the wrapper directory in `ExecStart=`; the nice and
ionice values. In `tapectl-op`: the user, the binary path, nice, ionice, the tapectl home. In
`/etc/tapectl/home`: the tapectl home. In `/etc/tmpfiles.d/tapectl.conf`: the **operator's** login and
primary group. In the completion file: the installed binary's own command tree. In the man directory: the
checkout's pages.

Changing any of them is "re-run the script"; "**Never edit an installed unit by hand**: a re-run replaces
any unit whose bytes differ from its render" (DOC:558-561). The operator's own settings (healthcheck URLs,
include-keys, keep count, a different timer time) live in drop-ins that a re-run leaves alone and
`--uninstall` removes (DOC:597-623, 684-689).

### 3.5 The other unit family that already exists

`tapectl setup` (the present, user-mode command) writes four **user** units with the **same names**
(`tapectl-backup.service/.timer`, `tapectl-audit.service/.timer`) into
`${XDG_CONFIG_HOME:-~/.config}/systemd/user` (`src/setup.rs:33-39, 98`), with no wrapper scripts, no
hardening directives and no drive poll; the backup service is `ExecStart=<exe> db backup <dir> --keep 14`
with `SuccessExitStatus=75`, the audit is `ExecStart=<exe> audit` with `SuccessExitStatus=1 75`
(`src/setup.rs:1009-1020, 1036-1076`). It also prints a root line for `loginctl enable-linger`
(`src/setup.rs:898-901`). A system-mode setup has two shapes to reconcile.

---

## 4. `tapectl-op`

A `/bin/sh` script (OP:1) with five baked values (OP:18-27).

### 4.1 Which commands get the raise

"Decided by the first two words that are not options" (OP:29). The scan (OP:37-48):

- `--config` and `--home` take a value: the **next word is skipped** with them.
- Any other word starting with `-` is skipped alone. So `--home=/x` is one skipped word, and `-qy`,
  `--json`, `--dry-run` are skipped wherever they stand, including between the two words
  (`volume --json write L1`).
- The first non-option word is `first`, the second is `second`, and the scan **stops at the second**: "The
  label of a volume can only be a THIRD word (`volume info write` is volume + info) … so a label equal to
  a tape subcommand's name cannot misfire" (OP:32-34).
- "If the CLI ever grows another global option that takes a value, add it beside --config; the failure of
  forgetting is safe (the command runs at normal priority)." (OP:34-36)

The table (OP:49-68):

| first | second |
|---|---|
| `volume` | `write`, `resume`, `verify`, `read-slices`, `compact-read`, `init`, `identify` |
| `restore` | `unit`, `file`, `volume`, `raw-volume` |
| `cartridge` | `erase` |
| `collection` | `run` |
| `catalog` | `rebuild` |
| `drive` | `poll`, `eject` |

The raise happens only when the command is in the table **and** `TAPE_NICE` is non-empty (OP:78).

### 4.2 How it switches user

- Plain (every non-tape command, and every command when the raise is off or unavailable):
  `exec sudo -u "$SVC_USER" -H "$@"` (OP:109).
- Raised: `exec sudo nice -n "$TAPE_NICE" ionice $TAPE_IONICE runuser -u "$SVC_USER" -- "$@"` (without
  `ionice` when `TAPE_IONICE` is empty) (OP:101-106). "runuser sets HOME, USER and LOGNAME to the service
  user's, as `sudo -u USER -H` does, so tapectl finds the same home." (OP:14-15)
- Readiness probe before raising: the **whole chain on `true`** with `sudo -n` ("so a runuser that sudo's
  PATH cannot find (or a nice value root may not set) falls back here instead of failing the command")
  (OP:85-94). If that fails and there is a terminal (`( : </dev/tty )`), `sudo -v` asks for the password
  once and the probe is tried again (OP:95-100).
- Fallback: the notice "tapectl-op: this tape command runs at NORMAL priority: raising it (sudo nice
  ionice runuser) did not work here without a password …" on stderr, then the plain form (OP:107-109).

Two different sudo rights are involved (OP:79-84; DOC:722-730): the operator acting **as the service
user** (what `/etc/sudoers.d/tapectl-operator` grants without a password), and **root's** sudo for the
raise (which that rule does not grant).

### 4.3 How it passes the home

Only when `--tapectl-home` was given at install: `set -- env "TAPECTL_HOME=$TAPECTL_HOME_DIR" "$TAPECTL"
"$@"`; otherwise `set -- "$TAPECTL" "$@"` and tapectl resolves the home itself (OP:70-76). The reason: the
wrapper then "never depends on the pointer /etc/tapectl/home, which tapectl ranks below an existing
~/.tapectl. A --home on the command line still wins." (OP:22-26). The binary's order is `--home` >
`TAPECTL_HOME` > `--config`'s parent > an existing `~/.tapectl` > the pointer (`src/startup.rs:21-26`);
as root the pointer is never read (`src/startup.rs:365-391`).

The `set --` comes **after** the scan, "which reads the operator's own words" (OP:70-71).

### 4.4 What it refuses

**Nothing.** It has no deny list and no argument validation: every word is passed to tapectl unchanged,
an unknown or misspelt command simply runs at normal priority, and with no arguments it runs bare
`tapectl` as the service user (CK:180 tests exactly that as "plain"). Its only output of its own is the
fallback notice. The only refusal near it is the installer's: no wrapper when the service user is the
installing account (IS:466-468).

### 4.5 What `scripts/check-tapectl-op.sh` verifies

It renders the wrapper with `install-systemd.sh --render-dir` three ways (raise on, raise off, with a
tapectl home) against a **probe script** in place of tapectl that prints its own nice value (field 19 of
`/proc/PID/stat`), ionice class, uid, gid, groups, `HOME`, `USER`, `LOGNAME`, `TAPECTL_HOME` and
arguments (CK:80-104). No tape, no mhvtl, no real tapectl.

| group | what passes | cite |
|---|---|---|
| raised | 25 command lines run at the knobs' nice and I/O class: every table entry, plus global options in every position (`--home /x --quiet volume write L1`, `--home=/x …`, `-qy …`, `--config /c/config.toml volume resume L1`, `volume --json write L1`, `--dry-run collection run c`) | CK:149-163 |
| plain | 46 command lines plus the no-argument case run at the caller's priority, including labels equal to a tape subcommand (`volume info write`, `cartridge info erase`, `catalog locate eject`), option values equal to a command word (`--home write status`, `--config volume volume list`), bare `write` / `run`, `help volume write`, `--version`, and the removed `quick-archive`. "This is the positive control for 'raised'" | CK:14-18, 165-180 |
| off | a wrapper rendered with `--tape-nice ''` never raises (`volume write`, `drive poll`) | CK:182-184 |
| home | with `--tapectl-home`, tapectl sees `TAPECTL_HOME=DIR` raised and plain, and the operator's words arrive unchanged; without it the variable is **unset** (the positive control) | CK:186-201 |
| parity | a raised command has the same uid, gid, supplementary groups, `HOME`, `USER`, `LOGNAME` as `sudo -u USER -H` ("the groups open /dev/nst*"), and runs as the service user, not root | CK:19-22, 203-210 |
| fallback | with a `sudo` shim that refuses `-n` and `-v`: the tape command still runs as the service user at normal priority and says "NORMAL priority" on stderr; a non-tape command says nothing; the home is still carried | CK:212-229 |
| names (only with `--tapectl BIN`) | the only global options that take a value are `config` and `home`; `volume` is a top-level command (the parse's positive control); `quick-archive` is not; each of the 16 table pairs exists in that binary's `--help` | CK:231-259 |

Preconditions (exit 2): passwordless sudo, the service user, `runuser`, `ionice`, and a caller **not**
already at the raised priority (CK:67-72, 126-128). Exit 0 green, 1 a check failed (workspace kept).

Two things a redesign should know: the checker depends on `install-systemd.sh --render-dir` to produce the
wrapper (CK:97-101), and its header's example "`volume init write` … runs at the caller's own priority"
(CK:14-16) is stale: the code tests `volume init write` as **raised** (CK:154), since `volume init` is
itself a tape command.

---

## 5. tmpfiles: `/run/tapectl`

The whole file is one rule (`contrib/tmpfiles.d/tapectl.conf:12`):

```
d /run/tapectl 0700 @OPERATOR@ @OPERATOR_GROUP@ -
```

- **What it is for**: the directory of the **tape lock**, `/run/tapectl/tape.lock`. "Every tapectl tape
  script … takes an flock on /run/tapectl/tape.lock before it touches a drive: one tape user at a time.
  The directory is the operator's alone, mode 0700, so no other account can create the lock first and hold
  the scripts out. /run is emptied at every boot; systemd-tmpfiles makes the directory again at boot."
  (tapectl.conf:3-8). It replaced `/tmp/tapectl-tape.lock`, "a name any account could take first" (#603,
  ADR-0012 item 333; TL:6-12; FR:1472).
- **Who owns it**: the **operator**, i.e. the account that ran `first-run.sh`, not the service user:
  `me="$(id -un)"; grp="$(id -gn)"` substituted for the two tokens (FR:665-668).
- **Who installs it**: `first-run.sh` only (`install_tape_lock_dir`, FR:659-686), in fresh-install step 6
  and upgrade step 6 (tapectl.conf:10-11; FR:1474): `sudo install -D -m 0644 <rendered>
  ${TAPECTL_TMPFILES_DIR:-/etc/tmpfiles.d}/tapectl.conf`, then `sudo systemd-tmpfiles --create <conf>`,
  then `tape_lock_check`. A differing existing file is shown as a diff first; declining is fatal ("the
  tape scripts … refuse without /run/tapectl"). Under `--home` without the seam nothing is installed.
- **Who uses it** (grep of `scripts/`, `contrib/`, `src/`, `.github/`): `first-run.sh` step 13
  (`tape_lock`, FR:649), `lifecycle-suite.sh` (which is what steps 12 and 9 run), `mhvtl-verify-gate.sh`,
  `span-acceptance.sh`, `short-seal-acceptance.sh`, `lbp-acceptance.sh`, `lto-profile.sh`,
  `shaping-drive-phase.sh`, `upgrade-mhvtl.sh`, `first-run-reentry-mhvtl.sh`. An mhvtl rehearsal also takes
  a per-drive lock `tape.lock.<st node>` in the same directory (TL:18-19). **No file under `src/` names
  it**: the tapectl binary, the systemd units, `tapectl-op` and the service user do not use it (the service
  user cannot even enter a 0700 directory it does not own).
- **Checks before every use** (`tape_lock_check`, TL:43-74): the directory is not a symlink, exists, is a
  directory, is **owned by the caller** (`-O`), is not writable by group or others; the lock file is not a
  symlink (#543). On the dev VM the harnesses create a missing `/run/tapectl` with
  `sudo -n install -d -m 0700 -o <me> -g <grp>` (`tape_lock_mkdir`, TL:76-92).
- Uninstall removes `/etc/tmpfiles.d/tapectl.conf`, `/run/tapectl/tape.lock` and the directory by hand
  (DOC:1099-1102).

---

## 6. Safeguards a plain `dpkg -i new.deb` would silently skip

Constraint applied: a maintainer script must not prompt on a tty for anything essential and must not
touch a tape. "preinst" below means `preinst upgrade <old-version>`, which runs while the **old** binary
is still unpacked. A preinst that exits non-zero aborts the upgrade and leaves the old package installed
**(inferred: standard dpkg behaviour, not read in the tree)**.

Guards that survive regardless, because they are in the binary: an older binary refuses a catalog a newer
one migrated (`src/db/mod.rs:71-93`); an X25519 key is refused for any write (`src/crypto/recipient.rs:8`,
`src/error.rs:1284-1293`); `db import` checks the backup first and refuses while a tapectl command runs
against the catalog (`docs/cli/db.md:88-90`).

| # | safeguard today | cite | what `dpkg -i` does | where it could live |
|---|---|---|---|---|
| 1 | Nothing of tapectl running: no tapectl process of the service user, none of the three services active | FR:1246-1257 | replaces the binary under a running write or timer job | **preinst**: `systemctl is-active` on the three services and a process check; refuse. Also stop the three timers in preinst and start them only after #7 passes (today's flow never stops them, 1.15) |
| 2 | No upgrade from 2.0/2.1 (X25519 home) or from < 2.0.0; no same-version reinstall without a record; no downgrade | FR:1262-1270, 1292-1294 | installs anyway; a downgrade puts an older binary over a migrated catalog (the binary then refuses every command) | **preinst** by version compare for package-to-package upgrades. The first .deb arrives over a script install with no dpkg old-version, so the check must also read `/usr/local/bin/tapectl --version` when present. The home's key type is better checked by a `tapectl` preflight subcommand, which the binary already half does (it refuses writes) |
| 3 | The binary is exactly a build of an annotated release tag from a clean tree, version = tag = Cargo.toml | FR:1271-1283, 1439-1443 | whatever is in the .deb | **build pipeline** (the package version is the tag). Note `tapectl --version` reads `unknown` when built without git (`build.rs:10-13`) and every `rehearsal-ok` marker and `installed_is_new` test parses that string |
| 4 | Release notes exist, and every skipped release's "Upgrading" section is shown and acknowledged with Enter | FR:1284-1285, 1480-1505 | nothing is shown | **documentation** shipped in the package (`NEWS.Debian` / `/usr/share/doc`) plus a **`tapectl` subcommand** the operator runs afterwards that prints the notes between two versions; never a postinst prompt |
| 5 | No interrupted write session, asked of the OLD binary, fail closed on busy/unknown | FR:1326-1360 | the new binary migrates a catalog holding an open session; "the tape would be finished by another build" | **preinst**: run the old binary's `tapectl --json status` as the service user and refuse (no tty, no tape, catalog read only **(inferred: status reads no tape; its source was not read)**). More robust: the **new binary refuses to migrate** while a session is open, since after dpkg the first open may be a timer's |
| 6 | Catalog backup taken by the OLD binary before the new one opens the catalog; integrity-checked; path and pre-migration schema recorded | FR:1367-1407 | no backup; the first tapectl command (possibly a timer) migrates irreversibly | **preinst**: `tapectl db backup <backup dir>/tapectl-pre-<new>.db` as the service user with the old binary; abort on failure. Needs the backup directory without asking: today it is read from the installed unit's `Environment=TAPECTL_BACKUP_DIR=` (FR:1288-1290), in 2.6.0 from `/etc/tapectl`. Alternative that needs no maintainer logic: the **new binary copies the catalog itself before applying a migration** (the "old binary" rule exists only because every open migrates, FR:1192-1194) |
| 7 | The first open is a deliberate `config check`; resulting schema must equal the release's top migration; a renamed/removed config key stops the upgrade with the notes named | FR:1452-1463 | first open happens whenever something runs tapectl; a config the new version refuses is found by a failing timer, "in the journal only" | **`tapectl` subcommand run by the operator** (e.g. an "upgrade finish/check"), with timers held off until it passes. A postinst could run `config check` (no tty, no tape) but a config that needs a hand edit would leave the package half-configured |
| 8 | Old binary kept as `tapectl-<old>`; steps 4-5 refuse without it and the backup (`need_rollback`) | FR:1210-1222, 1410-1421 | the old binary is overwritten | **preinst**: copy the old binary aside (e.g. under `/var/lib/tapectl` or `/usr/lib/tapectl/rollback/`), or **documentation**: keep the old .deb. A package downgrade also brings the old wrappers and units back, which removes the "binary alone is not the whole rollback" trap (#11 below) |
| 9 | Backup age rule: a recorded backup older than an hour is retaken while the old binary is still installed | FR:1370-1386 | n/a | goes with #6 (a preinst backup is always fresh) |
| 10 | Units, wrappers, `tapectl-op`, pointer re-rendered for **this host's** values; `dropped_env` names hand-set `Environment=` lines; #502 refuses to move the backup directory unasked | FR:1466-1477; IS:298-317, 444-460 | static package units carry default paths; host values are lost unless they live in config | **package files + `tapectl setup`**: ship generic units that read host values from `/etc/tapectl` (an `EnvironmentFile=` or the config), keep the #502 and item-191 checks in `tapectl setup`. **postinst** may `daemon-reload` and restart timers only |
| 11 | Rollback is printed with the host's real paths, in the only order that works (import with the NEW binary, then old binary, then `db fsck`, then the OLD release's wrappers, then timers) | FR:1680-1699; DOC:1053-1079 | nothing is said | **documentation** + a **`tapectl` subcommand** that prints it; the catalog-recorded "imported from" state already exists (`db settle-import`, `docs/cli/db.md:92-110`) |
| 12 | The tape lock directory installed before the rehearsal needs it | FR:1469-1475 | no `/run/tapectl` | **package**: a tmpfiles.d file. But the owner is "the operator", unknown at package build time; it needs either a group or rendering by `tapectl setup` into `/etc/tmpfiles.d` (see section 8) |
| 13 | Look: `status`, `audit`, `report failed-stages` with the new binary | FR:1508-1517 | not run | **`tapectl` subcommand run by the operator**, or documentation |
| 14 | **Rehearsal of the installed binary on a test cartridge**, required: "The upgrade is not done without one". Marker is per binary sha256 | FR:1520-1531, 2566-2615 | skipped. A new binary has a new sha, so no marker exists for it, and **nothing in `src/` reads the marker** (grep: no `rehearsal-ok` under `src/`) | must **not** be a maintainer script (tape, tty). **`tapectl` subcommand run by the operator**; to keep it from being silently skipped the state would have to move from the operator's `~/.local/state` into the tapectl home so `status`/`audit` can say "this build has no green rehearsal" **(design suggestion)** |
| 15 | Rehearsal never takes a cartridge the production catalog knows; fail closed when the catalog cannot be read; the serial is typed as the destructive word | FR:2587-2601, 1064-1093 | n/a | with #14, inside the subcommand |
| 16 | `tapectl-drive-poll.timer` stopped for the rehearsal and restarted on any exit, so the test cartridge is not recorded in the production catalog | FR:687-726 | n/a | with #14 |
| 17 | Heir Kit regenerated; its `tapectl-<new>` proven byte-identical to the installed binary; `COVER.txt` names the sha256; operator told to reprint and replace the envelopes | FR:1534-1548 | the kit on paper and media keeps the old tapectl, which "may refuse the tapes the new one writes" (DOC:1050-1051) | **`tapectl` subcommand run by the operator** (`key escrow-kit` exists; the directory hand-over of FR:785-827 is a first-run thing). postinst can only print a reminder. Whether `audit` flags a kit made by an older binary was not determined |
| 18 | A catalog copy made by the NEW binary lands in the backup directory at once, and the step says whether one was really written (exit 75 is "success" to systemd) | FR:1551-1578 | waits for 03:00 | **postinst** could `systemctl start tapectl-backup.service` (no tty, no tape), but only after #7; else leave it to the timer and say so in the operator subcommand |
| 19 | Tidy with a typed word; never touches the home, kit, backups, checkout, installed and kept binaries | FR:1581-1677 | dpkg removes its own old files; kept rollback binaries and stale backups accumulate | **`tapectl` subcommand** or documentation; never a maintainer script (typed consent) |
| 20 | Resumable record of what each step did (`upgrade-<new>`), and a timestamped log of every command | FR:1189-1191, 530-535 | `/var/log/dpkg.log` only | a state file under the tapectl home written by the operator subcommand |
| 21 | Values checked before anything changes (`install_values_check`); recorded-profile refusal | FR:381-392, 443-461 | n/a | `tapectl setup` validation of `/etc/tapectl`; a package has no profile |
| 22 | Escrow secret never confirmed as written is asked again even on an upgrade | FR:1160-1170 | not asked | `tapectl setup` state in the home; **`tapectl status`** could carry it |
| 23 | Human consent to build and to install (`confirm` twice) | FR:1435, 1444 | `dpkg -i` is the consent | none needed |

Additional hazards that are specific to moving from the script install to a package **(inferred; these
are standard Debian/systemd behaviours, not facts read in the tree)**:

- **Shadowing.** The script install lives in `/usr/local/bin/tapectl`, `/usr/local/bin/tapectl-op`,
  `/usr/local/lib/tapectl/` and `/etc/systemd/system/tapectl-*.{service,timer}`. `/usr/local/bin`
  precedes `/usr/bin` on the default PATH and in sudo's `secure_path`, and a unit file in
  `/etc/systemd/system` overrides a same-named unit in `/usr/lib/systemd/system`. A package installed
  beside them would be shadowed by every one until `install-systemd.sh --uninstall` and the `rm` lines of
  DOC:1094-1098 have run. Drop-ins in `/etc/systemd/system/<unit>.d/` would keep applying to the package's
  units (which is wanted), but `--uninstall` deletes them (IS:228).
- **Default systemd helpers enable and start what has an `[Install]` section.** The three `.service`
  files have `WantedBy=multi-user.target` (3 files, section 2.6) although only timers are meant to be
  enabled; a default `dh_installsystemd` would enable the services (running audit, backup and poll at
  every boot) and start units in postinst, i.e. the new binary's first catalog open would be an unattended
  service run. Persistent timers also fire at once when started if their last run is overdue.
- **`python3`**: the upgrade's read-only schema and integrity reads are python3's sqlite3 (FR:1195-1206)
  because no tapectl command reads the live catalog's schema without migrating it (FR:1192-1194). A
  maintainer script that wants the same read needs python3 as a dependency or a new non-migrating
  `tapectl` query.

---

## 7. Uninstall: what the docs say is removed and what is deliberately kept

"Two layers. `install-systemd.sh --uninstall` removes what step 14 added and nothing else; the rest is
deliberate, by hand, in this order." (DOC:1085-1086)

| layer | removed | cite |
|---|---|---|
| 1, `install-systemd.sh --uninstall` | disables and stops the timers; removes the six units **and any drop-ins**, `/usr/local/lib/tapectl/`, `tapectl-op`, the bash completion, the man pages; daemon-reloads | DOC:1089-1092; IS:217-237 |
| 2, by hand | `/usr/local/bin/tapectl` and the kept `/usr/local/bin/tapectl-[0-9]*`; `/etc/tapectl/home` and `/etc/tapectl`; `/etc/tmpfiles.d/tapectl.conf`, `/run/tapectl/tape.lock`, `/run/tapectl` | DOC:1094-1102 |
| 3, by hand | ACL grants on every unit tree (`setfacl -R -x u:tapectl`, and the default ACL), the traverse-only entries on ancestors and on the kit directory's ancestors ("Do this before step 6: once the user is gone the entry shows as a bare uid"); the ops group's traverse entries then `groupdel tapectl-ops`; optionally the `.tapectl-unit.toml` dotfiles | DOC:1104-1120 |
| 4, by hand | the staging directory when it is outside the home ("encrypted slices only; nothing here is the sole copy of anything") | DOC:1122-1126 |
| 5, by hand | the backups, "ONLY once you hold a heir kit or another catalog copy you trust" | DOC:1128-1129 |
| 6, by hand | `/etc/sudoers.d/tapectl-operator` "where a prep script installed one", then `userdel --remove tapectl` (removes `/var/lib/tapectl`): "the home holds every private key; the heir kit and the paper are what remain of the archive's identity after this" | DOC:1131-1135 |
| 7, by hand | the operator's own state `~/.local/state/tapectl` (log, rehearsal markers) and `~/heir-kit` ("the PRINTED, sealed kit is the artifact; this was the source") | DOC:1137-1139 |

Deliberately kept:

- By `--uninstall` itself: "the service user, its home, $BIN, the backups in $BACKUP_DIR, and the home
  pointer $POINTER_PATH" (IS:238-239; header IS:81-84: "never the user, the home, the binary or the
  backups").
- By everything, "optional, and left alone by everything above": rustup (`~/.cargo`), age
  (`/usr/local/bin/age`, `age-keygen`), the apt packages, the operator's membership of the tape group
  (DOC:1141-1143).
- The tapes: "Tapes are not affected by any of this. A sealed volume is self-describing … `RESTORE.sh` off
  the tape restores it on a machine that has never seen tapectl" (DOC:1146-1148).

Mapping hint for `remove` vs `purge` **(inferred)**: layer 1 is what `remove` does; nothing in layers 2-7
is safe for an unattended `purge` except the pointer, the tmpfiles rule and `/run/tapectl`: the home holds
the only private keys, the backups may be the only catalog copy, and the ACLs and dotfiles live in the
user's data trees.

---

## 8. Facts most likely to surprise a designer

1. **No sudoers, no group, no user from the installer; and `tapectl-op` refuses nothing.** The only
   sudoers rule is a host prep script's `<operator> ALL=(tapectl) NOPASSWD: ALL` in
   `/etc/sudoers.d/tapectl-operator` (PREP:212-225), and it does not cover the priority raise, which needs
   root's sudo (OP:79-84).
2. **`/run/tapectl` is not the service's.** It is the invoking operator's 0700 directory for the shell
   harnesses' tape lock (FR:665-668, TL:43-74); the binary and units never use it. A package cannot know
   who the operator is, and a unit with `RuntimeDirectory=tapectl` would create the same path for the
   service user and remove it when the service stops **(inferred systemd behaviour)**.
3. **The upgrade never stops the timers**, and the catalog backup must be made by the OLD binary because
   every tapectl open migrates; the rollback is `db import` with the NEW binary first (FR:1683).
4. **The rehearsal gate lives outside the binary**: a marker named for the binary's sha256 in the
   operator's `~/.local/state/tapectl` (FR:1523, 2609). Nothing in `src/` reads it, so a package upgrade
   drops "a different binary is a different artifact" without a word; the Heir Kit's embedded tapectl goes
   stale the same way.
5. **The units as written are not package-ready**: the `.service` files carry `[Install]
   WantedBy=multi-user.target` though only timers are ever enabled; they point `Documentation=` at
   `/usr/share/doc/tapectl/…`, which nothing installs; every host fact is baked in by `sed`; and the
   script-installed copies in `/etc/systemd/system` and `/usr/local/bin` would shadow a package's.

Also worth knowing: two upgrade procedures already exist (FR `--upgrade` for the service-user layout,
QS:355-424 for the user-mode `tapectl setup` layout), and two unit families with the same names
(`contrib/systemd/` and `src/setup.rs:33-39`).

---

## 9. Not determined

- Whether `tapectl status --json` is strictly tape-free (assumed for a preinst use; its source was not
  read).
- Whether `audit` (`escrow_kit_stale`, FR:2301) notices a Heir Kit whose `tapectl-<version>` is older than
  the installed binary, or only a kit older than the last write.
- Whether `tapectl drill` (`src/cli/drill.rs`) can stand in for the lifecycle-suite rehearsal; not read.
- The dpkg, `dh_installsystemd`, tmpfiles and unit-search-path behaviours in sections 6 and 8 are from
  general knowledge, marked (inferred), and should be checked against Debian policy before being relied
  on.
- The bodies of the tests that name these scripts were not read beyond
  `tests/first_run_upgrade_records.rs:1-40`. By grep they are: `first_run_upgrade_records.rs`,
  `first_run_refusal_phrases.rs`, `first_run_profile.rs`, `first_run_volume_state.rs`,
  `scheduled_backup.rs`, `scheduled_drive_poll.rs`, `install_completions.rs`, `home_pointer.rs`,
  `ops_group.rs`, `script_tape_lock.rs`, `script_access_checks.rs`,
  `scripts_answer_the_host_question.rs`, `setup.rs`, `cli_smoke.rs`, `config_edit.rs`. Several read the
  scripts' text, so removing or moving a script breaks them.
- The group owner of a backup directory the installer creates (`install -d -m 0700 -o <svc>` with no
  `-g`) is presumed root's.
