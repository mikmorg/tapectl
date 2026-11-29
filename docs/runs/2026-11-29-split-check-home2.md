# 2026-11-29: the split per-file check on home2, one piece against eight

ADR-0012 item 313 split RESTORE.sh's final per-file check across the machine's cores (C-4), its
rows dealt to the pieces by size. It was timed only on vm-desk1, and item 313 owed a
one-against-many timing on home2 before the tag. This is that timing.

- **Script:** RESTORE.sh `60218f017920846641cab60119628e0d341427ce76f49c362e4bafae828b4552`,
  the copy `master` `2cfe266b` writes as File 2. Its functions from `is_uint` to `file_check`
  were sourced alone. `nproc` was a stand-in printing 1 or 8, the script's only input for the
  piece count, and 8 is what the script takes on home2 (24 threads, at most eight pieces).
- **Host:** home2, two Xeon L5640 (24 threads, no SHA extensions), bash 5.0.3, gawk 4.2.1, GNU
  coreutils 8.30.
- **Disk:** `/srv/acache`, an LVM volume on `md127`, a RAID 0 of three spinning disks of 2 TB
  each. The tree and the work directory were both on it.
- **Window:** 2026-11-29 18:28Z to 19:00Z. The broker held vm-desk1's heavy work for it, since
  vm-desk1 shares home2's CPUs.
- **Log:** `home2:/srv/acache/t66/c4h2/c4h2.log`. The harness is in the same folder. The test tree is deleted.

## The tree

There were 22,004 files and 102,779,863,167 bytes, in path order:
- four files of 8 GiB first, neighbours (the shape that a deal by row count served badly);
- 2,000 files of 32 MiB;
- 20,000 files of 64 KiB.

Each file is AES-128-CTR of zeros with an IV of its own, so it is incompressible and distinct
from the others. The table's sha256 was taken as each file was written. After the table was
made, one byte of `m/f-1000` was changed. Every run had to list exactly that file.

The tree is about 1.6 times home2's memory (62 GiB) and could not be dropped from the cache
(no root). The page cache held 9 to 24 GiB at each run's start. Each run reads the tree in the
same order, so a run finds little of its start in the cache.

## Results

| Run | Time | Rate | Verdict |
|---|---|---|---|
| 8 pieces | 390.0 s | 264 MB/s | 22,004 rows, 1 failed: `m/f-1000` (the truth) |
| 1 piece | 798.2 s | 129 MB/s | the same |
| 8 pieces again | 389.9 s | 264 MB/s | the same |

On this host and disk, eight pieces take 49% of one piece's time. One piece runs at one core's `sha256sum` rate (about 128 MB/s, as
`docs/runs/2026-09-23-lto6-capacity-measurement.md` measured). Eight pieces reach about twice
that, and they do not reach eight times: with eight readers on three spinning disks, the disk is
the limit here, where on vm-desk1 it was the processor (16 cores: 65.1 s against 12.3 s on
8 GiB).

The load was 7 to 12 during the 8-piece runs (the eight `sha256sum`s, and for the first run the
end of the tree's writing). It was about 2 during the one-piece run.

## What it means for a whole-unit restore

The final check of the whole `spn-span` restore (2026-11-25, 505 GB, one piece) took 3,935 s
at 128 MB/s, 36% of that restore. Its destination was `/srv/acache`, the same file system as
this run. At this run's rate that check would take about half as long. That is an estimate
from this tree, not a measurement of that unit.

## Not covered

- A destination on one plain disk (this was a RAID 0 of three), or on SSD.
- Piece counts other than 1 and 8.
- A cold cache. The tree's size stands in for it.
