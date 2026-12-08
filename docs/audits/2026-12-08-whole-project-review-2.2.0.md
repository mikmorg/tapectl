# Whole-project review of 2.2.0 — 2026-12-08

**Asked for:** "Do another complete review of this code, project design, for bugs, gaps, UX,
simplifications, etc", by the CTO on 2026-12-08. Master `183241be`, the `v2.2.0` tag: every key
post-quantum (ADR-0012 items 336-338). Nothing is installed on home2 yet; its fresh start on
2.2.0 (`docs/handoff.md`) and then the drill (#548) are the operator's next acts.

**What this is.** The last whole review (`2026-11-26-pragmatic-design-and-defect-review.md`,
#610) read the 2.0.0 candidate. About 43,000 lines have landed since: 2.0.1, 2.1.0, 2.1.1 and
2.2.0. This review reads them, walks the operator's fresh start with real binaries, and goes
where the last review's §10 ("Not reached") said it did not. It fixes nothing in the code,
moves no pin and changes no ruling. Its decisions for the CTO are in §9, numbered RV-1 to RV-6
so they cannot be confused with RD-1 to RD-9 (items 313-321) or D1 to D22.

**Method.** Seven finders, one lens each, read-only on `183241be`, under the rules of §11. Each
was told what the earlier reviews and items 300-338 already hold, and the known 2.2.0
residuals.

| Lens | Asks |
|---|---|
| pq | the post-quantum delta, v2.1.1..v2.2.0, read by nobody but its author |
| delta | everything else since `fd583f03`: `src/destructive/` (R3), unretire, the erase's cost, staging, log pages, and whether #613's deferrals were built |
| heir | RESTORE.sh, File 1, RECOVERY.md and the Heir Kit as they stand, and the last review's unread parts |
| ux | the operator's fresh start, walked with real binaries in throwaway homes |
| simplify | what can go, measured |
| atomic | the last review's §10: crash points and damaged input in the files it did not reach |
| proof | do the tests prove what they say; are the docs still true after 2.2.0 |

The finders were meant to run the released 2.2.0 asset. It cannot open a catalog on this VM
(§2), so the ux and pq lenses ran the `be6ebfd4` debug build the 2.2.0 chain used, whose
`src/`, `Cargo.toml`, `Cargo.lock` and `build.rs` are identical to the tag's. No cargo ran, no
tape device was touched, and every home was a throwaway with `HOME` pointed into it.

The coordinator re-ran the probe of §2 (and the same probe on the 2.1.1, 2.0.0 and 1.9.2
assets), read the plain kit's sheet for the asset's URL, and read the cited lines of every
medium (ATOMIC-1, DELTA-2, HEIR-1, HEIR-2, HEIR-3, HEIR-4) and of the SIMPLIFY-1 and HEIR-8
lows. "CONFIRMED" below means a probe showed it; "TRACED" means read and not run.
The finders' reports, condensed by the coordinator with every citation kept, are comments on
#631, this review's tracking issue.

## 1. The result

- **One finding blocks the fresh start as written, and it is not in the code.** Every release
  asset since at least 1.9.2 dies with SIGILL on a CPU without AVX at the first command that
  opens a catalog. home2's CPU, a Westmere Xeon L5640, has no AVX, and so has vm-desk1's. The
  handoff puts that asset into the Heir Kit as "the program to try first" (§2). home2's own
  tapectl is built from source on home2 and is not affected.
- **Six mediums** (§3):
  - two in the retire family, where a tape tapectl erased can come back as a counted copy;
  - three on the heir's path: a mistyped key reported as tape damage, a kit on a FAT stick that
    runs nothing, and a full destination reported as damage;
  - one in the heir's texts: "unknown identity type" blamed on an old age when the key is
    mistyped.
- **Three of the six change on-tape bytes** (HEIR-1, HEIR-3 and HEIR-4: RESTORE.sh, File 1,
  RECOVERY.md), so each is a pin move and the CTO's. home2's fresh start writes the present texts onto its production tapes,
  for good (RV-2).
- **Everything the last review deferred was built.** A-2/LC-1 (the floor re-read after the
  prompt), DI-2, DI-5 and DI-8, items 310/315, 316, 326 and 334 are in the code. The heir
  lens re-checked the last review's heir findings against the current script, and none has
  regressed.
- **The post-quantum write path held under every probe.** The ceiling of 41 recipients is
  enforced at all three encrypt sites, before staging starts and before the drive is touched.
  No path hands age a classic key beside post-quantum ones. Old tapes still read. The paper
  key round-trips exactly, and no fixed-size header read is exceeded. The worst header,
  64,113 bytes, fits the 65,536 the attest reads.
- **The size is tests.** `src/` is 54% in-module tests, 31% production code and 13%
  production comments. Copied code is 2-3% of production. Little became dead with items 336
  and 337. About 1,500 lines can go at low risk (§7).

## 2. Blocking the fresh start: the release asset and the Heir Kit

**REL-1 (medium, bin (a), CONFIRMED; DELTA-1, UX-1 and pq's OUT-1, found by three lenses).**

**The probe.** `tapectl-2.2.0-x86_64-linux-musl` (sha256 checked against `SHA256SUMS`), in a
throwaway home on vm-desk1, whose vCPU is "Westmere E56xx/L56xx/X56xx" with no `avx` flag:

- `init --operator op --no-escrow` → `Illegal instruction`, exit 132. The run leaves a half
  home behind (`config.toml`, `keys/`, `staging/`, no `tapectl.db`).
- `tenant list`, `db fsck`, `status`, `config check` and `key list` on a home with a catalog
  also exit 132.
- `--version`, `--help`, `completions` and `status` on a home with no catalog pass.
- dmesg gives `trap invalid opcode … in tapectl[c17018,…]`, and offset `0xc17018` is
  `c5 f9 ef c0  vpxor %xmm0,%xmm0,%xmm0`, a VEX (AVX) instruction.
- The coordinator ran the same `init` on the v2.1.1, v2.0.0 and v1.9.2 assets: each exits 132.
  This is not a 2.2.0 regression: none of the four assets tested runs on a CPU without AVX.

**Where it comes from (a CONCERN).** The instruction sits in a C function (`endbr64`, beside a
`vmovdqa %ymm0` store), and its shape is `sqlite3MutexInit`'s. The binary's `.comment` section
names `GCC: (Ubuntu 15.2.0-16ubuntu1)`, the runner's compiler. vm-desk1 has the same compiler
and version, and here it emits SSE, not AVX, for the same kind of code. So something in the
runner's build adds an AVX target: its environment, or a `cc` flag a crate's build script
passes. The run's log is no longer available. A verbose build in CI, or a rebuild with
`CFLAGS_x86_64_unknown_linux_musl=-march=x86-64` checked on vm-desk1, would settle it.

**Why nothing caught it.**
- `release.yml` proves the asset only by its static ELF type and `--version`, which never
  opens SQLite. The runner has AVX in any case.
- `key escrow-kit --static-binary` checks the same two things.
- The static musl builds that did run on home2 were built on vm-desk1, where the C baseline
  is `x86-64`.

**Where it bites.**
- `docs/handoff.md:240-245` (Finish) tells the operator to add the release's static build to
  the new kit with `key escrow-kit … --static-binary FILE`.
- The sheets name that file first, "the tapectl program to try first … runs on a different
  Linux" (`src/crypto/escrow_kit.rs:20`).
- `docs/keys-and-recovery.md:507` says it "runs on any Linux on x86_64 machines".
- A kit made by the handoff carries a program that dies on the production machine's CPU
  class, and the drill would find it only if it tried the program there.
- **A kit made without the flag bites too** (CONFIRMED on the plain kit the ux lens made). Its
  sheet says the static build "needs none [of the libraries]. It is not in this kit; download it
  from `https://github.com/mikmorg/tapectl/releases/download/v2.2.0/tapectl-2.2.0-x86_64-linux-musl`"
  (`COVER.txt:282-287`, from `static_asset_url`, `escrow_kit.rs:28-29`). So every 2.2.0 kit sends
  an heir on a CPU without AVX to that asset. That makes replacing the v2.2.0 asset a real
  question if home2's fresh start stays on 2.2.0 (RV-1).

**Severity.** RESTORE.sh with the stock tools, and the kit's own `tapectl-2.2.0` (built on
home2), still restore. So no heir is left without a way. Medium: the operator and the heir are
told something false at a decision point.

**Remedy.**
- *Now, a handoff change:* do not add `--static-binary` to home2's kit until an asset is shown
  to run on home2, and `keys-and-recovery.md:507` stops saying "any Linux on x86_64".
- *In the next release:*
  - build the C at a baseline target in `release.yml`;
  - make the job prove the asset by opening a catalog on a CPU without AVX (vm-desk1 is one,
    and `qemu-x86_64 -cpu Westmere` is another);
  - make `key escrow-kit --static-binary` open a catalog in a temporary home, not just run
    `--version`.

**The two other kit findings in the fresh start's path (bin (a), doc and kit):**

- **UX-3 (low, TRACED).** `handoff.md:159-161` says step 9's kit carries "this release's static
  binary". Step 9 passes no `--static-binary` (`first-run.sh:2106`, and step 13 at `:2934`),
  and the handoff's own Finish says so.
- **UX-4 (low-medium, CONFIRMED).** The handoff says to answer yes when step 9 finds the old
  1.9.2 kit in `~/tapectl-heir-kit`.
  - The regeneration leaves `tapectl-1.9.2`, `tapectl-1.9.2-x86_64-linux-musl` and
    `RECOVERY-old.txt` beside the 2.2.0 kit, without a word. Finish then says to copy "the
    binaries on the media".
  - It also overwrites the old kit's `COVER.txt` and `catalog.db.age`, against
    `handoff.md:87-88` ("old … kits stay until the old tapes are erased").
  - A kit regenerated without `--static-binary` keeps an earlier static file, while its sheet
    says "It is not in this kit" (`COVER.txt:285`). `--without-age` already removes stale age
    files "so the folder holds what its sheet says"; nothing does that for `tapectl-*`.
  - Remedy: handoff step 3 moves the old kit aside (`mv ~/tapectl-heir-kit
    ~/tapectl-heir-kit-1.9.2`, destroyed at the tidy), and the kit removes or names any
    `tapectl-*` file it did not write.

**For the drill (#548): HEIR-2** (§3) means the drill should run the kit from its real medium,
on a desktop that mounts it as an heir's would, not from `~/tapectl-heir-kit`.

## 3. Mediums

### The retire family: an erased tape counted again

**ATOMIC-1 / DELTA-3 (a design point whose cost is a copy counted that is not one, bin (b),
TRACED; found by two lenses, read by the coordinator).**

**The state.** `volume retire V` commits (V is `retired`; its cartridge goes `pending_erase`
when V was its last live volume). Then `cartridge erase` writes the tape but never reaches its
record step. There are four ways:

- the erase fails part-way: `EraseIncomplete`, "may be partly erased, and nothing was recorded"
  (`src/volume/erase.rs:1218-1232`);
- the reopen, the readback or the chip re-read disagrees: `EraseInconclusive`
  (`:1236-1244`, `verify_after` `:1337-1390`);
- the record itself fails and only warns (`:1296-1328`);
- the process dies between `:1218` and `:1284`.

**The command.** `volume unretire V` refuses only in these cases
(`src/destructive/volume.rs:276-440`):
- the volume is `erased`;
- its mount is closed;
- an `erased` cartridge event follows the retirement (`:386-393`);
- the cartridge is `available` or `retired_permanent`.

None holds here. So V goes back to `sealed` and the cartridge to `in_use`. `cartridge unretire`
on a `retired_permanent` cartridge checks for no erase at all
(`src/destructive/cartridge.rs:711-760`, `:953-1000`).

**The outcome.** V counts in `audit`, the copy floor and the release gates, though its File 0
is a filemark or the tape is partly blank. The retire floor would then let the operator give
up the last real copy, and staging held for that version could be released.

**Why a design point.** Item 327's reading says "An erase the catalog never recorded leaves
the volume returnable". It was written for an erase done outside tapectl. Here tapectl ran the
erase, and its own contact journal holds the evidence: a `cartridge_contacts` row with
operation `cartridge erase` and the chip's cartridge id, opened before the tape is written
(`src/tape/contact.rs:683-722`).

**Remedy (amends item 327's reading).** Both unretires refuse when a `cartridge erase` contact
on that cartridge opened after the retirement and no `erased` event answers it. The refusal
names `cartridge erase` (to finish) or `volume verify V` (to prove the tape whole). No byte on
tape changes.

**DELTA-2 (medium, bin (b), TRACED; read by the coordinator).** `cartridge unretire` takes no
volume session lock. Its only `acquire_volume*` calls are retire's and mark-erased's
(`cartridge.rs:302`, `:567`). `apply_unretire` is a bare `unchecked_transaction` (`:809`).

**The state.** Cartridge C is `retired_permanent`, and its volume V is `retired`. The operator
runs `cartridge erase C`, which is allowed.
1. The erase's cross-check finds V given up (`erase.rs:900`), takes V's lock (`:919`), and
   waits at the typed label.
2. In another terminal, `cartridge unretire C` restates C and V, finds them unchanged, and puts
   V back to `sealed`.
3. The label is typed and the tape is erased.
4. The record's restate of C now fails, and `WarnAfterTheErase` drops the whole record
   transaction (`:1287-1330`), V's move to `erased` with it.

**The outcome.** V is `sealed`, condition `ok` and counted, on a blank tape. The warning's
remedy, "run `cartridge erase` again", now refuses V as live (`:900-911`).

**A narrower window.** The erase reads `is_given_up` (`:900`) before it takes the lock (`:919`)
and never again, so a `volume unretire` that commits between the two does the same.

**DOC.** `docs/adr/0019-*.md:131-133` says "a command that changes a volume's status takes that
volume's session lock". That is false for `cartridge unretire`.

**Remedy.** `plan_unretire` takes `acquire_volume_to_change` on each mounted volume, as retire
and mark-erased do, and the erase re-reads `is_given_up` after its lock loop.

### The heir's path

**HEIR-1 / PQ-1 (medium, bin (b), CONFIRMED with the real age 1.3.2 on the recorded 2.2.0
tape's envelopes; read by the coordinator).** A `--key` file age cannot parse makes RESTORE.sh
call every envelope DAMAGED and send the heir to "another copy".

**The cause.** RESTORE.sh treats anything age says other than "not a recipient" as damage
found after a key matched (#578's rule, `RESTORE.sh:461-467`, `:1633-1643`, `:1689-1692`). But
age reads the key file before any envelope. `require_key_files` checks only that the file
exists (`:430-435`).

**What age 1.3.2 says for each miscopy.**
- The secret typed in lowercase, `PQ1` or `PQ-I` for `PQ-1`, or a leading space: `unknown
  identity type`.
- One data character miscopied: `invalid checksum`.
- One data character in lowercase: `mixed case`.
- The public half given as the key: `apparent recipient found`.
- An empty file: `no identities found`.

One bad file among several `--key`s spoils them all, and the same key fails on every copy the
heir then tries.

**A trigger new in 2.2.0.** `PQ_TAPE` is set only from File 0's or the seal's `requires`
(`:1049-1056`). With both unreadable (DI-1's supported path), `check_age` never runs (`:1073`).
apt's age 1.2.1 then fails on the post-quantum key file, and that goes down the same DAMAGED
path.

**Remedy (moves RESTORE.sh's pin).**
- Classify age's key-file errors (`failed to read "<key>"`) as a fault in the named file, and
  stop once, naming the file, age's words and `age --version`.
- Or check, before the tape is read, that each key file has an `AGE-SECRET-KEY-` line in
  capitals.
- Set `PQ_TAPE=1` when a key file holds `AGE-SECRET-KEY-PQ-1`.
- Add a malformed-key heir test. None exists.

**HEIR-4 / PQ-2 / UX-2 (medium, bin (b) for docs, CONFIRMED; found by three lenses).** "Unknown
identity type means your age is older than 1.3" is false for the miscopies above.

**Where it is said.**
- File 1's hand recipe (`src/volume/layout.rs:2386-2390`): "read nothing into the failure".
- RECOVERY.md (`:3341-3343`): "The key and the slice are not at fault".
- `RESTORE.sh:1091`.
- `docs/keys-and-recovery.md:1349` and `docs/troubleshooting.md:3097-3099`.

File 1 at `layout.rs:963-966` gets it right: check the version, then the key.

**The outcome.** The guide sends an heir with the right age to replace it.

**Remedy.** "An age older than 1.3, or the key line not typed as the paper shows it: in
capitals, starting `AGE-SECRET-KEY-PQ-1`". This moves the File 1 and RECOVERY.md pins; the
docs need no pin.

**HEIR-2 (medium, bin (b); (a) if the drill must prove the kit's medium; CONFIRMED).** The kit
on a FAT stick, mounted by udisks2 as a desktop does, runs nothing.

**The probe.** A loop-mounted FAT image with udisks2's built-in options (which include
`showexec`):
- the kit's `chmod 0755` (`escrow_kit.rs:656-660`, `heir_age.rs:312`) returns success, and the
  files stay 0644;
- `./RESTORE.sh` fails, Permission denied, exit 126;
- `PATH="$KIT:$PATH" command -v age` finds another age.

**What the heir meets.**
- The sheet's check, that `command -v age-keygen` "must print the kit's folder", prints
  `/usr/bin/age-keygen` (1.2.1) or nothing, with no next step.
- Run as `bash RESTORE.sh`, the age refusal says to put the newer age first on PATH, which the
  heir did.

**Why the operator never sees it.** A manual `mount`, as on home2, shows every file 0755. Most
sticks of 32 GB or less are FAT32.

**Remedy.** The sheet says to copy the kit to local disk and `chmod 755` the programs (or run
`bash RESTORE.sh`), and `key escrow-kit` reads each mode back and warns when 0755 did not
stick. No pin.

**HEIR-3 (medium, bin (b) for the script, (c) for File 1; the under-count CONFIRMED, the
outcome TRACED and read by the coordinator).** A destination that fills is reported as damage
to repair "from another copy".

**The under-count.**
- RESTORE.sh's space check sums the regular-file sizes in the table (`:3286`, `:3737`).
- File 1 calls that "the room to have … nothing to guess" (`layout.rs:1116-1120`, `:1150`).
- On ext4, 2,000 files of 100 bytes count as 200,000 bytes and take 8,036 KiB.

**What happens when it fills.**
- tar fails with "No space left on device".
- `tar.err` is never tested with `is_full_text` after a unit's tar. Its four call sites read
  dd's, the envelope's and the slice feeder's errors (`:632`, `:697`, `:1638`, `:2485`).
- The summary says "RESTORE INCOMPLETE … restore them from another copy" (`:4050-4052`).

**Against File 1.** File 1 promises that RESTORE.sh "names a full disk when it happens"
(`layout.rs:1139`). If the damaged-file list itself cannot be written, `die_io` (`:3114`) calls
the destination "the work directory" and suggests `--work`.

**Remedy (moves the pins).**
- Test `tar.err` with `is_full_text` after each tar.
- Give `die_io` the destination's own words: free space and run the same command again, since
  the list makes it a continuation.
- Add a small-file allowance to File 1's sizing.

## 4. Lows

**tapectl:**
- **DELTA-4** (c). `cartridge retire` then `volume retire` on the same volume logs
  `retired → retired`, and after `cartridge unretire` the volume can return by neither command
  (`destructive/volume.rs:133-151`, `:309`, `:330-333`; `cartridge.rs:953-960`).
- **DELTA-5** (c, CONCERN). A log-page response longer than its header declares is kept and
  decoded whole (`src/tape/log_pages.rs:349-405`). home2's first real contact settles it:
  `length(raw) == u16(raw[2..4]) + 4` in the journal.
- **ATOMIC-2** (c, arithmetic CONFIRMED). DI-11 was built for the seal's file list only.
  - The seal's `file_count` and File 0's pointers are still truncating casts
    (`format.rs:445`, `:1045-1047`). A crafted seal stating `file_count = 4294967308` parses as
    12 and passes S1/S4.
  - The front-index pointer is cast `as u32` unchecked (`rebuild.rs:971`, `:2331`;
    `raw.rs:220`). That ends in an error, not a wrong verdict.
- **SIMPLIFY-1** (b, read by the coordinator). `volume compact-read`, and step 1 of `volume
  compact`, read a whole volume into staging with no space check (`write.rs:8756-8800`).
  `read-slices` has #474's `check_recovery_read_space` (`:8297`, `:8508`), and so does
  rewrite's preflight (`rewrite.rs:785`). The two readers have drifted apart (S2).
- **SIMPLIFY-2** (c, CONCERN). Eighteen `.map_err(|_| …NotFound)` sites report any catalog
  read error as "not found", against `write.rs:1071-1073`'s own rule.
- **PQ-3** (b, CONFIRMED). `setup --dry-run --escrow-public-key <X25519 .pub>` prints "would
  adopt" (`setup.rs:1347-1349`). The real run refuses only after making the home and minting
  the operator's keys (`:1287-1302`, `cli/key.rs:878`). `init` parses first (`main.rs:754`).
- **PQ-4** (c). Plain `first-run.sh` over a 2.0 or 2.1 install installs 2.2.0 with no version
  check (`first-run.sh:1655-1661`), then dies at step 9 with text about age. `--upgrade`
  refuses, as item 337 rules. No 2.x home exists anywhere.
- **PQ-5** (c). `volume resume` counts today's active keys against 41, though its envelopes
  are already sealed (`write.rs:3134-3142`, `:3420`). A key added since gives a false
  "would be sealed to 42".
- **PQ-6** (c, CONFIRMED). `first-run.sh`'s `sort -V` refuses an age printing `1.3` or
  `1.3.0~rc1`, which setup and RESTORE.sh accept. Go age prints the full `v1.3.x`.
- **UX-5** (b, CONFIRMED). `status` says "next: nothing to do" on a home with no drive,
  location or unit, and on `setup`'s half-made home with no operator keys or escrow, where
  `audit` is also clean. With units staged and no drive, it suggests a `volume write` that
  refuses (`src/cli/status.rs:524-589`). On home2 it will say "nothing to do" between handoff
  steps 5 and 6.
- **UX-7** (b, CONFIRMED). `init` prints the escrow secret as one ungrouped line, while the box
  takes it in rows of 20/20/18. It prints the 1,959-character public key on stdout and again
  on stderr. `key list`'s "Fingerprint" is the key itself, not the sheet's sha256
  FINGERPRINT.
- **UX-8** (b). The escrow refusal says replacing it "is a deliberate, separate act", but no
  command replaces an escrow (ADR-0005, #139).
- **UX-9** (b). `unit init` on a unit's own folder says "nested unit detected … inside existing
  unit … at <the same path>".
- **UX-10** (b). `key import` of a secret-key file says "invalid public key … does not start
  with age1", and does not name `age-keygen -y`. `--alias alice` is stored as `family-alice`
  without a word.
- **UX-11** (b). The help for `setup`/`init --escrow-public-key` and `key import` still says
  "age1…".
- **UX-15** (c). `setup --yes` builds the catalog and staging, then stops at a missing
  `--device`. Its dry run prints "no drive is attached at <--device>" while listing four
  drives.
- **UX-17** (c). `drill record` records the service user's age and tar, not those the drill
  ran with.

**The heir's path:**
- **HEIR-5** (c). `RESTORE.sh:1089` says the kit's age is "beside this RESTORE.sh", which is
  false for the tape's copy. `require_tools`' "missing: age" names neither 1.3 nor the kit.
- **HEIR-6** (c, CONCERN). mawk 1.3.3, which Debian 10 ships and File 1 names, has no
  `[[:cntrl:]]`, so `vis()`/`show()` (`:4108-4157`) and the canonical map (`:3688`) may pass raw
  control bytes. A host with mawk 1.3.3 settles it.
- **HEIR-7** (c). The kit's age is linux-amd64 only (`heir_age.rs:57-71`), and the sheet does
  not say so.
- **HEIR-8** (c, read by the coordinator). `bad=$(awk …) || bad=""` (`:3079`): the table's path
  guard fails open when awk itself fails. tar's own `..` refusal is still behind it.
- **UX-6** (b). The cover sheet never names `TAPE_DEVICE`. Its RESTORE.sh lines use `/dev/nst0`
  while the sheet says "use yours everywhere".
- **UX-12** (c). `COVER.txt` runs past its 64 columns: 15-20 lines of 65-95 characters.

**The handoff:**
- **UX-13** (b). Finish has the escrow secret typed onto disk again, only to derive
  `escrow.pub`. The linked check already kept one, and `tapectl-op key export <op>-escrow` gives
  the identical bytes.
- **UX-14** (b). The handoff requires tmux, and step 7's secret stays in its scrollback. It
  needs a `tmux clear-history`.
- **PROOF-12** (c). `handoff.md:79`: "an age1… line is the old one". Post-quantum keys start
  `age1` too; the test is "without `pq1`".

## 5. Proof

- **PROOF-1** (b). CI never runs the real-age interop test, and its skip is invisible.
  - `recorded_tape_2_2_0`'s `a_real_age_1_3_or_later_opens_envelopes_and_a_slice_as_tapectl_does`
    skips without a real age ≥ 1.3, and fails only under `TAPECTL_REQUIRE_HEIR_TOOLS=1`.
  - CI's `check` job installs no age and sets no REQUIRE. The skip line is an `eprintln!` that
    libtest captures.
  - The `heir-script` job sets REQUIRE, but runs only `heir_restore lint_`.
  - So an interop break between the age crate and Go age 1.3 cannot fail CI, since every CI
    heir test uses `examples/heir_age`, built on the writer's own crate.
  - False texts: `CLAUDE.md` ("skips loudly"), `tests/fixtures/recorded-2.2.0/README.md:48`,
    `recorded_tape_2_2_0.rs:23` ("the Ubuntu 26.04 container sets it"; nothing in the repo does).
  - Real-age proof exists only in the hand-run gate and the hand-run u26 leg.
- **PROOF-9** (b). The same job runs none of `heir_restore`'s "under every awk" and busybox-tar
  tests with REQUIRE. They run in `check` with whatever the runner has, and `awks()` asserts
  only that its list is non-empty.
  - Remedy for both: the `heir-script` job fetches the pinned age (setup's own URL and sha256)
    and runs `heir_restore`, `heir_restore_s6` and `recorded_tape_2_2_0` whole under REQUIRE=1.
- **PROOF-10** (b, CONFIRMED). `scripts/check-docs.py`'s `flags()` accepts any `--word` found
  anywhere in the help text (`:89-91`). `volume info --force` and `volume verify --full-confirm`
  pass, and clap refuses both. 2 of 9 planted doc errors were caught.
- **What CI does catch.**
  - An X25519 write regression fails CI in four places: the no-`legacy` check, the
    `pq::Recipient` type, `header_scan_tests.rs`' post-quantum-only header check with the
    2.0.0 tape as its positive control, and the `requires` pins.
  - Deleting RESTORE.sh's age check fails it in three.
- **The census of `#[ignore]`.** There are 31 ignored tests: 23 run in the gate by name, 7 perf
  tests run by hand per release, and 1 throughput measurement never runs.
- **From the last review's §7.**
  - P-1, P-2 (by count), P-4, DS-1/R1 and R6 are fixed.
  - R7 is not built: no gate leg runs File 1's manual steps with the real tools.
  - C-8 and C-9 still stand: there is no pass budget for restore, verify, rebuild or rewrite.
  - No budget sees the post-quantum header's cost (about 0.1-0.8%). Correctness tests hold
    the header's size instead.

## 6. Docs that state something false

On tape (each moves a pin):
- **PROOF-2** (b, CONFIRMED). File 1's glossary says `requires` "is empty on every tape of this
  layout" (`layout.rs:818-820`). The recorded 2.2.0 tape's own File 1 says it, beside a File 0
  that states `["mlkem768x25519"]`.
- **PROOF-3** (c). RECOVERY.md credits the payload-chunk error to "(age 1.1.1)"
  (`layout.rs:3326`), an age that cannot read the tape.

Off tape (no pin):
- **PROOF-4.** `docs/quick-start.md:45-46` says setup does not check age's version. It does,
  from `45bf9935`.
- **PROOF-5.** `CLAUDE.md:82` and `docs/development.md:41` call `cargo audit` non-blocking. It
  has been blocking since item 323.
- **PROOF-6.** `docs/development.md:46-48` says no Layout 3 byte pin holds today.
- **PROOF-7.** "`requires` is empty on every Layout 3 tape" survives in several places:
  - `docs/coordinator-handoff.md:159`;
  - `docs/lto6-validation-checklist.md:384`, whose step 4b a 2.2.0 build fails by design;
  - the comment at `scripts/span-acceptance.sh:12`, against its own assert.
- **PROOF-8.** `docs/design/volume-format-v3.md` §2 item 1 and §7.2 name `age` with no 1.3
  floor, and §3.4's "age's overhead" gives no figure, though the code reserves 64 KiB.
- **PROOF-11.** `docs/operator-guide.md:4167` says a miscopied key character always gives
  "invalid checksum". A B, I, O or 1 gives "invalid character data part".
- **DELTA-2's** sentence in ADR-0019 (§3).

The rest of the 2.2.0 doc pass held: no X25519 as current, no "apt install age is enough", and
the recipient and header figures agree everywhere. `check-docs.py --tapectl` on `handoff.md`,
the 2.2.0 notes, `install.md` and `keys-and-recovery.md` gives 0 findings.

## 7. Pragmatic design and simplification

**The size, measured** (a Rust lexer that separates `#[cfg(test)]` items):

| | Lines | Share |
|---|---|---|
| In-module tests | 179,416 | 54% |
| Production code | 102,820 | 31% |
| Production comments | 42,609 | 13% |
| Blank | 7,752 | 2% |

- `write.rs` is 68% tests; its production part is 10,324 lines. `operations.rs` is 74% tests.
- `tests/` is 74,619 lines more.
- Verbatim copies of 8 statements or more: about 1.8k statements, 2-3% of production.

**Since 11-26.**
- RESTORE.sh grew 652 lines: 479 before the tag (item 313, which the last review asked for)
  and 173 after, under item 318's rule that a fix may add lines.
- R3 moved the destructive commands into `src/destructive/` and added code: `operations.rs`
  plus `destructive/` went from 5,785 to 6,960 production lines. The four CLI drivers still
  restate one shape (S5b).
- R7 to R10 have no ruling.

**Dead after items 336 and 337: nothing of size.** The X25519 code left is the read side
`recorded-2.0.0` needs, plus the refusals item 337 rules. `--upgrade` returns from 2.2.1.

**Cuts, in order of lines per unit of risk.** None changes a byte on tape.

| | What | Lines | Risk |
|---|---|---|---|
| S1 | six production functions with no production caller (`config.rs:2699`, `db/files.rs:86`, `chunks.rs:363`, `tenant/mod.rs:227`, `queries.rs:718`, `coverage.rs:2727`) | −70 | ~0 |
| S2 | one recovery reader for `read-slices` and `compact-read` (`write.rs:8354-9095`), with an on-mismatch policy; closes SIMPLIFY-1 | −200 to −250 | low |
| S3 | 37 test `Store` wrappers (1,163 lines) become one hooked wrapper | −600 to −800, tests | low |
| S4 | `queries::volume_id` for 21 copies of the lookup, with `.optional()?`; closes SIMPLIFY-2 for volumes | −80 to −100 | low |
| S5a | three impact printers in `operations.rs` become one | −60 to −80 | low |
| S6 | the seal's snapshot promotion, written in `session.rs` and `adopt_lost.rs`, which have already drifted (`.ok()` against `?`) | −40 to −50 | low-medium |
| S5b | one driver for the four destructive CLI commands | −150 to −200 | medium |
| S7 | the write/resume refusal ladder and the contact prologue in `write.rs` | −60 to −90 | medium |
| S8 | `scripts/lib/acceptance.sh` for the four acceptance scripts' 587 repeated lines; proven only by the whole mhvtl chain, so it pairs with R8 | −250 to −300 | medium |
| UX | print the 60-line global options block once, not in each of 128 leaf helps (72% of all help text) | help text | low |

**For the CTO, not ranked here.**
- The `research` feature (R10; items 167 and 172): about 1,200 production lines and a
  1,069-line script.
- `pipeline_trace.rs`: 984 production lines, named by no item.
- The overlapping coverage reports (fire-risk, needs, copies, tape-only). Removing one is a
  minor version, and the last review froze them.
- RESTORE.sh's Layout 2 tombstones: about 15 lines, a pin move.
- The kit sheet's Layout 2 paragraph.

**The command surface (UX-16, a design point).**
- 25 top-level commands, 128 leaves, 288 flags plus 8 global.
- A volume label is spelled five ways (positional, `--label`, `--volume`, `--from`, `--to`),
  and `--to` means a directory, a location or a label.
- There are five creation verbs, four ways to register a unit, and six views of a copy
  shortfall.

Renaming a flag removes a spelling, which makes a minor version (item 201). It is named here
for after the drill, not for now.

## 8. What held

- **Every 11-26 deferral is built and correct as read.** A-2/LC-1 re-reads the floor in an
  IMMEDIATE transaction after the prompt in every retire-family command, the rewrite and
  `mark-tape-only`. DI-2 (`format.rs:903-951`), DI-5 (`write.rs:7000-7090`) and DI-8
  (`erase.rs:711-731`) are built too.
- **The 11-26 heir findings are all fixed.** DI-1, DI-3, DI-4, DI-9, D-1, S-1, S-5, D-3 to D-7
  are fixed at the lines §2/§3 of the heir report name. D-1 was re-probed with a raw NUL under
  gawk, mawk and BusyBox, and S-1 with 13 names.
- **The heir's lookups agree across three awks.** `--where`, `--where --all` and `--find` give
  byte-identical, right output under gawk, mawk 1.3.4 and BusyBox awk, on crafted tables with
  escapes, TABs, raw UTF-8, ESC, leading dashes and numeric names.
- **`check_age` parses 19 version strings correctly.** #627's prompt loop is sound on
  bash 5.3, so #627 is closed with its evidence.
- **The post-quantum ceiling, measured.** 41 recipients staged, with a 64,013-byte header. At
  42 the stage was refused before any staging work, with the release notes' exact text, and
  its remedy (`key rotate`) works.
- **The paper key round-trips.**
  - The 60-column public key rejoins byte-exact, and the FINGERPRINT is the sha256 of
    `escrow.pub`.
  - The HTML QR decodes (zbarimg) to the key.
  - `age -d` opens `catalog.db.age`.
  - Key files are 0600 and `keys/` is 0700.
  - The secret appears in no log and not in the catalog.
- **Crash points in the files the last review did not reach recover correctly.** These are
  stage create, every phase of the rewrite, adopt-lost, `db fsck --repair`, `drive poll` and
  the locks. The locks are flock only, with nothing to reclaim.
- **The damaged-input readers are bounded, with no panic path found.** Those are `chunks.rs`,
  `restore/decode.rs`, `supply.rs` and `index.rs`. `tar/stream.rs` reads only local tar's
  output.

## 9. For the CTO

Filed with this record: #631 (the review, with the finders' reports). Nothing here is built,
and nothing is a ruling until the CTO gives it.

- **RV-1. The release asset (REL-1).** *Recommended:*
  - now, the handoff stops telling the operator to add `--static-binary` to home2's kit, and
    `keys-and-recovery.md` stops promising "any Linux on x86_64";
  - in the next release, the C is built at a baseline target, and both the release job and
    `key escrow-kit` prove an asset by opening a catalog on a CPU without AVX.

  The kit's sheet names its own release's asset by URL. If the fresh start moves to the next
  release (RV-2), its kits name a good asset, and the older tags' assets can stay as they are
  with the next release's notes saying why. If the fresh start stays on 2.2.0, the v2.2.0 asset
  itself should be rebuilt from the tag with the fixed workflow and replaced, since every 2.2.0
  kit's sheet sends the heir to it.
- **RV-2. One more round of the heir's texts and script before home2's fresh start.** It would
  carry HEIR-1, HEIR-3, HEIR-4/PQ-2, HEIR-5, HEIR-8, PROOF-2 and PROOF-3, which move the
  RESTORE.sh, File 1 and RECOVERY.md pins.

  *Recommended: yes, as 2.3.0* (on-tape bytes change, so a minor by item 201), before the
  fresh start. The reasons:
  - The fresh start writes these texts onto the production tapes for good.
  - The CTO wants the work done before home2 runs.
  - Item 268's on-tape authorization is open until the drill passes.
  - HEIR-1 turns the likeliest heir mistake, a key miscopied from paper, into "your tape is
    damaged".

  Against it:
  - The kit carries the current RESTORE.sh (item 317), so a later fix still reaches an heir
    who has the kit.
  - The round costs the whole chain again, the u26 run and a PR's CI.

  The recorded tapes are not re-recorded: the new script must read both, as item 317's test
  already requires.
- **RV-3. An erase tapectl ran but did not record (ATOMIC-1/DELTA-3).** This amends item 327's
  reading. *Recommended: yes*, with DELTA-2's lock and re-read, in the same release. Both
  unretires refuse while a `cartridge erase` contact after the retirement has no `erased`
  event, and `cartridge unretire` takes the volume lock.
- **RV-4. CI proves the heir path with the real age (PROOF-1, PROOF-9).** *Recommended: yes.*
  It adds one job, which fetches the pinned age and runs the heir suites and the recorded 2.2.0
  tape whole under `TAPECTL_REQUIRE_HEIR_TOOLS=1`.
- **RV-5. The low-risk simplifications under item 319's freeze** (S1-S4, S5a, S6 and the help's
  global block). *Recommended: yes, in the same release.* Each removes code without changing
  behaviour, except S6's `.ok()`, which becomes `?` in a commit of its own. S5b, S7 and S8 wait
  for R8. The research feature, `pipeline_trace.rs`, the reports and the command surface wait
  for after the drill.
- **RV-6. Everything else in §4 and §6 marked (b)** goes into the same release as ordinary
  fixes, and the (c) lows stay in this record. *Recommended: yes.*

**What "ratify all" would be read to cover.**
- RV-1's handoff change now.
- A branch for 2.3.0 with:
  - RV-2's fixes, each with a failing test first and the pins moved in a commit of their own
    under item 268's authorization;
  - RV-3's amendment of item 327 and its code;
  - RV-4's CI job;
  - RV-5's cuts;
  - RV-6's fixes;
  - REL-1's release fix.
- The whole chain on the result, its record, a PR's CI, the merge and the tag.
- Then home2's fresh start on 2.3.0, and the drill.

It would not be read as the fresh start itself, which stays the operator's.

## 10. Not reached

- **pq:** most of `escrow_kit.rs`; `cctv_tests.rs` and the post-quantum integration tests; a real
  write or resume refusal (it needs a device); a RESTORE.sh run with a mistyped key (traced and
  probed with age, not run through the script).
- **delta:** DI-2's downstream readers (restore, `read-slices`, `restore raw-volume` after a
  damaged File 0 pointer); the diffs of `staging/mod.rs`, `clean.rs`, `raw.rs`, `rebuild.rs`
  and most of `rewrite.rs`.
- **heir:** uutils, bash 4.4, 5.0 and 5.2, mawk 1.3.3, an NFS destination, a whole-script run;
  RECOVERY.md's manual steps beyond their age lines; the kit's HTML page.
- **ux:** the interactive `setup`; every tape step; a run of `first-run.sh`; `collection run`,
  restore and `catalog rebuild`.
- **simplify:** duplication inside `tests/` beyond the `Store` wrappers; whether every one of
  `config.rs`'s 92 fields is still live; `cli/drive.rs`, `collection/` and `for_location`.
- **atomic:** `manifest.rs`; the rest of `supply.rs` and `store.rs`; `session.rs`'s confirm and
  seal kill points; `mam_journal`; the 117 `log_event` sites.
- **proof:** P-3, P-5 and P-8 against 2.2.0; whether the CI image has busybox or age.
- REL-1's root cause.
- No finding was confirmed by building tapectl, and nothing was run on a tape device.

## 11. Finder rules (as given)

The 2026-11-26 rules (`2026-11-26-pragmatic-design-and-defect-review.md` §11), with these
changes:
- A finder could run a tapectl binary in a throwaway home (`HOME` and `--home` both inside its
  own directory, never `--device`). It could run probes under its own directory, and no cargo.
- Every finder was given the known 2.2.0 residuals, items 300-338, item 319's freeze and item
  337's fresh start.
- Every finding was put in a bin: (a) blocks home2's fresh start or the drill, (b) the next
  release, (c) later.

The harness refused the finders' report files, so each report came back as text. The
coordinator saved them, condensed, under `/scratch/tapectl-review-1208/<lens>/report.md` (scratch,
not kept) and posted them on the tracking issue.
