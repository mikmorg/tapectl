# scripts/first-run.sh: the fresh-install path, inventoried

Source read: worktree `/home/mikmorg/git/tapectl/.claude/worktrees/r65` at `e8a6d140`.
Read in full: `scripts/first-run.sh` lines 1-1240 and 1690-3380, `scripts/lib/{install-values,drive-generation,volume-state,tape-lock}.sh`,
`contrib/hosts/home2.profile`, `contrib/hosts/vm-desk1-mhvtl.profile`, `contrib/tmpfiles.d/tapectl.conf`, and (because the fresh
path depends on it) `contrib/hosts/home2-prep.sh`. Skimmed only: the header of `scripts/install-systemd.sh`, a few lines of
`scripts/lifecycle-suite.sh`. Not read: the `--upgrade` body (lines 1242-1700), the Rust sources.

Citation form: a bare `:N` is `scripts/first-run.sh:N`. Other files are named. "(inferred)" marks what I concluded rather than read.

Vocabulary used below for "who runs it":

- **operator** = the account that invoked the script (never root in practice; the script has no root check of its own).
- **root** = `sudo CMD` from the operator's shell.
- **svc** = the service user, through the one seam `as_svc` = `sudo -u "$SVC_USER" -H CMD` (:424). `tc ARGS` = `as_svc "$TAPECTL" [--home "$EFFECTIVE_HOME"] ARGS`; `--home` is added only when `--home` or `TAPECTL_HOME_DIR` is in play (:575).
- With `--no-service-user` (or when `--user` equals `$USER`, :411) `SVC_MODE=0` and every "svc" action is the operator's own.

---

## 1. Command line

### 1.1 Options (parsed :300-351; help text :213-299)

| Option | Sets | Meaning | Default |
|---|---|---|---|
| `--home DIR` | `HOME_DIR` | A **throwaway** tapectl home (rehearsal). Suppresses every host-wide install: pointer, tmpfiles, ops group, timers (:71, :219-221, :438-441, :661-664, :2144-2146, :3256-3260). Wins over `--tapectl-home` (:378). | empty = the service user's `~/.tapectl` (`/var/lib/tapectl/.tapectl` for a new account; :219, :433) |
| `--tapectl-home DIR` | `TAPECTL_HOME_DIR` | The host's **installed** home when it is not `~svc/.tapectl` (ADR-0012 item 197). Passed to every command as `--home`, baked into units, `tapectl-op` and the pointer by step 14 (:72-75, :222-226, :3250). | empty |
| `--from N` | `FROM` | Start at step N, 0-14 (:227, :355-370). | 0 |
| `--to N` | `TO` | Stop after step N (:228). `hdr` exits 0 before the first step numbered above it (:470). | 99 = to the end (:186, :354) |
| `--upgrade` | `UPGRADE=1` | The other mode (out of scope here). | off |
| `--tapectl PATH` | `TAPECTL` | The binary to use. | PATH, then `target/release`, `target/debug`, `$CARGO_TARGET_DIR/{release,debug}` (:248, :1106-1114) |
| `--user NAME` | `SVC_USER` | The service user. | `tapectl` (:80, :249) |
| `--no-service-user` | `SVC_MODE=0` | Run tapectl as the operator: no account, no ACLs, `~/.tapectl` (:250). | service-user mode |
| `--auto` | `AUTO=1` | Take defaults for non-destructive prompts (:251). See 4.3. | off |
| `--device PATH` | `DEVICE` | Tape device by-id path; skips step 6's pick (:252). | asked |
| `--sg PATH` | `SG` | Matching `/dev/sgN` (:253). | derived from sysfs |
| `--generation GEN` | `DGEN` | The generation the DRIVE natively writes (:254). | derived from the INQUIRY product id, else asked |
| `--label L` | `LABEL`, `LABEL_FROM_FLAG=1` | First volume label (:255, :326). The flag form is also the consent word under `--auto` (:2952). | asked, offered `L6-0001` (:2648) |
| `--operator NAME` | `OPERATOR` | Operator name for `init` (:256). | `$USER` (:2021) |
| `--tenant NAME` | `TENANT` | First tenant (by-hand loop of step 11). | asked, offered `alice` (:2506) |
| `--unit-path DIR` | `UNIT_PATH` | First unit directory. | asked |
| `--location NAME` | `LOCATION` | Shelf location. | profile's first `LOCATIONS`, else asked, offered `home-rack` (:2393) |
| `--kit-out DIR` | `KIT_OUT`, `KIT_WORD=1` | Heir Kit output dir (:260, :331). | `~/heir-kit` (:2303) |
| `--barcode S` | `TEST_BARCODE`, `BARCODE_FROM_FLAG=1` | Step 12's TEST cartridge's medium serial; required for the rehearsal under `--auto` (:261-262, :332). | asked |
| `--backup-dir DIR` | `BACKUP_DIR` | Step 14's daily catalog backup target (:263-265). | none passed; the installer's own default `/var/backups/tapectl` (:84, :192, :3253) |
| `--profile FILE` / `--profile none` | `PROFILE` | Host defaults file, sourced before flags are parsed (:132-183, :266-272). | none |
| `--work-dir DIR` | `WORK_DIR` | Build lock and step-12 workspace (:273-274). | `/scratch` if it exists and is writable, else `${XDG_CACHE_HOME:-~/.cache}/tapectl` (:399-401) |
| `--staging DIR` | `STAGING_DIR` | Default offered for `staging.directory` in step 7 (:275). | config's value, else `/scratch/tapectl-staging`, else `<home>/staging` (:2098-2099) |
| `--tape-nice N` | `TAPE_NICE` | Step 13's self-renice and step 14's baked value (:276-277). | `-10` (:103); empty = never raise |
| `--tape-ionice ARGS` | `TAPE_IONICE` | ionice arguments (:278). | `-c2 -n0` (:107) |
| `--adopt-keys-from DIR` | `ADOPT_KEYS_FROM` | Steps 7 and 11 adopt `DIR/<name>.key` instead of minting (:279-281). | empty = mint |
| `--erase-label L` | `ERASE_LABEL` | Step 13 under `--auto`: consent to `cartridge erase` a sealed / other-layout tape whose File 0 label is L. **Flag only** (:282-285, :193-198). | empty = never erase under `--auto` |
| `--escrow-public-key KEY` | `ESCROW_PUBLIC_KEY` | Step 7 adopts KEY (`age1pq1...` or a `.pub` path) instead of minting (:286-288). | empty = ask |
| `--mint-escrow` | `MINT_ESCROW=1` | Step 7 under `--auto` may mint a NEW escrow identity. **Flag only**, never a profile (:289-291, :175, :191). | off |
| `--tar PATH` | `TAR_BIN` | The GNU tar the writer uses: floor-checked in step 2, first on PATH for step 4, written to `[tar] binary` in step 7 (:292-294). | `tar` on PATH (:409) |
| `--skip-build` | `SKIP_BUILD=1` | Do not build/install (:295). | off |
| `--skip-tests` | `SKIP_TESTS=1` | Skip step 4 (:296). | off |
| `-h`, `--help` | | Prints the header comment and the option list (:213-299); writes no log line (:150). | |

Refusals at parse time (exit 2, not `die`): unknown option (:349); `--profile` with no value (:141); `--from`/`--to` outside 0-14 (:365-368); `--from` after `--to` (:379); a profile variable not in `PROFILE_VARS` (:172-181); a run without `--profile` on a host with a recorded profile (:389-392); an install value step 14 would refuse (:457-460, see 4.9).

The script also remembers which flags were given, to print exact re-run commands: `GIVEN` (:304-307, for step 13's `again13`), `ALL_GIVEN` (:310-314, for step 7's escrow re-runs), `FWD_ARGS` (:203-212, for `--upgrade`'s children), `FR_CMD` (:1119-1120).

### 1.2 Environment variables read

| Variable | Where | Use |
|---|---|---|
| `HOME`, `USER` | throughout | The operator's home and name. `$USER` is trusted for the ops-group membership, the kit's final owner, `--operator`'s default (:795, :2021, :2155); the tape-lock directory deliberately uses `id -un` instead (:665-667). |
| `XDG_STATE_HOME` | :151, :386, :467 | State directory `${XDG_STATE_HOME:-$HOME/.local/state}/tapectl` (log, profile record, markers). |
| `XDG_CACHE_HOME` | :400 | `WORK_DIR` fallback. |
| `PATH` | :1840, :2605 | Prefixed with the tools directory for step 4 and step 12. |
| `CARGO_HOME`, `CARGO_TARGET_DIR` | :1054, :1062, :1111-1112 | Toolchain check, where the built binary is. `~/.cargo/env` is sourced at start (:1047). |
| `TAPECTL_INSTALL_BIN` | :408 | Test seam: where step 3 installs the binary. Default `/usr/local/bin/tapectl`. |
| `TAPECTL_HOME_POINTER` | :438-441 | The pointer file's path (test seam, and the only way a `--home` run gets a pointer). Default `/etc/tapectl/home`. |
| `TAPECTL_TMPFILES_DIR` | :658, :661 | Test seam: where the tmpfiles.d file goes. Default `/etc/tmpfiles.d`. |
| `TAPECTL_TAPE_LOCK` | scripts/lib/tape-lock.sh:41 | Test seam: the tape lock file. Default `/run/tapectl/tape.lock`. |
| `TAPECTL_UNIT_DIR`, `TAPECTL_COMPLETION_DIR`, `TAPECTL_MAN_DIR` | scripts/install-systemd.sh:109, :118-119 | The installer's seams (step 14 inherits them). |
| `FIRST_RUN_UPGRADE_CHILD` | :2307, :3266, :3270 | Set by `--upgrade` when it re-runs steps 9/12/14; changes step 9 (stale kit regenerated unasked) and step 14 (a declined/failed install is a `die`). |
| `TMUX`, `STY`, `SSH_CONNECTION` | :2670 | Step 13's "SSH outside tmux/screen" warning. |
| `TAPECTL_LOCAL_PROFILE` | contrib/hosts/home2.profile:64 | Read by the profile, not the script: the local override file. |

Variables the script sets for children: `TAPECTL_LIFECYCLE_OUT`, `TAPECTL_BIN` for the lifecycle suite (:2605); `HOME`, `TAPECTL_HOME_POINTER`, and `-u TAPECTL_HOME` for the ops-group check (:2195).

---

## 2. Profile variables

### 2.1 Mechanism

- A profile is a **bash file that is sourced** (`. "$PROFILE"`, :161) before the flags are parsed, so every flag overrides it (:132). It runs as the operator with the script's full shell; it may contain any code (home2's sources a second file and uses `$HOME`).
- The allowed names are `PROFILE_VARS` (:125-131). Enforcement: the set of shell variable names is taken before and after sourcing (`compgen -v`, :159, :171); every **new** name that is not in `PROFILE_VARS`, not `_`-prefixed and not `BASH_*` is refused by name, exit 2 (:166-181). `MINT_ESCROW` gets its own message (:175). Consequence (inferred from :159-171): a name that already existed before the profile (an environment variable, or the pre-declared `GIVEN`, `ALL_GIVEN`, `KIT_WORD`, :77) is not detected.
- State only a flag may set (`FROM`, `TO`, `UPGRADE`, `AUTO`, `SVC_MODE`, `LABEL_FROM_FLAG`, `BARCODE_FROM_FLAG`, `MINT_ESCROW`) is declared after the profile so that a profile setting it is "a new unknown name" (:66-70, :184-191).
- `ERASE_LABEL` is pre-declared (:111) so a profile may set it without being refused, but its value is moved to `PROFILE_ERASE_LABEL` and cleared (:198); step 13 only reports it as "not consent" (:3063).
- **The recorded profile** (ADR-0012 item 187): the profile's absolute path is written to `${XDG_STATE_HOME:-~/.local/state}/tapectl/profile` (:386, :484-490). A later run with no `--profile` on a host that has that record is refused, naming it and both ways on (`--profile <recorded>` or `--profile none`) (:389-392). `--profile none` runs with built-in defaults and leaves the record (:477-483). The record is per operator account, not per host (it lives in the operator's state directory).
- Every run's first log line records the arguments, the profile and `git describe --always --dirty`, before the profile is read, so a refused run is recorded too (:146-156).

### 2.2 The local override (home2.profile only)

`contrib/hosts/home2.profile:64-67`:

```
_local_profile="${TAPECTL_LOCAL_PROFILE:-$HOME/.config/tapectl/home2.local.profile}"
[ -f "$_local_profile" ] && . "$_local_profile"
unset _local_profile
```

- Purpose: keep the escrow **public** key out of git (item 50) and keep `git describe --dirty`, hence the binary's version, clean (home2.profile:30-37).
- It is sourced **mid-file**. Assignments above line 64 (`DEVICE`, `POST_WARNING_BYTES`, `OPERATOR`, `ESCROW_PUBLIC_KEY`, `STAGING_JOBS`, `VERIFY_INTERVAL_DAYS`, `CONTENDER_PROCESSES`, `TAPE_NICE`, `TAPE_IONICE`) can be overridden by the local file. Assignments below it (`SVC_HOME_WANT`, `TAPECTL_HOME_DIR`, `STAGING_DIR`, `BACKUP_DIR`, `TAR_BIN`, `WORK_DIR`, `KIT_OUT`, `TEST_BARCODE`, `LABEL`, `LOCATIONS`, `TENANTS`, `CONTENDER_UNITS`, `OPS_GROUP`; home2.profile:75-146) are set after it and win over the local file (inferred from the order of the file).
- The local file's names go through the same `PROFILE_VARS` check, because the check compares the whole shell before and after (:159-171). The `_` exemption exists for `_local_profile` (:163-165, :168).
- vm-desk1-mhvtl.profile has no local override.

### 2.3 The variables

Default column: the script's built-in. "home2" / "mhvtl" columns: what the two profiles set.

| Variable | Meaning | Built-in default | Step | home2 | mhvtl |
|---|---|---|---|---|---|
| `HOME_DIR` | Throwaway home (`--home`) | empty (:71) | all | not set | `/scratch/fr-home` |
| `TAPECTL_HOME_DIR` | Installed home outside `~svc/.tapectl` | empty (:72) | 5, 7, 14, every `tc` | `/srv/archive_meta/tapectl/home` | not set |
| `TAPECTL` | Binary path | resolved (:76) | 3 on | not set | `/scratch/fr-bin/tapectl` |
| `SKIP_BUILD`, `SKIP_TESTS` | Skip steps 3 / 4 | 0 (:79) | 3, 4 | not set | 1, 1 |
| `SVC_USER` | Service user | `tapectl` (:80) | 5 on | not set | not set |
| `SVC_HOME_WANT` | Home for a NEW service user; an existing user whose home differs is refused | `/var/lib/<user>` (:98, :1859) | 5 | `/srv/archive_meta/tapectl` | not set |
| `WORK_DIR` | Build lock, tools dir, rehearsal workspace | `/scratch` or `~/.cache/tapectl` (:87, :399-401) | 2, 3, 4, 12 | `$HOME/.cache/tapectl` | `/scratch/fr-work` |
| `TAR_BIN` | GNU tar to check, test with and write to `[tar] binary` | `tar` on PATH (:97) | 2, 4, 7, 12 | `/usr/local/bin/tar` | `/usr/bin/tar` |
| `DEVICE` | by-id tape path | asked (:78) | 6, 8, 12, 13 | `/dev/tape/by-id/scsi-HUJ808A5L4-nst` | `/dev/tape/by-id/scsi-XYZZY_A1-nst` |
| `SG` | sg node | sysfs (:78) | 6, 12 | not set ("do not pin /dev/sgN", home2.profile:10-11) | not set |
| `DGEN` | Drive generation | from INQUIRY | 8, 13 | not set | `LTO-8` |
| `OPERATOR` | Operator name | `$USER` | 7 | `mikmorg` | `mikmorg` |
| `ESCROW_PUBLIC_KEY` | Escrow public key to adopt | empty = ask; `--auto` refuses without `--mint-escrow` (:108-110) | 7 | `""` (set in the local profile once it exists) | not set |
| `ADOPT_KEYS_FROM` | Directory of `<tenant>.key` identities to adopt | empty = mint (:115-117) | 7, 11 | deliberately unset (home2.profile:69-71) | not set |
| `STAGING_DIR` | Default for `staging.directory` | see 1.1 | 7 | `/srv/acache/tapectl-staging` | `/scratch/fr-staging` |
| `STAGING_JOBS` | `[staging] jobs` | empty = leave config (:89) | 7 | `2` | not set |
| `VERIFY_INTERVAL_DAYS` | `[defaults] verify_interval_days` | empty = leave config (:90-91) | 7 | `365` | not set |
| `CONTENDER_PROCESSES` (array) | `[host_check] contender_processes`, the WHOLE list | unset = leave config (:92-93) | 7 | `(cargo rustc docker Runner.Worker java)` | not set |
| `OPS_GROUP` | Group that may read session logs | empty = none (:102) | 7 | `tapectl-ops` | not set |
| `KIT_OUT` | Heir Kit directory | `~/heir-kit` | 9, 13 | `$HOME/tapectl-heir-kit` | `/scratch/fr-kit` |
| `LOCATIONS` (array of `name\|description`) | Places; the first is where step 13 records tape 1 | `()` (:99) | 10, 13, 14 | `home2-rack`, `offsite` | `fr-rack`, `fr-offsite` |
| `LOCATION` | Single shelf name | empty | 10, 13 | not set | not set |
| `TENANTS` (array of `name\|description`) | Non-operator tenants | `()` (:100) | 11 | `parents`, `family` | `parents`, `family` |
| `TENANT`, `UNIT_PATH` | By-hand loop defaults | empty | 11 | not set | not set |
| `COLLECTIONS` (array of `name\|root\|tenant\|unit_depth`) | `[[collections]]` to configure and sync | `()` (:101) | 11 | none on purpose (item 204; home2.profile:129-133) | `keepsake\|/scratch/fr-src/keepsake\|family\|1` |
| `TEST_BARCODE` | Step 12's test cartridge serial: **a default only**, still typed (:2587-2589) | empty | 12 | `EW7VWMVKF6` | not set (given by `--barcode`) |
| `LABEL` | First volume label (a default; not consent) | `L6-0001` offered | 13, 14 | `L6-0001` | `L8-TEST` |
| `CONTENDER_UNITS` (array) | systemd units `host check` names | **unset = `homorg-db-suite.timer homorg-prune-target.timer`** (:118-120, :2743); declared, even `()`, replaces | 13 | `()` | `()` |
| `TAPE_NICE`, `TAPE_IONICE` | Priority raise | `-10`, `-c2 -n0` | 13, 14 | same | same |
| `BACKUP_DIR` | Daily backup target | empty (installer default `/var/backups/tapectl`) | 14 | `/srv/local_backup/tapectl` | `/scratch/fr-backups` |
| `POST_WARNING_BYTES` | The drive's `post_warning_bytes` | empty = step 8 only says what is lost (:94-96) | 8 | `99008M` | none on purpose (mhvtl.profile:43-49) |

Not profile variables although they are answers: the backend name (asked, default `lto6`, :2231), the unit name (:2526), tenant descriptions in the by-hand loop (:2507), the location description in the no-profile path (:2396). No flag sets them either.

---

## 3. The steps

### Before step 1 ("step 0", unnumbered)

Runs on every invocation, whatever `--from` says. All as the operator; no root.

1. Find `--profile` and `--help` in the arguments (:134-140).
2. `mkdir -p` the state directory; append the invocation line to `first-run.log` (:150-156).
3. Source the profile; refuse unknown names (:157-183).
4. Parse flags (:300-351); validate `--from`/`--to` (:355-379).
5. Refuse a profile-less run when a profile is recorded (:386-392).
6. Resolve `WORK_DIR` and `mkdir -p` it (:399-402). `BUILD_LOCK="$WORK_DIR/tapectl-build.lock"` (:403).
7. Turn service mode off when `SVC_USER` is the operator (:411). Compute `EFFECTIVE_HOME` (:433, :442).
8. `install_values_check`: every value step 14 would bake into units and `tapectl-op` is checked now, "before any step makes the home, the keys, the kit or a tape with it" (:443-460; rules in scripts/lib/install-values.sh). Not applied to a `--home` (:446-447, :450).
9. Record the profile path, or say why none is used (:476-491).
10. Source `lib/drive-generation.sh`, `lib/volume-state.sh`, `lib/tape-lock.sh` (:777-782) and `~/.cargo/env` if present (:1047).
11. Print the banner: repo, home, log, profile, work dir, tar, service user; note when the home is already initialised (:1096-1105).
12. **The escrow re-ask**: if `--from` is above 7 (or `--upgrade`) and this home's `escrow-not-confirmed` mark exists, ask for the word `written` before anything else; under `--auto`, `die` (:1167-1170, :1162-1166).

### Step 1 - Rust toolchain (:1704-1720)

Purpose: make sure rustup's pinned toolchain is what builds the crate.

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | If `rustup` is absent: ask "Install rustup now (official installer, default profile)?"; yes runs `curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs \| sh -s -- -y --no-modify-path`, then sources `~/.cargo/env`; no is `die "rustup is required"` | operator | :1709-1716 |
| 2 | `rustup show active-toolchain` in the repo (failure tolerated) | operator | :1717 |
| 3 | `toolchain_check`: `rustc --version` must equal the `channel` in `rust-toolchain.toml`, and `cargo` must live under `~/.cargo/bin` or `$CARGO_HOME/bin`; else `die` | operator | :1049-1055, :1718 |

- Creates: `~/.cargo`, `~/.rustup` (the rustup installer's own; not named in the script, inferred).
- Root: none. Question: one (`--auto` answers yes).
- Already done: `command -v rustup` (:1709).
- tapectl calls: none.

### Step 2 - Runtime tools (:1723-1812)

Purpose: the host has the tools the binary, the heir path and the test suite need; the writer's tar meets its floor.

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | Look for `mt sg_read_attr sg_logs sg_raw sg_modes sg_wr_mode setfacl getfacl setfattr getfattr gzip xz zstd python3 lsscsi`, and `tar` (or `TAR_BIN` executable, else `die`) | operator | :1728-1731 |
| 2 | If any is missing: ask "Run: sudo apt install tar mt-st sg3-utils acl attr gzip xz-utils zstd python3 lsscsi ?"; yes runs `sudo apt install -y ...`; no is `die` | root | :1732-1738 |
| 3 | `age_ok`: `age` AND `age-keygen` both on the operator's PATH, each `--version` at or above `AGE_FLOOR="1.3.0"` | operator | :1743-1765 |
| 4 | If not: ask "Install age v1.3.2 from the upstream GitHub release into /usr/local/bin now?". Yes: `curl -fsSL` `https://github.com/FiloSottile/age/releases/download/v1.3.2/age-v1.3.2-linux-amd64.tar.gz` into `mktemp -d`; `sha256sum -c` against `AGE_SHA256="cbe24006683f8eb669266162894b9a522a1af52f2665fbc63a4bb032ed26ac10"` (mismatch is `die`, "not installing it"); unpack | operator | :1771-1781 |
| 5 | `sudo install -m 0755 age age-keygen /usr/local/bin/` | root | :1782 |
| 6 | `hash -r`, re-check; `die` if PATH still finds an older copy first. Declining the install is `die` | operator | :1784-1789 |
| 7 | tar floor: `$TAR --version` must start `tar (GNU tar) ` (else `die`) and be at least 1.35 (else `die`, naming `--tar` and home2-prep.sh) | operator | :1795-1800 |
| 8 | ACL proof: in `mktemp -d "$WORK_DIR/tar-acl.XXXXXX"`, make file `f`, `setfacl -m u:1:r,g:2:r f`, run `$TAR --format=pax --numeric-owner --xattrs --acls --xattrs-exclude='system.posix_acl_*' -cf - f` and look for `user:1:r--`. No ACL entry = `die` (built without ACL support); an entry with a name = `die`. If the filesystem takes no ACL, a note and the check is skipped | operator | :1801-1810 |

- Creates: `/usr/local/bin/age`, `/usr/local/bin/age-keygen` (mode 0755, root's by `sudo install`); distro packages.
- The step "checks the tar it would use and never installs one" (:1726). The age download is hard-wired to `linux-amd64` (:1773).
- Already done: each tool's presence; `age_ok`.
- tapectl calls: none.

### Step 3 - Build tapectl (:1815-1831)

Purpose: build the release binary and install it where the service user can execute it.

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `--skip-build`: a note, nothing built | | :1817 |
| 2 | Ask "Build the release binary now (cargo build --release --locked; a few minutes)?" Yes: `toolchain_check`, then `flock -w 1200 -E 99 "$BUILD_LOCK" cargo build --release --locked` in the repo; failure (or lock timeout, exit 99) is `die` | operator | :1821-1822, :1058-1063 |
| 3 | Ask "Install it to $INSTALL_BIN (sudo)?" Yes: `sudo install -m 0755 "$TAPECTL" "$INSTALL_BIN"` (`/usr/local/bin/tapectl`, :408) | root | :1824 |
| 4 | **Outside the skip block, so it runs even under `--from 4..14`**: `resolve_tapectl`; `die "no tapectl binary found"` if none; `"$TAPECTL" --version` | operator | :1828-1831 |

- Creates: `target/release/tapectl`, `/usr/local/bin/tapectl` 0755, `$WORK_DIR/tapectl-build.lock`.
- Already done: **no detection**. Under `--auto` every run that reaches step 3 rebuilds and reinstalls unless `--skip-build`.
- Declining the build or the install is not a refusal; step 5 later dies if the service user cannot execute the binary (:1876).
- tapectl calls: `--version`.

### Step 4 - The ungated test suite (:1834-1842)

Purpose: prove "this machine's tar, filesystem and toolchain behave the way the suite expects" (:1838).

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `--skip-tests`: a note | | :1836 |
| 2 | Ask "Run cargo test now?" Yes: `toolchain_check`; `PATH="$(tar_path_prefix)$PATH" flock -w 1200 -E 99 "$BUILD_LOCK" cargo test </dev/null`; red is `die` | operator | :1840 |

- `tar_path_prefix` (:1034-1043) creates `$WORK_DIR/tapectl-tools/` and fills it with symlinks: `tar` to `TAR_BIN` (only when `TAR_BIN` is set), `age` and `age-keygen` to whatever PATH finds; the directory goes first on PATH so the suite and the rehearsal use production's tools.
- Root: none. Already done: no detection. tapectl calls: none.

### Step 5 - The service user (:1845-1893)

Purpose: a nologin system account owns keys, catalog and staging; every tapectl command from here runs as it.

`--no-service-user`: a note only (:1847).

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | If the user exists: say so. If `SVC_HOME_WANT` is set and differs from its home: `die` ("move it first (on home2: contrib/hosts/home2-prep.sh)") | operator | :1854-1857 |
| 2 | Else ask "Create system user $SVC_USER (home $SVC_HOME_NEW, shell nologin)?" (no is `die`, pointing at `--no-service-user`), then `sudo useradd --system --create-home --home-dir "$SVC_HOME_NEW" --shell /usr/sbin/nologin --comment "tapectl archival service" "$SVC_USER"` | root | :1859-1861 |
| 3 | The account's home must exist. `root_missing` (uses `sudo test -e`, :880-886). For an account that **existed already**, a missing home is `die` ("Is its filesystem mounted? Nothing was created"). Only for the account just made: `sudo mkdir -p "$SVC_HOME"`; `sudo chown "$SVC_USER" "$SVC_HOME"` | root | :1863-1874 |
| 4 | `as_svc id` must work, else `die "sudo -u ... failed"` | svc | :1875 |
| 5 | The binary must be executable by the service user, else `die` | svc | :1876 |
| 6 | If `--home` or `TAPECTL_HOME_DIR` names a home: when it is missing, only its **last component** is made (`sudo mkdir -- "$_hd"`; a missing parent is `die`, "Is its filesystem mounted?"); then `sudo chown "$SVC_USER" "$_hd"` (unconditional, also for an existing directory) | root | :1877-1887 |
| 7 | `compute_home`; `as_svc "$TAPECTL" --version` | svc | :1889-1890 |

- Creates: the system user (and whatever group `useradd --system` gives it: not stated in the script); its home at `SVC_HOME_WANT` or `/var/lib/<user>` (mode: useradd's, not stated); the tapectl home directory when named explicitly (mode: root's umask, not stated; owner the service user, group unchanged).
- Default tapectl home when nothing names one: `<service user's home>/.tapectl` (:433); it is created by `tapectl init` in step 7, not here.
- No sudoers file is written. The script assumes the operator may `sudo -u tapectl` (:1875). On home2 the passwordless rule comes from `contrib/hosts/home2-prep.sh:213-225`: `/etc/sudoers.d/tapectl-operator`, `<operator> ALL=(tapectl) NOPASSWD: ALL`, mode 0440 root:root, validated with `visudo -cf`.
- Already done: `id "$SVC_USER"` (:1854).
- tapectl calls: `--version` as svc.

### Step 6 - Find the tape drive, by serial (:1896-1953)

Purpose: fix the drive's stable by-id path, make sure the service user can open both nodes, install the tape-lock directory.

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `ls -l /dev/tape/by-id/`; `lsscsi -g` | operator | :1903-1904 |
| 2 | If `DEVICE` is empty, compute a default: drop every by-id link whose target an mhvtl (`*XYZZY*`) link also names; collapse the rest by target; a default only when exactly one real drive remains, preferring a non-`scsi-3*` (non-WWN) spelling. Ask "by-id path of the drive (...-nst, the non-rewinding node; the serial spelling, not the WWN)" | operator | :1905-1923 |
| 3 | `DEVICE` must exist, else `die`. `NST=readlink -f`; the sg node from `/sys/class/scsi_tape/<nstN>/device/scsi_generic/`; ask "matching SCSI-generic node (for health and MAM)" with that default; a wrong answer is asked again (not under `--auto`); a missing sg node is `die` | operator | :1924-1938 |
| 4 | Service mode: for each of the two nodes, if the service user is not in the node's group (and the group is not `root`): ask "sudo usermod -aG $g $SVC_USER ?" and run it | root | :1939-1946 |
| 5 | The service user must be able to read and write the tape node, else `die`; for the sg node only a note | svc | :1947-1948 |
| 6 | `as_svc mt -f "$DEVICE" status` (failure is a note) | svc | :1950 |
| 7 | `install_tape_lock_dir` (below) | root | :1952 |

`install_tape_lock_dir` (:659-686):

- Renders `contrib/tmpfiles.d/tapectl.conf`, replacing `@OPERATOR@` and `@OPERATOR_GROUP@` with **the invoking operator's** `id -un` / `id -gn` (:667-668). The one line it installs: `d /run/tapectl 0700 <operator> <operator group> -` (contrib/tmpfiles.d/tapectl.conf:12).
- If `/etc/tmpfiles.d/tapectl.conf` exists with those exact bytes: nothing to install. Otherwise show the diff, ask "Install $conf (sudo): /run/tapectl, the tape lock's directory, <operator>'s at mode 0700, made at every boot?" (no is `die`), then `sudo install -D -m 0644 <tmp> /etc/tmpfiles.d/tapectl.conf` (:669-682).
- Always: `sudo systemd-tmpfiles --create /etc/tmpfiles.d/tapectl.conf` (failure is `die`), then `tape_lock_check /run/tapectl/tape.lock` (:683-685).
- Under `--home` without `TAPECTL_TMPFILES_DIR`: nothing is installed, a note (:661-664).

- Creates: `/etc/tmpfiles.d/tapectl.conf` (0644, root); `/run/tapectl` (0700, the operator's); supplementary group membership of the service user in the drive nodes' group (`tape` on home2, per :738-739).
- Nothing is written to config here; the chosen `DEVICE` and `SG` live only in shell variables. Later steps re-derive them with `derive_nodes`, which dies "no device chosen - pass --device, or run with --from 6" when `DEVICE` is empty (:619-635).
- Already done: group membership test (:1942); byte comparison of the tmpfiles file (:669).
- tapectl calls: none.

### Step 7 - Initialise the tapectl home (:1956-2210)

Purpose: `tapectl init` (catalog, config, operator tenant, escrow identity), then the host's config values, the staging directory, and the ops group with its pointer.

**Branch A: the home is new** (no `<home>/tapectl.db` as seen by the service user, :1958).

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | Ask "operator name", default `${OPERATOR:-$USER}` | operator | :2021 |
| 2 | Escrow decision. `--mint-escrow` together with a key to adopt is `die` ("contradict each other ... Nothing was created"). With `ESCROW_PUBLIC_KEY`: adopt, a note. Else interactive: ask "existing post-quantum escrow PUBLIC key to adopt (a .pub path, as age-keygen -y writes it, or age1pq1...) - leave empty to mint a new one". Else `--auto` + `--mint-escrow`: mint. Else (`--auto` alone): `die` ("--auto never does unless told to ... Nothing was created") | operator | :2022-2034 |
| 3 | With `ADOPT_KEYS_FROM`: `adopt_key_for "$OPERATOR"` (the service user must be able to read `$ADOPT_KEYS_FROM/<operator>.key`; else `die` naming the chown/chmod to run, or that the file is missing: "a missing file must never quietly become a freshly minted key"); add `--operator-key FILE` | svc (+ `sudo -n test -e`) | :2037-2046, :828-841 |
| 4 | If anything is adopted: `tc --dry-run init --operator NAME [--escrow-public-key K] [--operator-key FILE]`; a refusal is `die` ("nothing was created") | svc | :2051-2055 |
| 5 | If the pointer file exists and names a directory that no longer exists: `sudo rm -f` it (init would refuse on it, #437) | root | :2058-2059 |
| 6 | "PAPER READY?" then ask "Run init now? (type y - Enter means no, nothing has been created)"; no is `die` | operator | :2060-2061 |
| 7 | When minting and not `--auto`: write `EFFECTIVE_HOME` into the mark file `<state>/escrow-not-confirmed` | operator | :2062, :1126 |
| 8 | `run_nolog tc init --operator NAME [--escrow-public-key K] [--operator-key FILE]`: output goes to the terminal only. On failure: remove the mark if no catalog was made, `die` | svc | :2063-2067 |
| 9 | When minted: under `--auto` a note "Write it down now ... (--auto does not wait for it)"; otherwise `escrow_on_paper 7` (the word `written`, see 4.4), then "Now clear it from this terminal's scrollback (in tmux: tmux clear-history)" | operator | :2071-2078 |

**Branch B: the home is already initialised** (:1958-2012).

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | "not re-running init". If the escrow mark is there: `escrow_asked_again 7` | | :1959-1960 |
| 2 | `ADOPT_KEYS_FROM` is ignored for the operator, with a note | | :1961 |
| 3 | Probe `tc config show`. If the config does not LOAD: print `tc config check` (first 20 lines). Under `--auto`: `die` (item 189: regenerating drops `[[backends.lto]]` and `[[collections]]`). Else ask "Back up config.toml and write a fresh default one?"; no is `die` | svc | :1972-1992, :2009-2011 |
| 4 | Yes: `as_svc cp config.toml config.toml.superseded-<YYYYmmdd-HHMMSS>`; `as_svc mktemp -d`; `as_svc "$TAPECTL" --home TMP --config TMP/config.toml init --no-escrow --operator config-template` (a throwaway home, to get the binary's own default config); copy it in; remove TMP; `tc config show` must now succeed | svc | :1993-2008 |

**Common tail (both branches), :2080-2209.**

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `tc config check` (advisory); `tc db fsck` (failure ignored) | svc | :2083-2084 |
| 2 | Read `[staging] directory` from config.toml **with sed**, as the service user | svc | :2088-2089 |
| 3 | Choose the default: the profile's `STAGING_DIR` when it differs ("the profile is the decision about this host", :2091-2093); when the current one is unset or unusable: `STAGING_DIR`, else `/scratch/tapectl-staging` if `/scratch` is writable (by the operator or by root: `sudo test -w /scratch`), else `<home>/staging`; print `df -h` free space of each candidate | operator, root | :2094-2101 |
| 4 | Ask "staging directory (needs space for a full tape's slices)" | operator | :2102 |
| 5 | If changed: `tc config set staging.directory DIR`, else `die` | svc | :2103-2108 |
| 6 | `staging_ready DIR` (:934-961): a directory whose **parent** is missing is `die` ("Is its filesystem mounted? Nothing was created: making the whole path would put staging on the filesystem below it"); a missing last component is made with `sudo mkdir -m 0700 -- DIR` and `sudo chown -- <svc> DIR`; an ancestor the service user cannot traverse is `die`, naming it and `sudo setfacl -m u:<svc>:x <ancestor>`; not a directory is `die`; not writable is `die`, naming `sudo setfacl -m u:<svc>:rwx DIR`. An existing directory is never chowned | root | :2109 |
| 7 | `as_svc df -h DIR` | svc | :2110 |
| 8 | `STAGING_JOBS` set: `tc config set staging.jobs N` | svc | :2112-2116 |
| 9 | `VERIFY_INTERVAL_DAYS` set: `tc config set defaults.verify_interval_days N` | svc | :2117-2121 |
| 10 | `CONTENDER_PROCESSES` declared and non-empty: `tc config set host_check.contender_processes '["a","b",...]'` | svc | :2122-2127 |
| 11 | `TAR_BIN` set: read `[tar] binary` with sed; if different `tc config set tar.binary PATH`; `tc config check` | svc | :2128-2137 |
| 12 | The ops group (below) | root, svc | :2138-2208 |

**The ops group** runs only when `OPS_GROUP` is set, service mode is on, and a pointer path applies (not under `--home` unless `TAPECTL_HOME_POINTER` is set; :2144-2147):

| # | Action | Who | Cite |
|---|---|---|---|
| a | If the group does not exist: ask "Create group $OPS_GROUP?", `sudo groupadd --system "$OPS_GROUP"`. If it still does not exist: a note, the rest is skipped | root | :2151-2154, :2205-2207 |
| b | For the service user and for `$USER`: if not a member, ask "sudo usermod -aG $OPS_GROUP $m ?" and run it | root | :2155-2157 |
| c | `tc config set ops.group "$OPS_GROUP"`, else `die`; `tc config check` (any tapectl command run as the service user then applies the modes: home 0710, `logs/` 2750 group-owned, each session log 0640, per the text at :2149) | svc | :2161-2166 |
| d | The pointer: `sudo install -d -m 0755 /etc/tapectl`; `printf '%s\n' "$EFFECTIVE_HOME" \| sudo tee /etc/tapectl/home`; `sudo chmod 0644` | root | :2169-2173 |
| e | For every directory above the home: read mode and group with `sudo stat`; unless "other" has x, or the group is the ops group with x, or an ACL already grants it: `sudo setfacl -m "g:$OPS_GROUP:x" DIR`, else `die` | root | :2179-2189 |
| f | Check as a member would run it: `sudo setpriv --reuid=<operator uid> --regid=<ops gid> --clear-groups env -u TAPECTL_HOME HOME=<operator home> TAPECTL_HOME_POINTER=<pointer> "$TAPECTL" status`; failure is a note | root then operator uid | :2190-2199 |
| g | If the operator is in the group but this shell is not (login predates it; tmux keeps its server's groups): a note with `sg $OPS_GROUP -c 'tapectl status'` | operator | :2200-2204 |

Summary for step 7:

- Creates: the tapectl home's contents (by `tapectl init`, as the service user; the script states the home is 0700 and config 0600, :421-423, and keys are 0600, :2042); `<state>/escrow-not-confirmed`; `config.toml.superseded-*`; the staging directory (0700, the service user's); the group `OPS_GROUP` (system); two group memberships; `/etc/tapectl/` (0755) and `/etc/tapectl/home` (0644, root's, one line: the home path); `g:<ops>:x` ACLs on the home's ancestors.
- Questions: operator name (`--operator`/`OPERATOR`); escrow key to adopt (`--escrow-public-key`/`ESCROW_PUBLIC_KEY`, `--mint-escrow`); "Run init now?"; the word `written`; regenerate config?; staging directory (`--staging`/`STAGING_DIR`); create group?; two usermods.
- Already done: `<home>/tapectl.db` exists (:1958). The tail is re-applied on every run: `staging.jobs`, `verify_interval_days`, `contender_processes`, `ops.group` are `config set` unconditionally; `staging.directory` and `tar.binary` only when different.
- tapectl calls: `config show`, `config check`, `init` (three forms, above), `db fsck`, `config set` x6 keys, `status`.

### Step 8 - Register the drive as a backend (:2213-2295)

Purpose: add the `[[backends.lto]]` table with the by-id path and the drive's own generation; set `post_warning_bytes`.

**Already there** (`grep '^\[\[backends.lto\]\]'` in config.toml as svc, :2216): print the table; `derive_nodes`; read the first `device_tape` with sed and compare its `readlink -f` to the chosen node, a note when they differ (naming `config set 'backends.lto[NAME].device_tape'`); `tc config check`; `drive_post_warning device "$NST"` (:2217-2224).

**New:**

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `derive_nodes`; `die` when no device | operator | :2226, :2230 |
| 2 | Ask "backend name", default `lto6` (no flag, no profile variable) | operator | :2231 |
| 3 | Drive model and vendor from `/sys/class/scsi_tape/<nstN>/device/{model,vendor}` (as svc), falling back to `sg_inq "$SG"`; `drive_generation_from_model` (IBM `ULT3580-TD<n>`/`HH<n>`, HP `Ultrium <n>-SCSI`; anything else returns nothing: "must make first-run ASK or DIE, never guess") | svc | :2244-2257; scripts/lib/drive-generation.sh:26-50 |
| 4 | Default chain: `--generation`, else the product id, else nothing; under `--auto` with nothing: `die` ("pass --generation LTO-n"). Ask "generation this DRIVE natively writes (LTO-5 ... LTO-9)"; empty is `die` | operator | :2262-2270 |
| 5 | Cross-check only: the loaded medium's density from `as_svc mt -f "$DEVICE" status`; notes, never changes `DGEN` (ADR-0010) | svc | :2272-2288 |
| 6 | `tc drive add --name "$BNAME" --device-tape "$DEVICE" --generation "$DGEN"` (no `device_sg`: derived through sysfs at every load, #431) | svc | :2289-2291 |
| 7 | `tc config check`; `drive_post_warning name "$BNAME"` | svc | :2292-2293 |

`drive_post_warning` (:996-1024): finds the drive in `tc config show --json` (parsed with python3, :966-977); reads `tc config get 'backends.lto[NAME].post_warning_bytes' --json` (:982-989). No profile value: a line saying so. Drive has none: `tc config set 'backends.lto[NAME].post_warning_bytes' VALUE`. Same value: said. **A different value is `die`: "this script never replaces a value the drive already has"** (:1022).

- Root: none. Creates: one table in config.toml.
- Questions: backend name; generation (`--generation`/`DGEN`).
- tapectl calls: `drive add`, `config check`, `config show --json`, `config get ... --json`, `config set`.

### Step 9 - The Heir Kit (:2298-2335)

Purpose: generate the kit before any data; tell the operator to print and seal it.

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | Ask "kit output directory", default `${KIT_OUT:-$HOME/heir-kit}` | operator | :2303 |
| 2 | If a kit exists (`COVER.txt`): ask "A kit already exists in $KIT_OUT - regenerate?" (`--auto`: yes). As an upgrade child, a kit without `tapectl-<this version>` is regenerated unasked | operator | :2304-2314 |
| 3 | `kit_dir_check` (:807-827) refuses (`die`): `/`; the operator's home or a directory above it; a directory that is or holds the tapectl home, the service user's home or the checkout; a directory the operator cannot list; a non-empty directory with no `COVER.txt`. Reason: the next two actions are a root `chown -R` of the whole tree | operator | :2315 |
| 4 | `kit_prepare` (:785-794): `mkdir -p DIR` as the operator; for each ancestor the service user cannot traverse, `sudo setfacl -m "u:$SVC_USER:x" ANCESTOR`; `sudo chown -R "$SVC_USER" DIR` | operator, root | :2316 |
| 5 | `tc key escrow-kit "$KIT_OUT"` | svc | :2319 |
| 6 | `kit_finish` (:795): `sudo chown -R "$USER" DIR`, whatever the kit command did | root | :2319 |
| 7 | A failed kit is `die` through `kit_failed` (names the pinned age v1.3.2, `--age-dir`, `--without-age`); `COVER.txt` must be readable by the operator, else `die` | | :2320-2322, :798-800 |
| 8 | Notes: print `COVER.txt` / `escrow-kit.html`; seal; two failure domains; refresh after each write session | | :2324-2325 |
| 9 | `find "$HOME" -maxdepth 2 -name COVER.txt`: every other kit found gets a note that its tapectl may not read newer tapes | operator | :2326-2334 |

- Creates: the kit directory and its eight files (`COVER.txt`, `escrow-kit.html`, `catalog.db.age`, `RESTORE.sh`, `tapectl-<version>`, `age`, `age-keygen`, `age-LICENSE`; listed in the text at :2301), finally the operator's; **`u:<svc>:x` ACLs on the kit directory's ancestors, typically the operator's home, which are never removed** (:788-792).
- The kit copies `age`/`age-keygen` only when each one's sha256 is the pin, "as `command -v` finds them on the PATH tapectl runs with (as the service user, the secure_path sudo gives it)" (:2301): a different PATH from the one step 2 checked.
- Already done: `COVER.txt` exists.
- tapectl calls: `key escrow-kit DIR`.

### Step 10 - A shelf location (:2364-2399)

Purpose: catalog rows for the places cartridges live; arm the two-places policy.

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `tc location list --json`, names parsed with python3 | svc | :2370-2373 |
| 2 | With profile `LOCATIONS`: for each `name\|description` not already present, `tc location add NAME [-d DESC]` | svc | :2374-2384 |
| 3 | If this run added one and there are at least two: `arm_two_places FIRST SECOND` (:2342-2362): read `tc config get defaults.copies_at --json`; if its `source` is `config.toml`, keep it; else `tc config set defaults.copies_at.<name> 1` for each (names outside `[A-Za-z0-9_-]` get a by-hand note instead) | svc | :2385-2389 |
| 4 | `LOCATION` defaults to the first profile location | | :2390 |
| 5 | Without `LOCATIONS`: ask "location name" (default `LOCATION`, else the first existing, else `home-rack`); if new, ask "description" (default "the rack next to the drive") and `tc location add NAME -d DESC` | operator, svc | :2393-2397 |

- Root: none. Already done: the name is in `location list`.
- tapectl calls: `location list --json`, `location add`, `config get defaults.copies_at --json`, `config set defaults.copies_at.NAME 1`.

### Step 11 - Tenants and units (:2402-2563)

Purpose: create tenants (minting or adopting keys), grant the service user read on the data by ACL, register units or collections.

**Profile path** (`TENANTS` or `COLLECTIONS` non-empty, :2427-2502):

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `tc tenant list --json` (count of non-operator tenants; names) | svc | :2421-2433 |
| 2 | With `ADOPT_KEYS_FROM`: every tenant still to be created must have its `.key` file, checked for all before the first is added (`adopt_key_for`, `die` otherwise) | svc | :2436-2441 |
| 3 | For each tenant not existing: adopt (`tc --dry-run tenant add NAME -d DESC --adopt-key FILE`, then the real one; either failing is `die`) or mint (`tc tenant add NAME -d DESC`, failing is `die`) | svc | :2442-2455 |
| 4 | For each collection `name\|root\|tenant\|depth` (depth default 1; malformed is `die`; root not a directory, as seen by the operator or root, is `die`): `grant_collection ROOT DEPTH` (below; refusal is `die`) | root | :2456-2461 |
| 5 | Read configured collection names from `tc config show --json`; if absent: `tc collection add NAME ROOT --tenant T --unit-depth D` (a refusal is `die`: "nothing was written") | svc | :2463-2478 |
| 6 | If any collection: `tc collection sync --dry-run`; ask "Register those units now (collection sync writes a .tapectl-unit.toml into each folder)?"; `tc collection sync --yes`. Exit 0 clean, 1 warnings (a note), 2 or more `die` | svc | :2485-2499 |
| 7 | Ask "Add more tenants or units by hand?" (`--auto`: no) | operator | :2501 |

**By-hand loop** (:2503-2550): ask "Add a tenant?" when some exist; ask tenant name (default `${TENANT:-alice}`) and description; `tenant add` (adopting when `ADOPT_KEYS_FROM/<name>.key` is readable, minting with a note otherwise); then loop: ask "directory to register as a unit for T (empty to finish)" (default `UNIT_PATH`), `grant_read DIR`, ask "unit name" (default `T/<basename>`), `tc unit init --tenant T --name N DIR`. If `unit init` fails and the directory already carries `.tapectl-unit.toml`: `tc config get discovery.watch_roots`, `tc config add discovery.watch_roots DIR`, `tc unit discover` (adopt instead of re-create, :2533-2542). Under `--auto` the loop runs at most once.

Then always: `tc tenant list`, `tc unit list` (:2551-2552), and a text block on `collection add` (:2553-2562).

The grants (service mode only):

- `grant_read PATH` (:844-857): if the service user already has r, w and x on PATH, nothing. Else ask "Grant $SVC_USER read access to $1 (setfacl)?" and, as root: `setfacl -m u:<svc>:x` on each ancestor it cannot traverse; `setfacl -R -m u:<svc>:rX PATH`; `setfacl -R -d -m u:<svc>:rX PATH` (default ACL, so later files inherit); `setfacl -m u:<svc>:rwX PATH` (the top directory only: the dotfile).
- `grant_collection ROOT DEPTH` (:862-876): the same shape, **asked every time** (no "already readable" short cut), and write goes on each unit folder: `sudo find ROOT -mindepth D -maxdepth D -type d -exec setfacl -m u:<svc>:rwX {} +`.

- Creates: tenant rows and key files in the home (by tapectl); ACLs across the whole data tree (access and default entries); `.tapectl-unit.toml` in each unit folder (by `unit init` / `collection sync`, as the service user); `[[collections]]` tables and `discovery.watch_roots` in config.toml.
- Already done: tenant name in `tenant list`; collection name in `config show --json`; `.tapectl-unit.toml` present.
- tapectl calls: `tenant list [--json]`, `tenant add` (with `--dry-run`, `-d`, `--adopt-key`), `config show --json`, `collection add --tenant --unit-depth`, `collection sync --dry-run`, `collection sync --yes`, `unit init --tenant --name`, `config get discovery.watch_roots`, `config add discovery.watch_roots`, `unit discover`, `unit list`.

### Step 12 - Rehearsal on a TEST cartridge (:2566-2615)

Purpose: run the lifecycle suite's "first year" with the **installed** binary on a cartridge that will be erased; required before the first production write (ADR-0012, 2026-09-23; :28-30, :2569).

It runs as the **operator**, not the service user, with throwaway homes under the work directory (:2571).

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `derive_nodes` | operator | :2573 |
| 2 | Skipped with a note when the `age` CLI is absent; skipped under `--auto` when no `TEST_BARCODE`; else ask "Run the first-year rehearsal on a TEST cartridge now?" (no = "skipped") | operator | :2574-2576, :2612 |
| 3 | `drive_poll_pause` (:699-715): if `tapectl-drive-poll.service` is running now, `die`; if `tapectl-drive-poll.timer` is active, ask "Stop tapectl-drive-poll.timer for the rehearsal (sudo; ...)?" (no is `die`), `sudo systemctl stop tapectl-drive-poll.timer`, set an EXIT trap that starts it again; re-check that no poll started meanwhile (`die`) | root | :2577 |
| 4 | If the operator cannot read and write both nodes: ask "sudo usermod -aG $DEVGRP $USER (takes effect at your next login)?"; not a member afterwards is `die`; the suite is then wrapped in `sg $DEVGRP -c` so this login gets the group now | root | :2578-2584 |
| 5 | `mam_preview` (:748-774): `sg_read_attr "$SG"` as the operator, or with `sudo` when the operator cannot open the node; a unit attention is read once more; "not ready" is `die` ("nothing was asked and nothing was erased"); output appended to the log | operator or root | :2586 |
| 6 | Ask "medium serial of the TEST cartridge in the drive, as printed above (it will be erased)", default `TEST_BARCODE`; empty is `die` | operator | :2587-2588 |
| 7 | `confirm_destructive "ERASE $TEST_BARCODE and run the rehearsal"`: the serial must be **typed**; under `--auto` it counts only when it came from `--barcode` (a profile's value does not). If refused, the step ends quietly without a rehearsal | operator | :2589 |
| 8 | `known_cartridge` (:1070-1093): `tc cartridge list --json`, then `tc cartridge info B --json` per row, against the **production** catalog; a serial matching any row's barcode, chip serial or operator serial is `die` ("Nothing was erased"); an unreadable catalog is `die` (fail-closed) | svc | :2590-2601 |
| 9 | Run, as the operator, in the repo: `PATH='<tools dir>:$PATH:/usr/sbin:/sbin' TAPECTL_LIFECYCLE_OUT='$WORK_DIR/tapectl-lifecycle' TAPECTL_BIN='$TAPECTL' bash scripts/lifecycle-suite.sh --scenario first-year --device '$DEVICE' --erase short --single-cartridge --i-will-lose-the-cartridge '$TEST_BARCODE'`; red is `die` | operator | :2602-2606 |
| 10 | Write the marker `<state>/rehearsal-ok-<first 16 hex of sha256(binary)>` containing `<UTC> <barcode> <tapectl --version>` | operator | :2608-2609 |
| 11 | Note: eject the test cartridge, load the production one | | :2610 |
| 12 | `drive_poll_resume`: `sudo systemctl start tapectl-drive-poll.timer` (also on any exit, through the trap) | root | :2613-2614, :718-726 |

- The step must NOT hold the tape lock: the suite takes it itself (:636-639).
- The suite needs `mtx` on PATH even on a real drive, hence `/usr/sbin:/sbin` (:2602-2604); `mtx` is not in step 2's package list (home2-prep.sh:171 installs it).
- Already done: nothing; the marker is read only by step 13.
- tapectl calls by the script: `cartridge list --json`, `cartridge info B --json`, `--version`. The suite itself is 4,888 lines of bash and was not read.

### Step 13 - The first production tape (:2617-3240)

Purpose: snapshot, stage, init, write with a full readback, move to the shelf, audit, regenerate the Heir Kit. Re-enterable after any interruption (#414).

Preamble:

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `tc catalog stats --json`; if volumes exist, ask "Write another tape now, or finish one an interrupted run left (same label)?"; no skips the step (`FROM=14`) | svc | :2633-2636 |
| 2 | The offered label (`LABEL` or `L6-0001`) is checked with `tc volume info L --json`; if that volume is sealed it is no default (:2648-2657); a catalog that cannot answer is `die` | svc | :2648-2657 |
| 3 | `derive_nodes` | | :2658 |
| 4 | The rehearsal marker for **this binary's hash** must exist: under `--auto` its absence is `die`; else ask "Write to a production cartridge WITHOUT a rehearsal on this binary?" (no is `die`) | operator | :2659-2666 |
| 5 | An SSH session outside tmux/screen: ask "Continue anyway?" (no is `die`; not asked under `--auto`) | operator | :2667-2673 |
| 6 | Location default: the profile's first, else the first row of `tc location list --json` | svc | :2674-2682 |
| 7 | `tape_lock`: take `/run/tapectl/tape.lock` on fd 9 (held to the end of the script); held by another is `die` | operator | :2683, :649 |
| 8 | `tc drive status --device D`, then `--json`: cartridge `empty` is `die` | svc | :2689-2698 |
| 9 | Ask "volume label" (`--label`/`LABEL`); when the default was sealed: asked with no default, five tries, then `die`; under `--auto` `die` | operator | :2699-2707 |
| 10 | `tc volume info LABEL --json` into `<state>/volume-info-LABEL.json`; state by `volume_step13_state` (scripts/lib/volume-state.sh:41-74): `absent`, `fresh`, `resume`, `live`, `planned`, `sealed`, `other`. Only the "volume not found" refusal reads as absent; any other failure is `die` | svc | :2711-2727 |
| 11 | `tape_raise_setup` (4.5) | root | :2728 |

By state (:2793-2835):

- `resume`: `quiet_host_check`; ask "Resume the interrupted write of LABEL on the cartridge in DEV?"; `tc volume resume LABEL --device DEV --yes --full-confirm [--move-to LOC]`; `copy_outcome`.
- `live`: `die` (another process is writing it). `planned`: `die`, naming `volume abort LABEL`. `other`: `die`; for a session aborted after its seal, with the two commands (`volume verify --full`, then `volume resume`).
- `sealed`: go to the post-write block.
- `absent` / `fresh`: the whole path below.

The write path (:2836-3132):

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | `tc unit list --json`; none: `tc collection status`, then `die` | svc | :2841-2848 |
| 2 | Ask "Snapshot EVERY unit above? (metadata only -- no archiving yet)" (no is `die`); `tc snapshot create U` per unit | svc | :2869-2873 |
| 3 | Ask "Stage them now? (runs tar + encryption, writes to staging)" (no is `die`) | operator | :2877 |
| 4 | Per unit: skip it only when `tc snapshot list --unit U --status created --json` is empty AND `tc stage list --status staged --json` names it (#283); the rest go to ONE `tc stage create U1 U2 ...` | svc | :2892-2938 |
| 5 | `tc stage list`; `tc volume plan` | svc | :2942-2948 |
| 6 | `quiet_host_check` (4.6) | svc | :2951 |
| 7 | `confirm_destructive "WRITE volume LABEL to the cartridge in DEV (...)"`: type the label; under `--auto` only when the label came from `--label` | operator | :2952 |
| 8 | `tc volume init LABEL --device DEV` (skipped when `fresh`). A refusal is routed by **the words in its output** (pinned by tests/first_run_refusal_phrases.rs): | svc | :2956-3099 |
| | "already exists": `tc volume list --json`; `initialized` continues, else `die` | | :2963-2972 |
| | "cannot tell which physical cartridge": `--auto` is `die`; ask the cartridge's barcode, ask its generation, `tc cartridge register --barcode B --generation G`, `tc volume init LABEL --device DEV --cartridge B` | | :2973-2994 |
| | "is not the drive device_tape", "no drive answers", "device_sg is not set": `die` with the remedy | | :2995-3011 |
| | "already carries a SEALED volume" / "holds a volume of another layout": this catalog's own volume ("Leave it as it is: eject it") is `die`; otherwise `tc cartridge erase --device DEV --dry-run`, again with `--json` to read `confirm_label`; under `--auto` only with `--erase-label` equal to it, else type it; `tc cartridge erase --device DEV --confirm-label WORD`; `tc volume init` again | | :3012-3080 |
| | "identifies a DIFFERENT volume" / "File 0 is EMPTY" / "is not provably blank": `--auto` is `die`; type the label; `tc volume init LABEL --device DEV --force` | | :3081-3092 |
| | anything else: `die` | | :3093-3098 |
| 9 | Read the cartridge binding from init's output with sed; tell the operator to write the label on the sticker | operator | :3100-3112 |
| 10 | `tc volume write LABEL --device DEV --yes --full-confirm [--move-to LOC]`; `copy_outcome` by exit status: 0 sealed and read back in full; 2, 3, 4, 5, 6, 75 and anything else each `die` with their own re-run text | svc | :3129-3131, :2768-2792 |

Post-write block (every surviving path, :3133-3239):

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | Only for `sealed`: `tc report verify-status --volume LABEL --json`; if no passed full readback is recorded (or it cannot be told): `tc volume verify LABEL --device DEV --full --json`; failure is classified by "wrong tape/cartridge" in stderr, then by the JSON's `quarantined` (yes / no / unknown), each a different `die` | svc | :3137-3219 |
| 2 | `tc volume move LABEL --to LOC` (failure ignored; "already at" after `--move-to`) | svc | :3224 |
| 3 | `tc audit` (exit ignored) | svc | :3228 |
| 4 | Ask "regenerate the heir kit into"; `kit_dir_check`, `kit_prepare`, `tc key escrow-kit DIR`, `kit_finish`; a failure is `die` | root, svc | :3229-3237 |
| 5 | "Reprint COVER.txt - the catalog inside it now knows this tape" | | :3238 |

- Creates: catalog rows; staged slices; the tape; work files in the operator's state directory (`volume-info-*.json/.err`, `host-check.out`, `stage-list-staged.json`, `snapshot-list-created.json`, `stage-create.out`, `volume-init-LABEL.out`, `cartridge-erase-dry-run.{out,json}`, `verify-status-LABEL.json`, `volume-verify-LABEL.{json,err}`; :2650-3169).
- Root: only the priority raise and the kit's chowns.
- Every "re-run" text is built by `again13` (:2623-2630) from the flags this run was given.

### Step 14 - Timers, the operator wrapper, what comes next (:3242-3380)

Purpose: hand everything to `scripts/install-systemd.sh`, then print the next actions. **It has no `skip_if`: it runs on every invocation that is not stopped by `--to`.**

| # | Action | Who | Cite |
|---|---|---|---|
| 1 | Build the arguments: `--tapectl "$TAPECTL" --tape-nice "$TAPE_NICE" --tape-ionice "$TAPE_IONICE"`, `--tapectl-home DIR` when an installed home is named, `--backup-dir DIR` **only when chosen** (#502), `--user <svc or operator>` | | :3247-3254 |
| 2 | Under `--home`: `bash scripts/install-systemd.sh --dry-run --tapectl-home "$HOME_DIR" ...` (the plan only) | operator | :3256-3260 |
| 3 | Else ask "Install the audit and backup timers and /usr/local/bin/tapectl-op now (sudo)?"; yes: `bash scripts/install-systemd.sh ARGS`. Failure or "no" is a note with the command to run by hand (a `die` as an upgrade child) | operator, root inside the installer | :3261-3272 |
| 4 | Read the state to choose the advice: `tc catalog stats --json`, `tc stage list --owing --json`, `tc status --json` (`units.under_copied`) | svc | :3286-3318 |
| 5 | Print the closing list: `status`, the wrapper, restore destinations, eject, the next tape (`next_label` bumps the trailing number), the timers, **copy the private keys off the machine** (`db backup /media/usb/tapectl.db --include-keys`), DR and install docs, "This script is resumable" | | :3359-3379 |

What the installer puts on the host (scripts/install-systemd.sh:9-40; the colleague has the detail): six units in `/etc/systemd/system`, three wrappers in `/usr/local/lib/tapectl/`, the backup directory (the service user's, 0700), `/usr/local/bin/tapectl-op`, `/etc/tapectl/home` (root, 0644), bash completions in `/usr/local/share/bash-completion/completions/`, man pages in `/usr/local/share/man/man1/`.

---

## 4. Cross-cutting machinery

### 4.1 Logging

- The log is the operator's: `${XDG_STATE_HOME:-~/.local/state}/tapectl/first-run.log`, "never inside the service user's home (which you cannot enter)" (:466-467).
- First line of every run: timestamp, the arguments (shell-quoted), the profile, `git describe --always --dirty` (:150-156). "the arguments carry no secret: keys are passed as paths or PUBLIC keys" (:146-147).
- What is written: only what goes through `run` / `run_capture*` (the command line, then its stdout and stderr through `tee -a`, :531-572), and explicit `log` lines (:475): the chip preview's command and output (:758-760), the `config get` for post_warning (:984), a refused test cartridge (:2598), the volume state (:2727), "operator chose to write on a host that was not quiet" (:2756).
- What is not written: the explanations, notes, `ok` and `die` messages, the questions and the answers typed (`ask`, `confirm`, `confirm_destructive` print to the terminal only, :505-529). A typed serial or label is in the log only as part of a later command line.
- **The escrow secret**: the real `init` is the one command run through `run_nolog` (:573-574), which logs `$ ... (output NOT logged)` and lets the output go to the terminal alone (:2063). The step says so: "This step's output is deliberately NOT written to the log" (:2019). The dry-run `init` before it goes through `run` and is logged (:2054); it creates nothing. `ADOPT_KEYS_FROM`: "Only the PATH is ever passed on or logged; tapectl reads the secret itself" (:832).
- `run_capture_json` keeps stdout out of the log so a `--json` capture stays parseable; stderr still goes to terminal and log (:546-559).
- The `--json` reads the script makes for itself (`tc ... --json | python3`) are not logged at all.

### 4.2 `--from`, `--to`

- `hdr N` sets `STEP` and exits 0 when N is above `--to` (:470). `skip_if` returns "skipped (--from N)" when `FROM > STEP` (:1025). Each step body is `skip_if || { ... }`.
- Exceptions: step 3's `resolve_tapectl` and `--version` are outside the block (:1828-1831); step 14 has no `skip_if` (:3243); step 13 sets `FROM=14` to skip itself when the operator declines another tape (:2636).
- There is **no state file of answers**. A later step started with `--from` gets its inputs from the profile, the flags, or by reading them back (config.toml, the catalog), or it asks again. `derive_nodes` exists for exactly this (:619-623).
- The only persisted facts are the ones in 4.10's table.

### 4.3 `--auto`

- `ask` takes the default **only when one exists** (:507); with an empty default it still reads `/dev/tty` (:508).
- `confirm` says yes (:514).
- `confirm_destructive` passes only when the caller says the word came from a command-line flag (`--barcode`, `--label`); a default or profile value "is never consent to erase" (:518-529).
- Explicit refusals under `--auto`: minting an escrow identity without `--mint-escrow` (:2033); regenerating an unloadable config (:1991); an unconfirmed escrow secret (:1164); no derivable drive generation (:2267); no rehearsal marker (:2664); a sealed default label (:2700); a cartridge with no readable serial (:2980); an erase without `--erase-label` (:3062-3066); a `--force` init (:3090).
- `--auto` proceeds on a host that is not quiet, with a note (:2754).

### 4.4 The "escrow secret not yet confirmed" state

- Mark file: `<state>/escrow-not-confirmed`, one line, the home's path (:1126). Written just before a **minting, interactive** init (:2062: not when adopting, not under `--auto`); removed when `written` is typed (:1158), or when init failed before it made the catalog (:2065).
- `escrow_unconfirmed`: the mark names this home AND the home's catalog exists (:1128-1131).
- `escrow_on_paper STEP` (:1145-1159): `confirm_destructive "Is it on paper, and the paper read back against the screen?" written`, up to five tries. After five: `die`. If the catalog records no write (`nothing_written`: python3 opens `tapectl.db` read-only as the service user and counts `writes`, "never by tapectl, whose first open of a catalog migrates it", :1132-1142), the remedy is to move the home aside and start again from step 5 (or 7); if writes exist, the text says to keep the home and its key files and write no more tapes from it (:1150-1154).
- A run that stopped in between (Ctrl-C, a dropped terminal) leaves the mark; the next run asks again, in step 7 (:1960) or before anything else when step 7 is skipped (:1168-1170). Under `--auto` that is `die` (:1164).
- Under `--auto --mint-escrow` there is no mark and no wait (:2062, :2073).

### 4.5 The tape priority raise

- `TAPE_NICE` (default -10) and `TAPE_IONICE` (default `-c2 -n0`) are validated before step 1 (scripts/lib/install-values.sh:82-115: nice an integer -20..19 or empty; ionice only `-c CLASS` and `-n LEVEL`).
- `tape_raise_setup` (:602-618), called once in step 13 (:2728): `sudo renice -n "$TAPE_NICE" -p $$` and `sudo ionice ARGS -p $$` on the script's own shell (`sudo -n` under `--auto`). Everything it starts afterwards inherits the priority across fork, exec and `sudo -u` ("checked on home2, 2026-10-14", :580-584). No sudo ticket is kept alive.
- It covers the resume, the verify, and also the non-tape commands of step 13 and step 14; "it cannot be undone" (:585-589). Step 12 runs before it, at normal priority (:590-591).
- A refusal by sudo is a note; the run continues at normal priority: "it is never a reason to fail a write" (:595-598, :616).
- Empty `TAPE_NICE`: never raise (:604).
- Step 14 hands the same two values to the installer, which bakes them into `tapectl-op` (`sudo nice -n N ionice ARGS runuser -u <svc> -- tapectl`) and the drive-poll unit (:3245, :3247).

### 4.6 Contenders and the quiet host

- `CONTENDER_PROCESSES` is written to `[host_check] contender_processes` in step 7 (:2122-2127); it replaces the built-in list (`cargo rustc docker Runner.Worker`, :92-93).
- `CONTENDER_UNITS` is passed per run in step 13 as `--systemd-unit U` arguments to `tc host check` (:2743-2745). **Unset means the dev VM's `homorg-db-suite.timer homorg-prune-target.timer`** (:2743); `declare -p` is used so that a declared-empty array counts as declared (:2740-2742).
- `quiet_host_check` (:2736-2758) loops: run `host check`; when it trips, explain, print `sudo systemctl stop <tripped units>` and the matching `start` (printed, **never run**), then ask "press Enter to check again ..., or type 'write' to proceed as it is"; `write` is logged.
- It runs just before the WRITE or RESUME confirmation (:2799, :2951). The write and resume are then given `--yes`, which answers the binary's own quiet-host question (:2803-2805, :3120-3125).
- Also in step 13: the tape lock (4.7) and the SSH-outside-tmux warning (:2670-2673).

### 4.7 The tape lock

- `/run/tapectl/tape.lock`, in a directory that must be the **caller's own**, not a link, not writable by group or others; the lock itself not a link (scripts/lib/tape-lock.sh:39-74). Each violation is the caller's `die`.
- Installed by step 6 through tmpfiles.d (see step 6). Taken by step 13 (:2683); never by step 12 (the suite takes it; a parent holding it would deadlock the child, :636-639).
- It is a lock between the operator's scripts. The directory is 0700 and the operator's, so the service user cannot enter it (inferred from the mode and owner at contrib/tmpfiles.d/tapectl.conf:12).

### 4.8 How the drive is resolved

- Always from `/dev/tape/by-id/...-nst`; `/dev/nstN` and `/dev/sgN` are never stored (:1899). `NST=readlink -f "$DEVICE"`; the sg node is the kernel's binding in sysfs (:626-633, :1925-1928).
- mhvtl drives are excluded from the default by link target, not by name (:1906-1915).
- config.toml gets `device_tape` = the by-id path and no `device_sg` (:2289-2291).
- The profile carries `DEVICE`; home2's says "do not pin /dev/sgN: a USB stick moved the numbering on this host" (home2.profile:10-12).
- The drive's generation comes from its INQUIRY product id through sysfs, never from the loaded cartridge (:2232-2257).

### 4.9 Values checked before step 1

`install_values_check` (scripts/lib/install-values.sh:117-147), called at :448-460 with the service user, its home, the binary path, the backup directory, the home(s) and the priority knobs. Refused: a home or backup directory that is relative, or holds whitespace, a quote, `%`, `|`, `&` or a backslash (they are substituted into units with sed and into `tapectl-op` as shell text); a user or binary path with whitespace, quotes, `%`, `\`, `$`, a backtick, `|`, `&`; a backup directory inside a tapectl home ("a backup on the disk that holds the original is not a backup").

### 4.10 Where state lives

| Path | Owner | Written by | Meaning |
|---|---|---|---|
| `<state>/first-run.log` | operator | every run | 4.1 |
| `<state>/profile` | operator | :486 | the recorded profile's path |
| `<state>/escrow-not-confirmed` | operator | :2062 | 4.4 |
| `<state>/rehearsal-ok-<sha16>` | operator | :2609 | a green rehearsal of that exact binary |
| `<state>/*.json`, `*.out`, `*.err` | operator | step 13 | captures the script reads back |
| `<state>/upgrade-<new>` | operator | `--upgrade` (:1177) | out of scope |
| `/etc/tapectl/home` | root 0644 | step 7 (:2171), step 14's installer | the home pointer |
| `/etc/tmpfiles.d/tapectl.conf` | root 0644 | step 6 (:680) | makes `/run/tapectl` at boot |
| `/run/tapectl/` | operator 0700 | tmpfiles | the tape lock's directory |
| `$WORK_DIR/tapectl-build.lock` | operator | :403 | build lock (shared with the dev VM's harnesses when `/scratch`) |
| `$WORK_DIR/tapectl-tools/` | operator | :1035 | symlinks: `tar`, `age`, `age-keygen` |
| `$WORK_DIR/tar-acl.XXXXXX` | operator | :1801 | temporary, removed |
| `$WORK_DIR/tapectl-lifecycle/` | operator | :2605 | the rehearsal's output and throwaway homes |

`<state>` is the operator's `${XDG_STATE_HOME:-~/.local/state}/tapectl`. Everything in it is per operator account: a second operator has no rehearsal marker, no recorded profile and no escrow mark.

### 4.11 The pointer file `/etc/tapectl/home`

- One line: the tapectl home's path. Lets an ops-group member run a plain `tapectl status` with no `--home` (:2167-2168). "tapectl ignores it as root and when the account has its own ~/.tapectl" (:2168).
- Written by step 7 **only with an ops group** (:2147, :2169-2173; "it is step 7's only with an ops group", :462-464), and by step 14's installer always (scripts/install-systemd.sh:504-509).
- A stale pointer (its directory gone) is removed before init, which would refuse on it (:2056-2059).
- Never written for a `--home` unless `TAPECTL_HOME_POINTER` names another file (:434-441, #543).
- Until step 14 has installed `tapectl-op`, every remedy the script prints for an installed home names `--home` explicitly (:462-465).

### 4.12 Throwaway homes

1. `--home DIR`: a rehearsal of the whole script. No pointer, no tmpfiles file, no ops group, the installer in `--dry-run`, no install-values check on it.
2. Step 12: the lifecycle suite's homes under `$WORK_DIR/tapectl-lifecycle` (`TAPECTL_LIFECYCLE_OUT`), as the operator, with `TAPECTL_BIN` = the installed binary. The production drive lock never sees them, which is why the drive poll is stopped (:687-692).
3. Step 7's config regeneration: `init --no-escrow --operator config-template` in a `mktemp -d` as the service user, to obtain the binary's default config.toml (:1995-2004).

### 4.13 Tools downloaded or built

| Tool | Source | Check | Lands in | Cite |
|---|---|---|---|---|
| rustup | `https://sh.rustup.rs` piped to `sh` | TLS only | `~/.cargo`, `~/.rustup` | :1712 |
| distro packages | `apt install -y tar mt-st sg3-utils acl attr gzip xz-utils zstd python3 lsscsi` | apt | system | :1737 |
| age v1.3.2 | GitHub release tarball, `linux-amd64` | sha256 `cbe24006...ac10` | `/usr/local/bin/age`, `/usr/local/bin/age-keygen`, 0755 | :1771-1782 |
| tapectl | `cargo build --release --locked` in the checkout | `rust-toolchain.toml` pin, `--locked` | `/usr/local/bin/tapectl`, 0755 | :1060, :1824 |
| GNU tar | **not by first-run.sh** ("checks ... and never installs one", :1726) | version and a real ACL proof | | :1792-1811 |

GNU tar 1.35 from source is `contrib/hosts/home2-prep.sh` part 7 (:176-210 of that file): `https://ftp.gnu.org/gnu/tar/tar-1.35.tar.xz`, sha256 `4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16`, unpacked and built in `~/.cache/tapectl`, `FORCE_UNSAFE_CONFIGURE=1 ./configure --prefix=/usr/local --with-posix-acls --with-xattrs --with-selinux=no`, `make`, `sudo make install`, giving `/usr/local/bin/tar`; then checked: version, `ldd` shows libacl, `/bin/tar` unchanged, the ACL proof. Build packages: `mtx build-essential libacl1-dev libattr1-dev gzip xz-utils zstd acl attr python3` (home2-prep.sh:171).

### 4.14 What home2-prep.sh does that the fresh path relies on

Run before first-run.sh on home2 (home2.profile:4-6), dry-run by default, `--apply` asks before each part (home2-prep.sh:30-33). It is host-specific (it refuses any other hostname, :79) but it holds five things a package or `setup` would have to absorb or drop:

- part 3: moves the service user's home off `/var` with `usermod -d ... -m`, after `setfacl -m u:tapectl:x /srv/archive_meta` (:134-150);
- part 4: `setfacl -m u:tapectl:x /srv/acache`; `install -d -o tapectl -g tapectl -m 0700 /srv/acache/tapectl-staging` (:158-161);
- part 5: `install -d -o tapectl -g tapectl -m 0700 /srv/local_backup/tapectl` (:165);
- part 7: the tar build (4.13);
- part 8: `/etc/sudoers.d/tapectl-operator` = `<operator> ALL=(tapectl) NOPASSWD: ALL`, 0440 root:root, because "the verify that follows a days-long write would otherwise sit at a password prompt nobody is there to answer" (:23-26, :213-225).

It requires the service user to exist first (:82), so the real order on home2 is: first-run step 5, then home2-prep, then first-run again.

---

## 5. Tables

### 5.1 What needs root

Every `sudo` as root in the fresh path. (`sudo -u <svc>` is listed last; it is not root, but it is a sudo right the operator must hold.)

| Step | Root action | Asked first? | Cite |
|---|---|---|---|
| 2 | `apt install -y` the ten packages | yes | :1737 |
| 2 | `install -m 0755 age age-keygen /usr/local/bin/` | yes | :1782 |
| 3 | `install -m 0755 tapectl /usr/local/bin/tapectl` | yes | :1824 |
| 5 | `useradd --system --create-home --home-dir H --shell /usr/sbin/nologin --comment ... USER` | yes | :1861 |
| 5 | `test -e` on paths the operator cannot see | no | :882 |
| 5 | `mkdir -p <svc home>`; `chown <svc> <svc home>` (new account only) | no | :1873 |
| 5 | `mkdir -- <tapectl home>`; `chown <svc> <tapectl home>` | no | :1884, :1886 |
| 6 | `usermod -aG <drive node's group> <svc>` (per node) | yes | :1944 |
| 6 | `install -D -m 0644 ... /etc/tmpfiles.d/tapectl.conf` | yes | :680 |
| 6 | `systemd-tmpfiles --create /etc/tmpfiles.d/tapectl.conf` | no | :683 |
| 7 | `test -e` an adopt-key file (`sudo -n`) | no | :836 |
| 7 | `test -d <pointer's target>`; `rm -f <stale pointer>` | no | :2059 |
| 7 | `test -w /scratch` | no | :2099 |
| 7 | `mkdir -m 0700 -- <staging>`; `chown -- <svc> <staging>` | no (a note) | :946-947 |
| 7 | `groupadd --system <ops group>` | yes | :2152 |
| 7 | `usermod -aG <ops group> <svc>` and `... <operator>` | yes, each | :2156 |
| 7 | `install -d -m 0755 /etc/tapectl`; `tee /etc/tapectl/home`; `chmod 0644` | no | :2170-2172 |
| 7 | `stat`, `getfacl -p`, `setfacl -m g:<ops>:x` on each ancestor of the home | no | :2181-2186 |
| 7 | `setpriv --reuid --regid --clear-groups env ... tapectl status` | no | :2194 |
| 9, 13 | `setfacl -m u:<svc>:x` on the kit directory's ancestors | no | :792 |
| 9, 13 | `chown -R <svc> <kit dir>`, then `chown -R <operator> <kit dir>` | no | :793, :795 |
| 11 | `test -d <collection root>` | no | :2460 |
| 11 | `setfacl -m u:<svc>:x` on ancestors; `setfacl -R -m u:<svc>:rX`; `setfacl -R -d -m u:<svc>:rX`; `setfacl -m u:<svc>:rwX` on the unit directory | yes | :852-855 |
| 11 | the same for a collection, plus `find ROOT -mindepth D -maxdepth D -type d -exec setfacl -m u:<svc>:rwX {} +` | yes | :871-874 |
| 12 | `systemctl stop tapectl-drive-poll.timer`, later `start` | yes (stop) | :709, :722 |
| 12 | `usermod -aG <drive group> <operator>` | yes | :2581 |
| 12 | `sg_read_attr <sg>` only when the operator cannot open the node | no | :754-759 |
| 13 | `renice -n N -p $$`; `ionice ARGS -p $$` | no (a note; `sudo -n` under `--auto`) | :609-611 |
| 14 | `scripts/install-systemd.sh` (units, wrappers, backup dir, `tapectl-op`, pointer, completions, man pages; `systemctl` enable/start inside it) | yes | :3261-3262 |
| 5-14 | `sudo -u <svc> -H ...` for every tapectl command and every read of the home | no | :424, :430 |
| (prep) | `/etc/sudoers.d/tapectl-operator`, the tar `make install`, `usermod -d -m`, the staging and backup directories | yes, per part | contrib/hosts/home2-prep.sh |

Steps 1, 4, 8 and 10 need no root at all.

### 5.2 What only a person can do

| When | Act | Why no flag or file may stand in | Cite |
|---|---|---|---|
| step 7 | Have paper ready; write the escrow secret down; read it back against the screen | The secret is printed once and stored nowhere | :2015, :2060, :2072 |
| step 7 | Type `written` | No flag supplies it; five tries, then the run stops. `--auto --mint-escrow` skips the wait altogether | :1147, :2073-2075 |
| step 7 | Clear the terminal's scrollback | A note only | :2076 |
| step 7 | Decide: mint a new escrow identity, or adopt an existing public key | "no command can replace a registered escrow identity later"; under `--auto` only `--mint-escrow` on the command line, never a profile | :2017, :2033, :175 |
| steps 6, 7, 12 | Log in again (or restart tmux) for a new group membership | Groups are fixed at login | :2149, :2203, :2581 |
| step 9, 13 | Print `COVER.txt`; put the handwritten secret in the same envelope; seal it tamper-evident; keep copies in two failure domains; reprint after each write | Physical | :2301, :2324-2325, :3238 |
| step 12 | Load a TEST cartridge the catalog has never seen | Physical | :2599 |
| step 12 | Type the test cartridge's medium serial | Erasing is never a default; under `--auto` only `--barcode` on the command line counts, a profile's `TEST_BARCODE` does not | :2589, :518-526 |
| step 12 to 13 | Eject the test cartridge, load the production one | Physical | :2610 |
| step 13 | Start the run inside tmux or screen | The script only warns | :2670-2673 |
| step 13 | Pause the host's contenders; or type `write` to go on regardless | The script prints the `systemctl stop` lines and never runs them | :2751-2756 |
| step 13 | Type the volume label to WRITE | Under `--auto` only `--label` on the command line counts | :2952 |
| step 13 | Type the File 0 label to ERASE a sealed or other-layout tape | Under `--auto` only `--erase-label`; "a word left in a profile is standing consent" | :3058-3069, :193-198 |
| step 13 | Type the label to `--force` over a foreign unsealed tape | Never under `--auto` | :3090-3091 |
| step 13 | Name a cartridge whose chip reports no serial | "that is their word"; never under `--auto` | :2974-2982 |
| step 13 | Write the label on the cartridge's sticker; put the tape on its shelf | Physical; the catalog only records it | :3109, :3364 |
| any root step | Type the sudo password | | :608 |
| after | Copy the private keys off the machine (`db backup ... --include-keys`) | "neither the daily copy nor the heir kit holds one" | :3370-3373 |
| after an abandoned escrow | Move the home aside and start again | No command replaces an escrow identity | :1152 |

---

## 6. What looks hard to move

Grouped by where it would have to go. Each item says what the script does today and why it resists the move.

### 6.1 Into a package's maintainer scripts

1. **Anything that asks.** A postinst must run unattended. Of the fourteen steps only parts of 5 (the account), 6 (the tmpfiles file) and 14 (units, wrapper, completions, man pages) are question-free in principle; today even those are gated by a confirm (:1860, :676, :3261).
2. **"Never create a missing parent."** Steps 5 and 7 refuse to create the service user's home, the tapectl home or the staging directory when a parent is missing, because that is most likely an unmounted filesystem and creating it would put keys or staging on the filesystem below (:1864-1874, :1879-1885, :930-947). A package that ships `/var/lib/tapectl` or a unit with `StateDirectory=` creates the path unconditionally. On home2 the home is `/srv/archive_meta/tapectl/home` on a LUKS volume and `/var` is 95% full (home2.profile:73-81), so the standard path is the wrong disk there and the guard is the thing that keeps a second, empty home from appearing after a reboot.
3. **The service user's home is a host decision** (`SVC_HOME_WANT`), and an existing account whose home differs is refused, not moved (:1855-1857). A postinst `adduser --system --home /var/lib/tapectl` fixes it at install time, before any profile is read.
4. **Downloads.** Step 2 downloads age v1.3.2 from GitHub; Debian 13 and Ubuntu 26.04 ship 1.2.1, which cannot read the post-quantum keys (:1739-1742), so `Depends: age (>= 1.3)` cannot be satisfied there. The package must carry the pinned pair. Two PATHs are in play: step 2 checks the operator's PATH, the Heir Kit looks on the service user's sudo `secure_path` and accepts only the pinned sha256 (:2301, :799).
5. **GNU tar 1.35 with ACL support.** `Depends: tar (>= 1.35)` holds on Debian 13 / Ubuntu 24.04 and later; home2 is Debian 10 with tar 1.30 (home2.profile:2, :99-102) and gets its tar from a source build. And the version is not the proof: "a tar built without libacl prints the same version and writes no ACL at all" (home2-prep.sh:178-179), so the real ACL proof of step 2 (:1801-1810) has to survive somewhere (a `setup` check, or `config check`).
6. **Group membership for the drive.** Step 6 reads the drive node's actual group with `stat` and adds the service user to it (:1940-1946). A postinst can add the user to `tape`, but the node's group is a host fact (mhvtl's nodes, udev rules), and with no drive attached at install time there is nothing to read.
7. **The tape-lock directory belongs to the invoking operator** (`id -un`, :667), not to a fixed account. A package cannot know who that is. Either the lock's owner changes (the service user or a group), or the tmpfiles line stays a `setup` product. `tape_lock_check` currently requires `-O` (caller owns the directory) and no group write (scripts/lib/tape-lock.sh:60-69), so a group-owned directory needs that rule rewritten.
8. **The sudoers question.** The whole operating model is "the operator drives a nologin account through sudo" and nothing in first-run.sh installs the right to do so; home2 got `/etc/sudoers.d/tapectl-operator` from the prep script. A package that ships `tapectl-op` has to decide whether it also ships a sudoers drop-in, and for which operator (a group would be the packaged answer).
9. **Values baked into units and the wrapper with sed** (user, home, backup directory, binary path, nice/ionice), which is why `install-values.sh` refuses whole character classes. A package with fixed paths removes most of it, but the backup directory and the priority knobs remain host choices (drop-ins or an EnvironmentFile are the packaged shape; today a re-run of the installer rewrites the unit).
10. **Step 14 is also re-run on upgrade** and reports which `Environment=` lines it would drop (scripts/install-systemd.sh:47-50). Package-owned unit files in `/usr/lib/systemd/system` change that contract: host settings must already be in drop-ins.

### 6.2 Into a Rust `setup` command

1. **Three identities in one run.** The script is the operator and borrows root and the service user per command. A `setup` binary is one process: run as root it must drop to the service user for `init` and every catalog write (or files in the home end up root-owned), and it loses `$USER` (only `SUDO_USER` remains) for the things that are the operator's: ops-group membership (:2155), the kit's final owner (:795), the tape-lock directory's owner (:667), the drive-group membership for the rehearsal (:2581). Run as the service user it can do none of the root actions in table 5.1.
2. **"Can the service user reach this?" is asked as the service user**, with bash's builtin `test`, because `/usr/bin/test` on Ubuntu 26.04 is uutils and ignores supplementary groups and ACLs (#617; :425-430). `svc_reach` walks a path from `/` down as that account to name the first directory that stops it (:889-908). In Rust this is a real seteuid/setgroups (or a forked child) and `faccessat`, with freshly read groups, not a check from root, which can reach everything.
3. **New group membership inside the same run.** Step 12 wraps the suite in `sg GROUP -c` because the login predates the membership (:2583); step 7 detects a shell that lacks the group it was just given (:2200-2204). A long-lived setup process has the same stale-groups problem for itself.
4. **Step 12 is not code in the binary.** It is `scripts/lifecycle-suite.sh` (4,888 lines of bash, with python3 and `mtx`) run from the repository checkout against the installed binary. A packaged host has no checkout. Either the suite ships in the package, or the rehearsal becomes a subcommand. The rule it enforces is per binary hash (:2609, :2662: "a different binary is a different artifact", :28-30), so every package upgrade invalidates the marker by design, and the marker today lives in one operator's home.
5. **Steps 1, 3 and 4 disappear with a prebuilt binary, and one of their purposes goes with them**: step 4 "proves this machine's tar, filesystem and toolchain behave the way the suite expects" (:1838). Nothing else in the fresh path tests the host's filesystem ACL/xattr behaviour except step 2's single-file tar proof.
6. **The escrow moment.** One command's output must reach the terminal and nothing else (`run_nolog`, :2063), then the process must block on a typed word, and a run killed in between must be recognised next time (the mark file, 4.4). In the binary this collides with the session log's INFO tee (the secret must never pass through it) and needs a durable "minted, not confirmed" state that survives the process. Today's mark is in the operator's state directory, so it does not follow the home; a host-wide design should put it with the home, where the service user (not root, not the operator) can write it.
7. **Reading a catalog without migrating it.** `nothing_written` uses python3's sqlite3 read-only because "tapectl's first open of a catalog migrates it" (:1132-1134). A `setup` that inspects an existing home has to be able to open the catalog without applying migrations.
8. **The kit hand-over.** `key escrow-kit` runs as the service user and chmods its directory 0700, but the kit is the operator's to print, so the script chowns the tree to the service user and back with root, behind five refusals that exist only because of those `chown -R`s (:783-827). It also leaves `u:<svc>:x` on the operator's home. A setup that writes the kit somewhere the service user owns and copies it out would drop all of that; it changes where the operator finds the kit (`KIT_OUT`, re-used by step 13 and by `--upgrade`).
9. **Recursive ACLs over the data.** Step 11 runs `setfacl -R` (access and default entries) over whole source trees and a `find -exec setfacl` on unit folders, as root, after one yes (:852-855, :871-874). It is slow on a large tree, changes user data's metadata, and is refused quietly on a filesystem without ACL support. `collection add` already prints the setfacl lines it needs (item 206, :2470-2473); whether `setup` applies them or only prints them is a design decision, not a port.
10. **Refusals routed by message text.** Step 13 greps `volume init`'s output for eight phrases (:2963-3098) and config.toml is read with sed in steps 7 and 8 (:2089, :2131, :2219). In Rust these become typed errors and config reads, which is better, but the behaviour is pinned today by tests that run the script (`tests/first_run_refusal_phrases.rs`, `first_run_volume_state.rs`, `first_run_profile.rs` at 2,109 lines, `first_run_pq.rs`, `first_run_adopt.rs`, `first_run_step2_tools.rs`, `script_tape_lock.rs`) and by two mhvtl harnesses that drive it (`scripts/first-run-reentry-mhvtl.sh`, `scripts/upgrade-mhvtl.sh`). Each carries a rule that has to be re-proved against the new command.
11. **The profile is a program.** It is sourced bash with arrays, `$HOME` expansion and a nested local file. The properties to keep in a declarative answers file: unknown keys refused by name (#506); consent that only the command line may give (`--mint-escrow`, `--erase-label`, the typed serial and label: items 188, #469); the recorded-profile refusal (item 187); a way to keep the escrow public key out of git (item 50); arrays of `name|description` and `name|root|tenant|depth`; the "unset versus empty" distinction of `CONTENDER_UNITS` (:2740-2743), whose unset default is two unit names from the dev VM.
12. **The only memory is the profile.** There is no answers file: a device, staging directory, kit directory or location typed at a prompt is not stored for the next step-wise run; later steps re-read config.toml and the catalog or ask again (4.2). A guided `setup` that is resumable needs either the same discipline (derive everything from config and catalog) or a state file, and the kit directory and the backup directory are the two answers that live in neither today.
13. **Stopping and restarting a systemd timer around a long operation**, with a guarantee on every exit path (the EXIT trap, :711, :716-726), and refusing while the poll service is mid-run (:702, :713-714).
14. **The priority raise is trivial as root and impossible otherwise.** Today the operator's shell is reniced through sudo and everything inherits it (4.5). A setup run as root can set its own priority before dropping privileges; one run as the service user cannot, and would need `tapectl-op`'s route (`sudo nice ... runuser`).
15. **Step 13 is an operation, not an installation.** It runs for hours to days, wants tmux, takes the tape lock, loops on host load, and has seven re-entry states. Step 14's own closing text already says the write by hand is the path that works in every state and that step 13 "stops at one that is neither" staged nor new (:3306-3357). Whether `setup` ends at step 11 (or 12) and the first tape is an ordinary `collection run` / `volume write` is the largest scoping question in the move.
16. **`--no-service-user` and `--home` are a second and third mode** used by the test suites and the mhvtl harnesses, with five path seams (`TAPECTL_INSTALL_BIN`, `TAPECTL_UNIT_DIR`, `TAPECTL_TMPFILES_DIR`, `TAPECTL_HOME_POINTER`, `TAPECTL_TAPE_LOCK`). A system-mode-only `setup` still needs a way to be exercised against a throwaway root, or those tests lose their subject.
17. **The pointer's meaning changes.** `/etc/tapectl/home` exists because the home is found through `$HOME/.tapectl` and members of the ops group have a different `$HOME`; tapectl ignores it as root and prefers an account's own `~/.tapectl` (:2168), and the installer refuses a `~/.tapectl` beside a `TAPECTL_HOME_DIR` (:222-226). With `/var/lib/tapectl` as a fixed path, existing hosts (home2's home is elsewhere) still need the lookup order to resolve to their home, or a move.
18. **Small behaviours that are easy to lose**: step 8 never replaces a `post_warning_bytes` the drive already has (:1022); step 10 arms `copies_at` only when this run added the places and config.toml names none (:2347, :2387); step 7 removes a stale pointer before init (:2059); step 7 regenerates an unloadable config only interactively and keeps the old one (:1991-1993); step 12 refuses a cartridge the production catalog knows, fail-closed (:2590-2600); step 13 offers no default label once that label is sealed (:2648-2657); step 14 passes `--backup-dir` only when someone chose it (#502, :3251-3253); `--auto` still blocks on a prompt that has no default (:507-508).

---

## 7. Not determined

- The owner group and mode of what `tapectl init` creates in the home (keys/, logs/, config.toml): the script only states them in prose (0700 home, 0600 config and keys; with an ops group 0710 / 2750 / 0640). The Rust source was not read.
- The mode and group `useradd --system --create-home` gives the service user's home; the script sets neither.
- What `scripts/lifecycle-suite.sh --scenario first-year` does in detail, and exactly which of its files land under `$WORK_DIR/tapectl-lifecycle`.
- The body of `scripts/install-systemd.sh` beyond its header (the colleague's scope): in particular how it creates the backup directory and enables the timers.
- Whether any current test covers `install_tape_lock_dir`'s diff-and-replace branch (:672-675).
