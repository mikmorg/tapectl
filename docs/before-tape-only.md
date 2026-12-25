# Before a unit is tape-only

Marking a unit tape-only says the tapes are enough and its originals may be deleted. tapectl
checks the unit's copies and places when you mark it. It cannot check the rest, so tick every
line here first. One line not ticked: keep the originals.

The page says four copies because that is the default: a tape-only unit needs its copy floor
(`min_copies`, 2) times `[compaction] tape_only_safety_multiplier` (2), in two places. That
setting ([configuration.md](configuration.md#compaction)) is the knowing way to ask for fewer:
at 1, two copies are enough for every tape-only unit. Where your policy asks another number,
read that number here.

```bash
tapectl config set compaction.tape_only_safety_multiplier 1   # only if two copies are enough for you
```

**The tapes can be read by someone else**

- [ ] The drill passed, on tapes written by the tagged release you run: another person, with one
      envelope's paper, restored a whole tape and it equalled the originals.
- [ ] One tape was read in a second drive, not the one that wrote it.
- [ ] All four copies were written with `--full-confirm`, so every file on each was read back.
- [ ] The four copies are in two places: `tapectl report copies` shows them there, and you
      have seen the cartridges on both shelves. The catalog moves a tape when its write ends,
      with the tape still in the drive.

Copies 3 and 4 need a word to the writes before them. Until the unit is marked its floor is
two copies, and the write that reaches it releases the staged slices. So keep them on copy 2
and on copy 3, and let copy 4 release them:

```bash
tapectl volume write LABEL2 --init --full-confirm --move-to PLACE-B --keep-staging
tapectl volume write LABEL3 --init --full-confirm --move-to PLACE-A --keep-staging
tapectl volume write LABEL4 --init --full-confirm --move-to PLACE-B
```

If copy 2 is written and the slices are gone, stage the same version again first, while its
folder is as the snapshot saw it, and write copies 3 and 4 as above. A bare `stage create`
has nothing to stage then; name the version, which `tapectl snapshot list --unit UNIT` shows:

```bash
tapectl stage create UNIT --version N
```

Do not raise `min_copies` to 4 to get there: a tape-only unit's floor is `min_copies` times
the multiplier, and it would ask for eight.

**The keys and the catalog survive this machine**

- [ ] The Heir Kit is made after the last write, printed, sealed and dated, with the escrow
      secret on its paper, and stands in two places.
- [ ] A `tapectl db backup --include-keys` copy is off this host, kept as carefully as the keys
      it holds, and was restored once on another machine
      ([What your backups contain](keys-and-recovery.md#what-your-backups-contain),
      [runbook D](keys-and-recovery.md#d-restore-the-catalog-from-a-db-backup-copy)).

**Somebody will be told**

- [ ] The backup and audit timers are enabled: `systemctl list-timers 'tapectl-*'` (with
      `--user` for a `tapectl setup` install) shows each with a next run.
- [ ] The ping of each was seen to arrive, and an alert reached you
      ([install.md](install.md#7-the-timers-and-the-operator-wrapper)). A `tapectl setup`
      install's two units send no ping, so nothing tells you of a failed run: tick this there
      only when you look each week yourself (`systemctl --user --failed` names a failed unit,
      `journalctl --user -u tapectl-backup -u tapectl-audit` shows the runs).
- [ ] You read `tapectl status` and `tapectl audit` once a week: a warning pings as success.

**The originals**

- [ ] They are still on disk, and stay there until every line above is ticked.

Then check the files against their checksums once more, and mark the unit:

```bash
tapectl unit check-integrity UNIT
tapectl unit mark-tape-only UNIT
```

The second asks before it goes on when the unit is short of its copies or places, when its
folder changed since the snapshot, or when its newest version is on no tape yet; answer no
then. No command marks a unit active again, and `audit` and `report dirty` no longer say when its
folder changes, so mark only what you have finished with. [Mark Tape-Only](operator-guide.md#mark-tape-only) says what it checks.
