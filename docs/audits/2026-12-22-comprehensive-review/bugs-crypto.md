# Review 17, defects part 1: crypto, keys, escrow and the Heir Kit

Reviewer's lens: defects in the parts the last round covered least. Tree read: review16 worktree
(master e5d89f65). Binary run: /scratch/tapectl-d343/review17/tapectl (2.4.0, 5989c3fc), only on
throwaway homes under my own scratch folder. No drive. Where a state was made with sqlite3 it says so.
"ran" = I ran it and quote what it printed. "traced" = read in the code. "judgement" = my opinion.

## 1. Verdict

The cryptography itself is fit for its purpose: age does the work, every recipient list is built in
one place, tenant isolation holds on real bytes, and no secret reached a log, a JSON document, an error
message, the kit or a backup in anything I ran. The weak side is not the cipher but the custody
around it: the program never checks that a key it encrypts to still has a private half anyone holds,
and never takes proof that the escrow secret was seen and copied right. Three of the runbooks work to
the letter (C with the kit and all keys back, F, and the cover sheet's own steps); runbook C fails
silently in one common mixed case (C-1). The Heir Kit's refresh is not atomic and its staleness
warning measures the wrong event. The one thing I would change: add a `key check` (also run by
`audit` and by `db import`) that derives each key file's public key and compares it with its row,
and make the escrow mint refuse to finish until the secret has been typed back.

## 2. What is good and should be kept

- One recipient assembly for slices (`queries::recipient_list_with_escrow`, staging/mod.rs:1088-1105)
  and one for envelopes (`build::envelope_recipients`, build.rs:1003), both parsed before any source
  is read or a drive touched. Ran: two tenants staged; with stock age 1.3.2 each tenant's two keys,
  both operator keys and the escrow secret open that tenant's slice; the other tenant's keys do not.
- The receipt on the stage set is the very list the encryptor was built from (staging/mod.rs:1308),
  and escrow coverage fails closed with three answers (policy/escrow.rs:110-124).
- `--key FILE` reading (keys.rs:434-489). Ran eleven malformed files (BOM, CRLF, leading space,
  truncated, lower case, a space inside, split over two lines, age-keygen's comments, empty,
  age-encrypted, missing): CRLF and comments are accepted, the rest refused by line number, the same
  set stock age-keygen refuses, and no character of the secret is ever printed.
- File modes. Ran with umask 002 and 022: home, keys/, logs, tmp, staging 0700; `*.age.key` 0600;
  `tapectl.db` and every `db backup` copy 0600; `X.keys/` 0700; the kit folder 0700; `catalog.db.age` 0600.
- The escrow secret never touches disk. Ran: grep of every home, kit and backup for the secret I had
  captured from stderr: no file holds it. `first-run.sh` runs `init` through `run_nolog` (:1985).
- The chunk reader (crypto/chunks.rs:311-354) returns authenticated plaintext only, with age's own
  header check, and is held to the C2SP vectors.
- X25519 homes are refused by name at every write door. Ran on a home whose operator and escrow rows
  I made X25519 with sqlite3: `stage create`, `key escrow-kit` refuse with the fresh-start remedy.
- Runbook F (adopt keys) ran clean to the letter: dry runs name the public key, the stored file is
  byte-identical, mode 0600, and `key generate --alias backup` gives the second key.
- The cover sheet's own steps ran clean to the letter: PATH with the kit first, `age-keygen -y`,
  `sha256sum` equal to the sheet's FINGERPRINT, `age -d` of `catalog.db.age`, and `init
  --escrow-public-key` under `TAPECTL_HOME` (it wrote nothing outside that home).

## 3. Findings, most important first

### C-1. Nothing checks that a key tapectl encrypts to has a private half; runbook C's own check passes a lost operator pair
- Claim: recipients come from catalog rows alone. A row whose key file is gone, or whose file is a
  different key, is encrypted to without a word, and runbook C creates exactly that state.
- Evidence (ran). Runbook C to the letter, with the kit, when the tenants' key files came back and
  the operator's did not: step 3 `init --escrow-public-key` mints a fresh `op-primary`/`op-backup`;
  step 5 copies back alice's and bob's files only; step 6 `db import` replaces every row with the
  kit's. Step 9 tells the operator to compare `key list` with `ls keys/` by alias
  (docs/keys-and-recovery.md:1110-1128, "A row with Active yes and no <alias>.age.key"). Both
  operator rows have a file of that name, so by the letter the operator needs no rotation. A script
  of mine that runs `age-keygen -y` on each file and compares with the row printed:
  `op-primary: KEY FILE IS A DIFFERENT KEY`, `op-backup: KEY FILE IS A DIFFERENT KEY`. `audit`,
  `status`, `db fsck`, `config check`: silent. Everything written from then on is sealed to an
  operator key nobody holds; `catalog rebuild --key keys/op-primary.age.key` will not open those tapes.
- Evidence 2 (ran). Home with alice's and the operator's `.age.key` files moved away: `audit` reports
  only copy counts, `stage create alice/two` exits 0, and the slice opens with the escrow secret only.
- Traced: no code reads a key file to compare it with its row (grep of audit.rs, status.rs, config.rs,
  db.rs, maintenance.rs). `db import` does not look at keys/ at all.
- Who meets it: the operator after a disaster (runbook C), or after one key file is lost or damaged.
  It shows years later, when a restore or a rebuild needs that key.
- Severity: fix this year for the check; the runbook sentence before production data.
- Cost: hours for the sentence ("step 3 minted a new operator pair under the usual names: unless step 5
  overwrote BOTH files, rotate the operator"). About a day for `key check` (file exists, derives the
  row's public key; an imported key with only a `.pub` is said, not failed), called by `audit` and
  printed by `db import`.
- Owner's decision: a new audit check name, and whether `db import` should warn.

### C-2. The escrow identity can be registered for ever with its secret seen by nobody, and no proof of the paper is ever taken
- Claim: `init` (and `key generate --escrow`, `setup`) prints the secret to stderr and registers the
  identity whatever stderr is. No command replaces an escrow identity. Nothing later can tell a good
  paper from none.
- Evidence (ran): `tapectl --home H init --operator op 2>/dev/null` exits 0. stdout says "the SECRET
  was printed above — transcribe it now". `key list` shows the escrow active; `audit` is clean.
  Traced: key.rs:943-994 commits the row, main.rs:902-904 then prints with `eprintln!`
  (key.rs:1343-1347); no `is_terminal` test on that path. A miscopied paper is the same state: the
  check (`age-keygen -y | sha256sum`) is advice on the screen and in handoff.md:107, never a gate, and
  nothing records that it was done. `catalog locate` shows Escrow "yes" for every copy either way.
- Who meets it: the heir, decades later. The operator makes the mistake once, on install day, on
  home2's first command.
- Severity: fix before production data, or accept it knowingly and do handoff.md's check with care:
  this is the one failure in my lens that loses every tape for the heir while every report says fine.
- Cost: hours. (a) Refuse to mint when stderr is not a terminal unless a flag says so (the test
  harnesses pass it). (b) Before the row is committed, ask for the secret typed back (or its last 8
  characters) and compare; on a mismatch nothing is registered and the mint can be run again.
  The backstop that exists today is `drill_age`, but `drill record` does not say which key the drill used.
- Owner's decision: yes (a prompt in `init`, a new flag).

### C-3. `key rotate` during a running `stage create` names nothing, and that staging finishes sealed to the retired keys
- Claim: item 365's notice ("N sets still staged encrypted to the keys just retired") misses the set
  being staged right now, the one most likely to exist on home2, where a staging runs for hours.
- Evidence (ran, no sqlite3): `stage create bob/big` running (a 6 GiB sparse file, zstd), `stage_sets`
  row `staging` with `key_fingerprints` NULL. `key rotate --tenant bob` named only the older set
  bob/docs. The staging then ended `staged: bob/big`, exit 0. Its slice opens with the retired
  `bob-primary` and `bob-backup`, and with neither `bob-rotated-*` key. `audit` says nothing.
- Cause (traced): the row is inserted without its recipient list (staging/mod.rs:1711) and gets it at
  finalize (:1563). `staged_sets_sealed_to` selects `staging` rows on purpose (policy/tenancy.rs:203)
  but drops any with no list (:230-234). `tenant reassign`'s list has the same hole (:254).
- Who meets it: the operator who rotates because a key leaked, while a collection run is staging.
- Severity: fix this year. Cost: hours (write the list at the INSERT; it is already computed at
  :1098). No owner decision.

### C-4. A failed kit refresh leaves a new `catalog.db.age` beside the old sheet, or a cut-off catalog; nothing is synced
- Claim: the kit is rewritten in place, catalog first, sheet last.
- Evidence (ran): good kit in place (sheet says "645008 bytes"). I made the next step fail (a directory
  named `tapectl-2.4.0` in the kit folder, standing in for a full stick: the debug binary alone is
  98 MiB). `key escrow-kit` exited 2. Left behind: `catalog.db.age` 685,964 bytes with a new time,
  `RESTORE.sh` new, `COVER.txt` and the HTML old and still naming 645008 bytes, no
  `escrow_kit_generated` event. The docs themselves say a wrong size "can look like tampering".
- Traced: escrow_kit.rs:657 writes the catalog with `File::create` (:1110), which truncates the old
  good one before a byte of the new is safe; a stick that fills there leaves no catalog at all.
  Programs go by `.partial` and rename (:1023-1027); the catalog, RESTORE.sh, COVER.txt and the HTML
  do not. No file and no directory is fsynced, on a medium that is by design a USB stick.
- Who meets it: the operator at a refresh on a nearly full stick; the heir if the half kit is sealed.
- Severity: fix this year. Cost: hours (write every file as `.partial`, fsync, rename all at the end,
  sheet last; print "run sync before you pull the stick"). No owner decision.

### C-5. `audit`'s kit warning measures when the command last ran, not what is in the envelopes
- Claim (judgement, traced): `escrow_kit_missing`/`escrow_kit_stale` read `MAX(timestamp)` of the
  `escrow_kit_generated` event (audit.rs:2069). `first-run.sh` step 13 regenerates the kit into
  `~/tapectl-heir-kit` after each write (:3100). So the warning goes quiet the moment files land on the
  same host as the catalog, though "nothing off-site can decrypt it" is as true as before.
- Who meets it: the operator, who is told the kit is current while both sealed envelopes are a year old.
- Severity: fix this year. Cost: hours. Either say what is measured ("the kit FILES were last made
  ...; the envelopes are yours to keep current"), or add a record like `drill record` for "sealed
  into the envelopes on DATE" and warn on that. Owner's decision: yes (a new record, or only words).

### C-6. The cover sheet carries no date
- Evidence (ran): the whole of COVER.txt read. CUSTODY says "they show only the volumes and places
  that existed when this kit was made (see GENERATED)"; GENERATED holds a cartridge count and no date
  (escrow_kit.rs:1861, :1867). Two envelopes refreshed at different times cannot be told apart except
  by the count, the byte size, or a date someone wrote by hand.
- Who meets it: the heir choosing between two envelopes; the operator checking which sheet is current.
- Severity: fix this year. Cost: an hour (the UTC date, and the tapectl version, under GENERATED; the
  sheet is not on tape, so no pin moves). No owner decision.

### C-7. Nothing says the key-bearing backup is behind
- Claim (traced, judgement): private keys leave the host only by a hand-run `db backup --include-keys`
  or a tarball. The daily timer leaves them out. The event is recorded with `keys_included` (ran:
  events table), but no check reads it (grep: only db.rs writes it). After `key rotate` or `tenant
  add` the off-machine copy lacks the new keys, and nothing says so. Both keys of a "pair" live in one
  directory on one disk, so the pair protects against one damaged file and nothing more.
- Who meets it: the operator after a disk loss; the cost is every key minted since the last copy
  (the escrow paper is then the only way in for those tapes).
- Severity: fix this year. Cost: hours (audit warning: a key row newer than the newest
  `db_backup` event with `keys_included` true). Owner's decision: a new check name.

### C-8. A lost or leaked escrow paper has no way forward, and the runbook says so in one table cell
- Claim (judgement): docs/keys-and-recovery.md:513 gives the lost-paper case as "no command registers
  a replacement identity. Every future tape still carries the old escrow recipient, which nobody can
  use". From that day the archive has no heir path and every report still says Escrow "yes". ADR-0005
  defers the replacement on purpose; with one person and decades, one of the two cases will come.
- What works today and is not written down: the operator's key files are recipients of everything
  too, so a key-bearing copy in each envelope is an interim heir key (all of them, across rotations).
- Severity: fix this year (the words); the command is the owner's call. Cost: hours for a runbook
  "the paper is lost" and "the paper leaked"; weeks for a real `escrow replace` with two escrow lines.
- Owner's decision: yes.

### C-9. Runbook C never says to give `init` the operator's ORIGINAL name, and its examples use two
- Evidence: docs/keys-and-recovery.md:914 `init --operator alice`, :954 `init --operator mike`,
  :1151 and :1166 `key rotate --tenant mike`. Traced: without the kit's catalog a rebuilt catalog has
  no key rows, and a key file belongs to the tenant whose name prefixes it (keys.rs:634-641). Restore
  loads the unit's tenant and the tenant marked operator (restore.rs:1363-1366). With a new operator
  name, the old `mike-primary.age.key` in keys/ is tried for no unit unless a tenant "mike" owns it,
  and the refusal does not mention the unclaimed file. Not run (needs a tape).
- Who meets it: the operator rebuilding from tapes alone, with the operator key and no kit.
- Severity: nice to have. Cost: an hour (one sentence, one name in the examples).

### C-10. Small ones
- The sheet and the runbooks have the secret typed into `escrow.key` with no `umask 077` (ran: the
  file and the decrypted `catalog.db` came out 0664). RESTORE.sh sets 077 for its own plaintext; the
  hand steps do not. One line on the sheet (HOW TO CHECK THE PAIR) and in runbook C steps 2 and 6.
- The sheet prints the escrow public key over 33 lines; tapectl refuses that text pasted into a file
  (ran: `key import --escrow wrapped.pub` → "invalid Bech32 encoding"; with spaces and newlines removed
  it is the key). `read_public_key` trims the ends only (keys.rs:142). Strip inner whitespace, or say
  "join the lines". This is the case runbook C :953 gives up on ("cannot find the escrow public key").
- `key rotate` writes no event for the keys it deactivates (ran: events show two `created` only;
  key.rs:445-449). `--reactivate` does write one. When a key stopped being a recipient is not on record.
- `key import --escrow` on a no-escrow home where `key generate --tenant OP --alias escrow` was run
  first prints `database error: UNIQUE constraint failed: encryption_keys.alias` (ran).
- Refusals in a 2.5.0 binary say "tapectl 2.2.0 writes only to post-quantum" (recipient.rs, keys.rs:350).
- Known, and I agree with the filing: KEY-2 (two things called fingerprint), the byte order mark, PQ-6.

## 4. What I would cut or simplify

- The `-primary`/`-backup` pair for every tenant. Two files in one directory on one disk give almost
  no redundancy; they double the header bytes, the rows, the files a tenant must be handed, and the
  step-9 comparisons. One key per tenant (what adoption already makes) plus C-7's warning is simpler
  and safer. Cost to keep: small each day, real in every recovery runbook.
- The public key printed whole on paper (33 lines of 60). Nobody types it and tapectl will not take it
  back as printed (C-10). The FINGERPRINT does the work; the HTML's QR holds the exact text.
- `escrow_kit_stale` firing on every `volume move`: it asks for a reprint for a fact the sheet already
  tells the heir to keep by hand. With C-5 unfixed it is also satisfied by a command that changes no
  envelope.

## 5. What I could not check, and what I would check next

- Anything that needs a tape: tenant envelope isolation on a written volume (only slices were checked
  on real bytes), `catalog rebuild` with each key kind and the attestation, `restore --key`, runbook B,
  runbook D's rebuild half, runbook C step 7 and 8, and C-9's refusal text.
- `first-run.sh` was read, not run (it needs sudo): steps 7, 9, 13 and the adopt path.
- install.md §8 and §9 (runbook E, the home tarball) were not followed. One thing seen on the way:
  a copied home's config.toml keeps the absolute `staging.directory` of the old home (ran: a copy of a
  home staged into the first home's staging folder). Worth a look in §9.
- The HTML sheet and its QR were not printed or scanned. The static build was not exercised.
- The fix branches (r31-a, r33-rebuild, r32-heir) were checked by commit titles and by the diff of
  docs/keys-and-recovery.md only. None touches C-1 to C-8. CSD-5 and the v2 links are fixed there.
- Next: build C-1's check and run it on home2 before the first write; then a drill that types the
  secret from the paper, which is the only proof C-2 has today.

## Housekeeping

Scratch: one folder of my own under the session scratchpad, removed at the end. I never ran `setup`.
Every `key escrow-kit` went to a new folder of mine. Checked: no `tapectl-*` unit in
`~/.config/systemd/user`, no `~/tapectl-backups`. My first command pointed `init` at a home another
reviewer had made in the shared scratchpad; it refused ("already initialized") and changed nothing.
