# Review 17, lens: defects in tape I/O, the tar and staging pipeline, and crash safety

Tree read: `/home/mikmorg/git/tapectl/.claude/worktrees/review16` (master e5d89f65). Binary run:
`/scratch/tapectl-d343/review17/tapectl` (2.4.0, v2.4.0-936-g5989c3fc), only against throwaway homes
under my own scratchpad directory. No drive, no cargo, no edit anywhere. The kernel reference is
Linux v6.12 `drivers/scsi/st.c`, fetched from the public tree (nothing of this project in the
request). Two sub-reviewers took the drive-health/LBP files and the locking/session-log files; I
checked the lines they cite before a finding went in, re-ran IO-2 and IO-10 myself, and each
finding says whose run it was.

Every finding was checked against review 16's files, the r31-r34 rulings, the ADR-369 draft, ADR-0012
items 359-368, issues 762 and 662, and the three fix branches. None is in them. Where a thing I
looked at is already known (WP-4, WP-12, item 365 Q11, the sparse ruling), it is named under "found
sound or already known" and not counted.

## 1. Verdict

This part is fit for its purpose. I found no way for bytes to reach staging or tape different from
what the catalog records without a check catching it before the copy counts: the slice hash is taken
from the bytes handed to `write(2)`, the tape write re-hashes what it reads from disk and withholds
the last block on a mismatch, and the early-warning retry matches what st.c really does. The tar
pipeline took every edge I threw at it and either archived it exactly or refused, and no race or
signal I or the sub-reviewers ran left a wrong catalog or a stuck lock. What is weak is the watching
and the waiting: a drive that says it is failing during a write changes nothing the operator sees
(IO-1), and the last step of staging any unit but the first holds the catalog's write lock for a
time that grows with the square of its file count (IO-2). The one thing I would change before
production data is IO-1, with IO-2 beside it because it is hours of work and every new unit meets it.

## 2. What is good and should be kept

- **The stream reader as the proof** (`src/tar/stream.rs`). tapectl does not trust tar's exit code:
  every member is matched against the list by path, kind and size, and the scan/recheck pair
  (`staging/archive.rs:276-320`: same dev, inode, size, mtime, ctime before and after tar, a re-hash
  inside the racy window) closes "changed while read". Ran: 56 entries with a 255-byte name, a
  3,619-byte path, newline, backslash, leading dash, `--files-from=x`, `PaxHeaders/`, `@LongLink`,
  glob characters, mtimes of 1960 (with nanoseconds), 1969, 1970, 2100 and 2446, a 20 MiB sparse file,
  xattrs (text and binary), access and default ACLs with numeric ids, a hard link, a hard-linked
  symlink, a 300-byte symlink target, a dangling symlink, a FIFO, setuid and sticky modes, at 64 KiB
  slices (324 slices). Decrypted with stock age 1.3.2, joined, extracted with stock tar 1.35: every
  name, size, mode, mtime to the nanosecond, xattr, ACL and link came back; the socket was left out
  and said so twice.
- **The scan decides hard links from the disk at stage time, not from the snapshot.** Ran: two files
  hard-linked to each other between `snapshot create` and `stage create` staged cleanly.
- **Durability order in staging.** Slice file and its directory fsynced before its row
  (`staging/mod.rs:2779`, `files.rs:378`, `:471`); frozen session files and `layout.json` fsynced
  before `plan` commits (`volume/build.rs:1024-1039`, `session.rs:686`); catalog-then-unlink on
  release. Only ciphertext ever lands on the staging device.
- **The early-warning retry is right against st.c.** With one block per `write(2)` and st's default
  direct I/O, `st_write` returns the full count for the block that met the warning, then `-ENOSPC`
  for the next call before sending anything (st.c:1692-1696, `ST_EOM_OK -> ST_EOD_1`, checked), then accepts
  again: "about one refusal in two", nothing written by a refused call, so re-sending the same block
  cannot duplicate it. At the hard end the residual makes every call ENOSPC. A filemark at the
  warning returns success (st.c:3018-3024). `write_block_retrying`, `MediumEnd` and W3 (never retry a
  filemark) model exactly this.
- **The scheduled scripts** tell "busy, nothing read" (exit 75) from failure and from a finding, and
  never retry into a held drive.
- **`tar::command`**: `PR_SET_PDEATHSIG`, `LC_ALL=C`, `TAR_OPTIONS` and `POSIXLY_CORRECT` removed,
  stderr drained on a thread with a cap. A killed stage leaves no tar behind.

## 3. Findings, most important first

### IO-1. A TapeAlert or uncorrected error raised during a write, verify or restore changes nothing the operator sees, and the daily poll can miss it

- **State:** the drive raises Hardware A/B (30/31), Media (4), Write failure (6), Predictive failure
  (38) or Clean now (20) during `volume write`, `collection run`, `volume verify` or a restore.
- **What goes wrong (traced by the health sub-reviewer; lines checked by me):** the command's own
  post-command sweep reads page 0x2E and journals it, then returns the command's result unchanged
  and prints nothing: `src/tape/contact_runner.rs:141-156`. The write's `after_sweep` only does the
  feed ratio (`src/volume/write.rs:1536-1551`); verify's only the read-error rates
  (`verify.rs:633-689`). No file under `src/volume/` names a TapeAlert. `drive poll` is the only path
  that turns a flag into a failure, and it judges only its own sweep (`src/tape/poll.rs:393-396`,
  `:215-219`). On a drive that clears 0x2E when read (SSC's behaviour with TAPLSD=0), the write's
  sweep was that read, so the next poll sees nothing and pings success. `audit` does see the
  journalled sighting, as a warning (exit 1), which `contrib/systemd/tapectl-scheduled-audit.sh:71-74`
  calls "advisory, not a failure" and pings success, weekly. The next write's pre-flight
  (`wear::preflight_notice`) shows only that cartridge's medium-class flags, so a drive-class flag
  whose own text is "stop writing; every tape written since is suspect" (`alert_flags.rs:68`) is not
  shown before the next tape is written.
- **Not verified:** whether the HP LTO-6 clears 0x2E on read (ADR-0012 leaves it unanswered). The
  first half (the write says nothing) does not depend on it.
- **Who and when:** the operator, on the first write where the drive complains. The tape is shelved
  as complete and more are written on a drive that said it is failing.
- **Severity:** fix before production data. **Cost:** hours. (a) After every contact's sweep, one
  stderr line when 0x2E raised a flag or 0x02/0x03 count an uncorrected error
  (`alert_sightings::journal_flags` and `alert_flags::class_of` exist). (b) The poll, or its wrapper,
  also fails on sightings journalled since the previous poll.
- **Owner's decision:** only if a write's exit code should change. I would not change it.

### IO-2. `stage create`'s last step is quadratic in the unit's file count, and holds the catalog's write lock all the while

- **State:** a home made by the ordinary commands. `paths` was analysed once (`PRAGMA optimize` at
  open, `src/db/mod.rs:197-203`), and the unit being staged was registered after that. That is
  nearly every unit of a growing archive: SQLite re-analyses a table only after it has grown
  several-fold (about tenfold, from memory of its documentation; in my run 6,051 to 15,156 rows did
  not trigger it).
- **Ran (found by the locking sub-reviewer; re-run by me in a fresh home, same result):** three
  units of 1.5 KB files, snapshots in order a, b, c, then `stage create` each. `sqlite_stat1` held
  `paths | 6051 6051 1` throughout, with 15,156 rows in the table. Phase `finalize` from each
  session log:

  | Unit | Files | Statistics | Finalize |
  |---|---|---|---|
  | a | 6,000 | saw this unit | 0.65 s |
  | b | 3,000 | stale | 6.8 s |
  | c | 6,000 | stale | 23.8 s |

  Twice the files, 3.5 times the time. The sub-reviewer's controls: with `sqlite_stat4`'s rows for
  `paths` deleted, or after a fresh `ANALYZE`, the 3,000-file unit finalizes in about 0.2 s. So the
  bundled SQLite's STAT4 histogram, which has never seen this `unit_id`, picks a scanning plan for
  the two `paths` statements of `stage_files::insert` (`src/db/stage_files.rs:91-112`).
- **What goes wrong:** the finalize is one IMMEDIATE transaction (`src/staging/mod.rs:1557-1603`).
  While it runs, a short writer fails (the sub-reviewer ran `location add`: "database is locked",
  exit 75, after 5 s), the scheduled backup and the drive poll skip, a second stage stalls, and
  Ctrl-C is not acted on until it ends. By the measured curve a 100,000-file unit holds the lock
  for well over an hour on this debug build. A release build moves the constant, not the curve; I
  could not build one.
- **Why the tests miss it:** the budget pin (`backfill_checksums_searches_the_indexes`) covers
  another statement, with no statistics or fresh ones. The gated 100k-file performance test stages
  the first unit of a fresh home, the one case that is fast.
- **Who and when:** the operator, at the first staging of every new unit; `collection run` on each
  new folder.
- **Severity:** fix before production data. **Cost:** hours: force the index in those two
  statements (`INDEXED BY` is the plain way), and add a budget pin
  that runs them under stale statistics. No schema or format change. **Decision:** none.
- **Not measured:** `catalog rebuild`, which interns paths for units no histogram has seen. It is
  the next thing to time.

### IO-3. A same-size edit in the same wall-clock second as the recorded mtime is "unchanged" for ever, and `check-integrity` calls it BITROT

- **State:** default `checksum_mode = "mtime_size"`. A file is written, snapshotted and staged; it is
  then rewritten at the same size within the same second as its recorded mtime (and not again).
- **Ran:**
  ```
  printf AAAA > y/f; touch -d '2026-12-01 10:00:00.100' y/f
  tapectl snapshot create y        -> snapshot created: y v1
  tapectl stage create y           -> staged: y (1 slice ...)
  printf BBBB > y/f; touch -d '2026-12-01 10:00:00.900' y/f
  tapectl snapshot create y        -> unit "y" is unchanged since v1; no snapshot created   (exit 0)
  tapectl unit check-integrity y   -> BITROT: 1   f - BITROT                              (exit 1)
  ```
  The filesystem holds the two mtimes 0.8 s apart; the walk throws the fraction away:
  `src/staging/mod.rs:3431-3434` (`mtime_ns_from_secs(meta.mtime())`), the same in
  `collection/fingerprint.rs:207` and `staging/validate.rs:371`. The column is named `mtime_ns`.
- **What goes wrong:** the new content is never archived until something else touches the file, and
  the one command that notices reports the owner's valid edit as damage to investigate.
- **Why it is still there:** the comment says whole seconds are kept "so a version recorded before
  migration 030 and a fresh walk still compare equal". 2.0.0 has one baseline schema and no 1.x home
  is carried over, so that reason is gone.
- **Who and when:** the operator; rare for hand-edited files, real for fixed-size files a program
  rewrites while a backup runs (the last write of a burst, after tar's read). tapectl already hashes
  inside a 2-second racy window at stage time (`RACY_WINDOW_NS`); the snapshot walk has no such care.
- **Severity:** fix before production data, because of timing, not likelihood: after 2.5.0 records
  whole-second rows on home2, moving to nanoseconds makes every file compare as moved unless a
  compatibility rule is carried for ever. The fresh start is the one free moment.
- **Cost:** a day (walk, fingerprint, validate, `check-integrity`, the on-tape `catalog.db` value and
  its golden pin). **Owner's decision: yes.** `file_versions.mtime_ns` on tape changes value (a
  generated-bytes change under item 201), and the pin moves.

### IO-4. When tar cannot open a file, the stage is refused for the wrong reason and tar's own words are dropped

- **State:** a listed file tar cannot read: mode 000 or another user's 0600 file when tapectl does
  not run as root, or a file removed between the pre-check and tar's read. The unit is larger than a
  pipe-full, so tar is still writing when tapectl stops reading.
- **Ran:** a unit with `mode000` (chmod 000) among 56 entries and a 20 MiB file after it:
  ```
  tapectl snapshot create u   -> snapshot created (no word about the unreadable file)
  tapectl stage create u      -> exit 2
  error: unit "u" is not staged: the tar stream is refused at byte 96768, "new\nline": a member is
  not the next entry of the list: the member is `f` "./new\nline"; the list's next entry is `f`
  "mode000". The stream's checks are tapectl's proof ... nothing was staged.
  sqlite3: tar_create_reports -> failed | exit NULL | /usr/bin/tar: ./mode000: Cannot open: Permission denied
  ```
  The same input in a 5-file unit prints tar's line, because tar had already exited 2. So the cause
  is shown only when the unit is tiny.
- **Why:** tar skips the file and goes on; the reader refuses the next member and closes the pipe;
  tar dies of SIGPIPE; `stream_refused` (`src/staging/mod.rs:1806-1828`) then leaves out tar's
  stderr whenever the death was SIGPIPE (#591: do not blame tar for the pipe). The intent was right,
  the effect is that the only line naming the cause is thrown away. It is kept in
  `tar_create_reports.tar_stderr`, which no command prints (`stage info` shows the command, not what
  tar said).
- **The documented remedy does not work:** `docs/troubleshooting.md:1263` says of this message "a
  file changed or appeared under tar: stage again once the source is quiet". Followed: the second
  `stage create u` failed identically. It always will.
- **Who and when:** the operator, on the first unit that holds a file the service user cannot read.
  A household archive run as a non-root user will have one. Nothing is harmed, but the unit can
  never be staged and the message points away from why. An unreadable *directory* is handled well:
  `snapshot create` names it with the errno.
- **Severity:** fix before production data. **Cost:** hours: when tar died of SIGPIPE and wrote
  something, append "before it was stopped, tar said: ..."; add the troubleshooting row; better
  still, an `access(R_OK)` in the scan so the refusal names the file before tar runs. **Decision:**
  none.

### IO-5. `drive poll` exits 0 and pings success when it could not read the TapeAlert page

- **State:** page 0x2E (or 0x02, 0x03) fails to read while any other page reads.
- **Traced (health sub-reviewer; lines checked):** `src/cli/drive.rs:570` fails the poll only when
  `pages_read == 0`. With 0x2E unread, `tape_alerts` is `None` and `raised_alerts` empty, so
  `drive_reported_problem()` is false (`poll.rs:215-219`); the CLI prints "page 0x2E was not read"
  and exits 0; the wrapper prints "recorded; the drive reported nothing" and pings success.
- **Who and when:** the operator after an sg3-utils upgrade or on a second drive. #619 (page bytes
  dropped by sg3-utils 1.48) shows the trigger is real. The monitor is blind and green.
- **Severity:** fix this year. **Cost:** an hour. **Owner's decision:** yes, an exit code changes
  (0 to 2 when one of the three judged pages was not read).

### IO-6. Counters above 2^30 on pages 0x02/0x03 are read as 0 under sg3-utils 1.48

- **Ran (health sub-reviewer, `sg_logs --in=FILE` on hand-built pages):** sg_logs 2.35 prints
  `Total bytes processed = 1073741825 [1 GB]` and `Total uncorrected errors = 18446744073709551615
  [18446744 TB]`; values up to 2^30 print bare.
- **Traced:** `extract_counter` (`src/tape/health.rs:636-641`) parses everything after `=` as `i64`;
  the suffix fails the parse and the counter stays 0, stored as a reading, not as unknown.
- **What goes wrong:** none on the HP LTO-6 today (its parameter 5 counts data sets; the largest
  fixture is 12,820). On a drive that counts bytes there, `data_sets` is 0 for any verify over 1 GiB
  and the read-error trend check is blind for exactly the large tapes; a saturated counter reads as
  zero uncorrected errors. No fixture holds a value above 2^30.
- **Who and when:** the maintainer, on the second drive issue 549 asks for.
- **Severity:** fix this year. **Cost:** an hour (leading integer token as u64, one fixture line).
  **Decision:** none.

### IO-7. The synchronous level the catalog's ordering rests on is a build default, set and held nowhere

- **Traced:** `db::open` sets `journal_mode=WAL`, `foreign_keys`, `busy_timeout`
  (`src/db/mod.rs:215-217`) and no `synchronous`. The bundled SQLite's default (FULL) makes each WAL
  commit durable, and "catalog commit, then unlink" (release) and "row after fsync" (staging) depend
  on it. `SQLITE_DEFAULT_WAL_SYNCHRONOUS=1` is a common build flag and a common "performance fix";
  with it a power cut can roll back the commit that released staging after the files are gone, or
  the confirm that made a copy count. Nothing would fail.
- **Who and when:** the maintainer, at a rusqlite bump or a tuning commit. **Severity:** nice to
  have, cheap insurance. **Cost:** minutes: set `synchronous=FULL` in `open` and assert it in the
  existing open test. **Decision:** none.

### IO-8. The tape read loops take ENOSPC as a clean end of file; st never returns it on a read

- **Traced:** `TapeDevice::read_file_streaming` and `read_file_head` (`src/tape/ioctl.rs:1055`, `:1099`) return `Ok((total, ReadEnd::EndOfMedium))` on ENOSPC. In st.c every `-ENOSPC` is on
  a write path (lines 711, 811, 1694, 1821); a read at end of data is 0 bytes twice, then `-EIO`
  (st.c:2144-2152). So the branch is dead on this kernel, `FakeTape` never produces it, and if a
  driver ever did return it mid-file the read would hand back a short file as success. Every caller
  I traced checks a hash or a size afterwards, so nothing passes silently today.
- **Severity:** nice to have. **Cost:** minutes: make it the error it would be. **Decision:** none.

### IO-9. Small ones, one line each

- **Chip TapeAlert flags lost when flag 1 is set** (health sub-reviewer, ran `sg_read_attr --in`):
  MAM 0x0002 prints as unsigned decimal, `parse_int_or_hex` (`src/tape/mam.rs:430-434`) is `i64`, so
  a value with the top bit set becomes "never asked" and `wear.rs:118` prints no warning. Display
  only. Minutes (u64).
- **`db backup` does not fsync the destination's directory** (`src/db/maintenance.rs:292-368`;
  `db import` does, `:458-466`). A power cut just after "backup complete" on a fresh file can lose
  the name. Minutes.
- **`TapePosition::at_eod` means more than its comment says.** st sets `GMT_EOD` for `ST_EOD_1`
  too, which `st_write` uses for "allow the next write after a refused one" (st.c:1693, :3782-3783). No
  call site reads `at_eod` after a write without a rewind or space first (I checked every reader: `store.rs:2738`, `:2768`, `:2784`, `:2795`, `cli/drive.rs:1109`), so
  nothing is wrong today; the comment at `ioctl.rs:78-84` should say so before someone uses it to
  decide where a write ended.
- **`is_hp_vendor` matches exactly "HP"** (`log_pages.rs`); a drive reporting "HPE" gets no page
  0x34 decode. Degrades to "unknown", never to a wrong figure.

### Locking, two processes, signals and the session log

The locking sub-reviewer ran these in throwaway homes; I re-ran IO-10 and read the lines of the
rest. The locks themselves held: nothing below is a wrong catalog, a lost slice or a stuck lock.

### IO-10. `db backup` writes a complete copy, then fails with exit 75, and the same command run again is refused

- **Ran:** with another process holding the write lock for 9 s:
  ```
  tapectl db backup bk/held.db   -> error: database error: database is locked   (exit 75, 5.6 s)
  ls bk/                         -> held.db, 4,231,168 bytes; integrity_check: ok
  tapectl db backup bk/held.db   -> error: db backup refuses: .../held.db exists   (exit 2)
  ```
- **Why:** after the copy, the command writes its event row to the live catalog with `?`
  (`src/cli/db.rs:107-132`, item 250). The copy needed no write lock; the event does. The comment
  at `src/db/maintenance.rs:318-321` ("a copy that fails removes the file ... so running the same
  command again is not refused") no longer holds for this failure.
- **Who and when:** the operator, or the backup timer, whenever a backup overlaps a long write
  transaction, which IO-2 makes common. The timer's wrapper deletes the good copy on 75 and leaves it
  to the next run; by hand, the operator has a backup the tool called a failure and a retry that is refused.
- **Severity:** fix this year. **Cost:** an hour: print the result first, and make the event
  retried or best-effort with a warning. **Decision:** none.

### IO-11. Small ones around a stopped or killed stage (sub-reviewer ran each)

- **`status` calls a killed session "running" for two minutes and blames hidepid.** After
  `kill -KILL` of a `stage create`: "running: ... process not visible from this account (/proc
  hides it: hidepid, or another PID namespace); its log is still being written". No end line, no
  `/proc/<pid>` and a log line younger than 120 s is classed `ProcessNotVisible`
  (`src/cli/status.rs:189-195`). The two minutes after an OOM kill are when the operator looks.
  An hour: probe the session's flock, which a dead process cannot hold.
- **A clean Ctrl-C is recorded as a crash.** The stopped stage says "the unfinished stage set was
  discarded" and leaves its row at `staging` (`src/staging/mod.rs:957-986`); the next command of
  any kind prints "recovered orphaned staging sessions" and writes a `crash_recovery` event
  (`src/db/mod.rs:612-636`). The audit trail shows a crash that was a stop. An hour: the stopping
  process holds the lock and can mark its own row.
- **`status` proposes staging a unit that is being staged** (`next: stage create u1 u2` while u1
  runs; running it is refused). An hour.
- **The admission lock has no deadline and can be held across an operator prompt** (traced:
  `src/staging/lock.rs:115-130`, `staging/mod.rs:1208-1221`). A second `stage create` waits without
  limit behind an unanswered question; it does log a wait line. No timer stages, so only two
  interactive commands meet.

**Ran and found sound (sub-reviewer):** the same unit staged twice at once (one staged, one refused
by name); `stage clean`, `stage clean --force`, `snapshot create`, `db backup`, `db fsck` and
`status` beside a live stage; `db import` refused naming the holder's pid and command; readers
beside a 40 s write-lock holder (none waited, none showed a raw busy error); SIGINT, SIGTERM and
SIGHUP during a 6,000-file stage (acted on within about 250 ms, tar reaped, partial slice removed,
`tmp` empty, exit 2); SIGKILL (tar died with the parent, every flock released, the next command
marked the set failed, `stage clean` removed the slice); `--jobs 2` with SIGTERM mid-run. tar
inherits no lock or catalog descriptor. Session logs are 0600, never fsynced, and a write error to
one never stops a command. A closed stdout pipe is exit 0 for the list commands.

## 4. Crash safety, step by step

"Process death" is SIGKILL or a panic; "host death" is power or a kernel crash. The catalog's commits
are durable (WAL, synchronous FULL; see IO-7).

**`stage create`**

| Dies | What is left | Who notices and repairs |
|---|---|---|
| before the `stage_sets` row | a `.tar-probe-*` directory in `<home>/tmp` | `stage clean` sweeps `<home>/tmp` (`clean.rs:1732`) |
| during tar | row `staging`; ciphertext slices, each synced with a row, or synced with no row yet; `<home>/tmp/.tar-list-*` (file names, 0600 in a 0700 directory); tar killed by the kernel (`PDEATHSIG`) | the next `db::open` of any command marks the set `failed` once its lock is free (`db/mod.rs:605-640`); `stage clean` removes the files by prefix; the next `stage create` makes a new set with a new id |
| after the last slice, before the finalize commit | the same | the same; the whole stage is redone |
| after the finalize commit | set `staged`, complete; report file and creation event may be missing | nothing to repair |

**`volume write`**

| Dies | What is left | Who notices and repairs |
|---|---|---|
| session directory built, `plan` not committed | an orphan directory of envelopes (ciphertext) under `staging/sessions/` that no row names | only `stage clean --force` (a process death skips the `RemoveOnDrop` guard); harmless |
| `plan` committed, nothing written | rows `planned` | `volume resume` says nothing to resume; the next `volume write` supersedes |
| inside data file k | process death: st's close writes a filemark after the partial file. Host death: the drive's buffer is lost, the tape may hold fewer whole files than rows say `written` | next open marks the session `interrupted`; `volume resume` repositions to min(cursor, files on the medium) and writes on (`store.rs:2730-2745`); a page left armed is cleared at the next open |
| after the last data file, before the seal | as above | `volume resume` seals |
| seal block on tape, its filemark not (host death only) | a seal with END OF DATA after it | **known, WP-4, filed not built:** resume refuses for ever; only an erase gets out. From st.c I agree with review 16's reading: the read after the block returns `-EIO` with `eof` unchanged, so `GMT_EOD` is not set |
| seal and filemark on tape, `sealed_at` not recorded | a sealed tape the catalog thinks is open | `volume resume` finds the seal at contact and records it, then confirms |
| during the confirm | `sealed_at` set, writes not `completed` | `volume resume` opens read-only and confirms again from its checkpoints |
| confirm committed, move and release not done | a counted copy at its old location, staging still held | nothing is wrong; `volume move` and `stage clean` finish it, and the audit's location count shows it until then. No command says "this write asked for --move-to and never got it" |

I found no gap where the catalog counts a copy the tape does not hold, and none where staging is
released before the commit that lets it go.

## 5. What I would cut, simplify or stop doing

- **`tar_create_reports.tar_stderr` as a write-only column.** Either print it (IO-4) or stop storing
  it. Today it costs a table and gives the operator nothing.
- **The ENOSPC arm of the read loops** (IO-8): a tolerance for something the driver does not do.
- Nothing else. In this area the cost to keep what exists is low; the fake tape, the budget suites
  and the stream reader each earn their place.

## 6. What I could not check, and what I would check next

- **Nothing was run on a drive.** Every statement about st rests on v6.12's source, and home2 runs an
  older kernel: read the same four places (st_write's EOM arm, the WEOF arm of `st_int_ioctl`,
  `read_tape`'s BLANK CHECK arm, `MTIOCGET`'s `GMT_EOD`) in home2's own kernel source once.
- **Whether the HP LTO-6 clears page 0x2E when read** (decides how much of IO-1 is the poll's).
  One check on home2: raise a flag (a cleaning-needed or a write-protected write), read 0x2E twice.
- **A full staging disk.** I tried to stage into a small tmpfs in a private mount namespace; this
  host refuses unprivileged user namespaces. By reading, a failed slice write is named with its path
  and errno and the set's files are removed (`files.rs:347-380`, `mod.rs:1936`); not run.
- **Files over 8 GiB, ids over 2^21, device nodes, `security.*`/`trusted.*` attributes:** need root
  or tens of GiB. The reader takes `size`, `uid` and `gid` from the pax records and refuses an id
  past 32 bits (`stream.rs:845-870`); a 96 GiB member is recorded as measured (#555).
- **`--jobs` above 1 under memory pressure.** A slice's cut is held in bounded 16 MiB budgets
  (`files.rs:PLAIN_BUDGET`, `CIPHER_BUDGET`), which I read but did not measure.
- **LBP on a device reset mid-session** (the page and the block size revert on the drive, st keeps
  the wire size). By reading it fails safe (EIO, one retry, then `interrupted`); LBP is frozen until
  after the drill (item 365 Q25), so I did not go further.
- Next, in order: IO-3's decision before the tag; IO-1 (a); IO-2 with its pin, then the same
  timing on `catalog rebuild`; IO-4; then one mhvtl leg that makes
  "blocks, then END OF DATA" so WP-4's fix has a real test (the fake cannot hold that state).

## Found sound or already known (not findings)

- **Already known:** WP-4 (above); WP-12 (the mtime rule on a first stage; the review17 binary
  already refuses it as DIRTY, seen in my runs); xattrs outside `user.*` are stored and not restored
  (item 365 Q11); sparse files are stored as their bytes (ruled; ran: a 20 MiB hole came back as
  20 MiB of zeros on disk, content identical).
- **Read and found sound:** `write_block_retrying`, `write_stream`, `write_blocks`, `filemark_error`,
  `TapeDevice::drop` (`src/tape/ioctl.rs`); `FakeTape` against st.c for rewind, space past END OF
  DATA, read at END OF DATA and the read-only open (its one known gap is WP-4's); `TapeStore::locate`,
  `reposition_at_most`, `blank_at_bot`, `eod_at_or_before`, `files_on_medium`, `locate_seal`
  (`src/store.rs`); `tar::command`, `write_list`, `create_args`, `TarStream::finish`, `TarOutput`
  (`src/tar/`); `stream::read` whole; `Cutter` whole; `write_slice_file`, `CipherSink`, `make_durable`
  (`src/staging/files.rs`, `mod.rs`); `stage_create_inner` whole; `archive::recheck`;
  `check_source_size`; `pipeline::write_verified`, `read_stage`, `hash_stage`; `ValidatedLayout::plan`,
  `run_entries` to the position update; `recover_orphaned_sessions`; `db_import`'s keep-then-rename.
- **By the health sub-reviewer (read, not re-read by me):** LBP's CRC is checked on every block read
  while armed and a short block is an error (`ioctl.rs:1139-1160`); the mode page's bounds; arm,
  rearm, disarm and the leftover clear; READ POSITION's parse; every sg child is run to completion
  with stderr kept; a page longer than its allocation is detected; the sweep cannot change a
  command's result; a contact row left open by SIGKILL is treated conservatively by its three
  readers. No Rust-level timeout bounds an sg child: a hang is bounded only by the tool's own SG_IO
  timeout.
- **Ran and found sound:** files vanishing, growing or turning into a symlink between the pre-check
  and tar's read (each refused, naming the file); an unreadable directory at `snapshot create`
  (named, with the errno); the scheduled scripts' exit-75 handling (read).

## How this review was run

- Read-only. Nothing in the repository, a worktree, `~/.tapectl` or a device node was touched. No
  cargo, docker or sudo.
- The binary ran only with `TAPECTL_HOME` in throwaway homes under my own directories in the session
  scratchpad (`io`, `io-l1check`) and the two sub-reviewers' own. All are removed.
- **`setup` was never run**, by me or by either sub-reviewer (homes were made with `init`). I checked
  after the warning: there is no `~/.config/systemd/user/tapectl-*` and no `~/tapectl-backups`.
- One state was made by hand: a tar wrapper script named in a throwaway `config.toml` (`[tar]
  binary`), to remove or change a file between the pre-check and tar's read. No sqlite3 write was
  made to any catalog; sqlite3 was used to read, and a Python process to hold a write lock.
- Two things were refused and not worked around: an `rm` with a relative glob (blocked by the safety
  check; I rebuilt the directory another way), and `unshare -Urm` (not permitted on this host), which
  is why the full-staging-disk case is unrun.
