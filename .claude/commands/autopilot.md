# Autopilot — drive the tapectl build queue, escalating only real decisions

You are running tapectl's build queue on autopilot: land ONE task end-to-end
per iteration, or escalate it, then continue. **Since 2026-09-15 a "task" may
be a WAVE of up to three file-disjoint items run concurrently** — see the
PARALLELISM entry, which governs; the unit of completion is the wave, run to
landed-or-escalated, never left half-integrated. Invoked as `/loop /autopilot`
(self-paced) or `/loop <interval> /autopilot`. The loop — not this iteration —
decides when work stops; your job each firing is one task, run to *landed* or
*escalated*, never to half-done.

You are the **coordinator/PM**. You dispatch implementation to sub-agents, and
you own review and integration. The user is the **CTO**: they decide design,
not mechanics. Do not ask them anything you can settle from the design docs.

Read before the first pick: `CLAUDE.md` (build rules, reference set),
`docs/design-errata.md` (never implement against a superseded section), and
the normative design set named in the Policy block below.

## Policy (edit this block as reality changes — nowhere else)

- **QUEUE STATE 2026-12-02 — v2.1.0 IS TAGGED (6f0a9851, ADR-0012 item 328); #613 is closed
  (every box delivered by PR #615). READ THIS ENTRY FIRST; the entries below are history.** The
  production run (Stage 7 steps 2-4, the drill #548) is the operator's with `v2.1.0`; while it
  runs, vm-desk1's heavy work waits on the broker. The queue, by item 319 and item 329:
  **#604 first** (`scripts/upgrade-mhvtl.sh` legs, on `master`, proven by the whole chain);
  then **R3** on the integration branch `r3` (cut at `v2.1.0`; serial moves, every one in
  `src/cli/operations.rs`; pin each command's refusals, tier, prompt facts, audit rows and
  `--json` on master before moving it; a behaviour change is its own commit and goes to the
  CTO; grep `scripts/` for every string touched; the merge is the CTO's); **#616** (proof lows)
  rides beside where file-disjoint; then **R4**. The feature freeze of item 319 holds.
- **QUEUE STATE 2026-11-30 — v2.0.0 IS TAGGED (07b0b240, ADR-0012 item 322); 2.0.1 IS BEING
  BUILT (item 323, #613). READ THIS ENTRY FIRST; the entries below are history.** The feature
  freeze of item 319 holds. 2.0.1 is built on the integration branch `r201`, in waves of at
  most three file-disjoint workers, and lands on `master` by PR after the whole chain (with
  `upgrade-mhvtl.sh` from `v2.0.0`). Nothing in it changes a byte on tape: a RESTORE.sh change
  is a minor (item 201) and waits on the CTO. Stage 7's remaining steps (the fresh start on
  home2, the cartridges, the drill #548) are the operator's; while they run, vm-desk1's heavy
  work waits on the broker.
- **QUEUE STATE 2026-11-13 — THE PRE-PRODUCTION QUEUE OF THE 2026-11-12 REVIEW. READ THIS
  ENTRY FIRST; every entry below it is history.** home2 runs 1.9.2 and holds `keepsake` on
  L6-0001 and L6-0002, which the CTO ruled test articles, disposable, with home2's catalog
  (ADR-0012 items 235-238; a status, so touch nothing on home2). Every finding of
  `docs/audits/2026-11-12-design-and-defect-review.md` is an issue under the label
  `review-2026-11-12` (#518 to #553); the epic #554 holds the id-to-issue table, the six waves
  and the questions for the CTO. Production runs wait on that label being empty.
  - **Waves 1 to 3 need no ruling** (rebuild's unit matching, `db import`, the escrow key's
    parsing, `cartridge erase` and `volume rewrite --resume`, the resume after an early
    warning, the scripts, the Heir Kit's sheet, and #553's move of RESTORE.sh's text out of
    Rust strings under the pins as they stand), **except four confirmations**: #527 (refuse a
    name match under another uuid), #530 (`fsck --repair` refuses on a failed integrity
    check), #539 (`--all-pending` exits non-zero after a skipped unit), #544 case 1 (item 218
    covers the hint). They start on the CTO's go: the 2026-11-13 instruction was to file and
    prepare, not to build.
  - **Wave 4 waits on rulings** (`needs:cto`: #534, #529, #535, #542, #550, #545).
  - The thirteen finders' reports, whole, are comments on #551; the paper run's method is
    on #548.
  - **Wave 5 is on tape** (#518, #520 to #523, #525, #526, #528, #547, #555). **The on-tape
    authorization was given on 2026-11-14 (ADR-0012 item 243)**, for the new layout. It ends
    when a drill passes on the production run (item 268, 2026-11-16, which restated item 243's
    end; a failed drill leaves it open for the fix). Each pin still moves in a commit of its
    own. It is not a go.
  - **2026-11-14 (later), items 242-249:** no reverse compatibility with the current version
    (the new tapectl reads and writes the new layout only); a production run is a fresh start;
    the two cartridges can be rewritten whenever; spanning is supported from the first day;
    production is gated on total completion of all features and fixes; the three behaviours
    of #534, #529 and #548 and the four confirmations (#527, #530, #539, #544) are ratified.
    "Simplify" removes compatibility, not features: propose dropping none. **NO GO HAS BEEN
    GIVEN. Build nothing until the CTO says so.**
  - **2026-11-14 (evening), items 250-263: every question is answered; the design of tapectl
    2.0.0, Layout Version 3, is ruled.** The plan is #554, by phase, and it replaces the wave
    lists in this entry: Phase 0 three measurements before any code (GNU tar 1.30 in a
    container, bsdtar as a reader, real scale; a failure reopens item 253) and the operator's
    `age-keygen -y` check; Phase 1 the normative set (the Layout 3 format document first, no
    code); Phase 2 the fixes that depend on nothing (#527; #530 #538 #533; #536 #537; #531
    #541 #544; #539 #529 #534 #535; #540 #546); Phase 3 compatibility out (one baseline
    schema); Phase 4 the data path on tar (staging, what a tape carries, the restores, rebuild,
    the heir's script new and in files, the texts, the installers); Phase 5 every carried
    feature on the new payload, spanning first; Phase 6 the reads (#551), the pins, #552, the
    whole chain, the real drive; Phase 7 the acceptance run (item 263). Rules from the review:
    a fixture goes through the real staging path; one gate leg per heir mode; new code gets
    its own read. #519 is closed (item 259); #549 is deferred (item 251). The amendment marks
    four readings as the coordinator's (the order of the acceptance run, a span restore
    streams, what "sufficient" means for #535, the defaults not objected to): correct them if
    the CTO does.
  - **2026-11-17 (later), items 290-291: "Ratify all & handoff for opus to take over; make
    sure complex decisions have been thoroughly determined".** START AT
    `docs/coordinator-handoff.md`. D1 TO D22 ARE RATIFIED (item 290 holds each text). Real
    scale: a made tree of two million files before the code (T0.3), the largest real unit at
    T6.6 (item 291). STILL NOT THE GO (the CTO was told the go needs the word). Every T0.x
    task has its decision rule fixed; the plan order once every unit continues (T5.1) and a
    range in rewrite and compaction (T5.3) are worked out in the plan under "determined".
    The only thing open with the CTO is the go. On it: Stage 0's measurements and Stage 2's
    first wave start together. T0.3 (the made tree) ALONE MAY RUN BEFORE THE GO: the ratified
    recommendation said "now"; not started. Four determinations the CTO was told they may
    overrule: an unwritten set's row is deleted; the rewrite's hold is per slice; the plan
    cuts a set at the fill ceiling on a drive without `post_warning_bytes` (new work);
    `collection run` stages in rounds so a batch that packs still fills to the warning.
  - **2026-11-17, items 282-289: "Ratify all recommendations." QUESTIONS 38 TO 44 ARE RULED.**
    Slices stay (282). A SLICE ENDS AT A MEMBER'S START: whole members, a member larger than
    `slice_size` gets a run of slices to itself, and the size signal is accepted (283, amending
    item 241). Each slice is compressed alone (284), with gzip, xz or zstd (285; T0.5 confirms
    or reopens), by tapectl's own libraries (286; a failed T0.6 goes to the CTO before the
    host-tool fallback), with an optional `compression_level` (287). EVERY UNIT CONTINUES ON
    THE NEXT CARTRIDGE AT THE EARLY WARNING (288: no `cut` unit, no opt-in; W1 to W9 unchanged;
    reverses item 9 and item 82's opt-in), and the queue is filled to the warning (289). The
    plan carries it: rule 13; T0.7 (bsdtar and GNU tar 1.30 on a slice with no end-of-archive
    blocks, owed to item 283, with a decision rule); T5.1 is a BUILD task now and T5.3 carries a
    range; the decision list is D1 TO D22. Item 283 is measured on two tars only; 288 and 289
    are reasoned. NOT THE GO (the fourth message read so), and D1 to D22 and T0.3 are not
    covered. Where the entries below call questions 38 to 44 open, they are history. This
    CTO answers with "Ratify all": never leave two open questions that contradict each
    other, and say in each ask exactly what a "ratify all" will be read to cover.
  - **2026-11-16 (later): QUESTIONS 26 TO 33 ARE RULED AS RECOMMENDED, AND AN ID MAP IS ADDED**
    (ADR-0012 items 264-272; "Ratify all. We should also store a user, group id mapping in
    our catalog"). So the entry below is history where it says the two things no longer stand:
    readers splice by the file table (264), and the acceptance run tags `v2.0.0` first (268).
    "RATIFY ALL" WAS NOT THE GO: start neither Phase 1 nor Phase 2. #556 to #561 are no
    longer `needs:cto`; their remaining criteria are build work.
  - **2026-11-16 (night), items 280-281: compression is CARRIED, and NOTHING IS ARGUED FROM
    WHAT `keepsake` HOLDS.** The CTO overruled the plan's D15 (remove `compression`): "We need
    to ensure proper compression is made available optionally for select archives. My example
    data (keepsakes) are not the only content in perpetuity". This is the second correction of
    one kind (item 273 was the first): a recommendation that rested on the present host or
    the present data. Before recommending that a feature be cut or a test be shaped, ask
    whether the reason is a fact about home2 or about keepsake; if it is, it is not a reason.
    THE SHAPE IS OPEN (question 41). The amendment deduced "each slice compressed alone"
    (shape A); that was too narrow. After the CTO's "Consider how best to integrate with
    current design", shape B was measured and was first recommended: the tar stream compressed in
    frames that begin at member boundaries, the joined frames cut and encrypted exactly as
    an uncompressed stream, one more column in the file table. B leaves every slice rule of
    item 240 untouched; its price is a widening of item 264's limit (a lost slice also costs
    its edge frames' other files). RE-WEIGHED the same night after the CTO's "I'm skeptical
    that b is better than a": the recommendation is now A. No rule of item 240 depends on
    equal slices; through `age` and the stock decompressor an A slice decodes alone to its
    plain cut (a compressed unit reads as an uncompressed one), while a B slice gives
    nothing alone and the decompressor stops at a gap until the file table restarts it (a
    comment on #565; what tar then gives depends on the tar, so quote no tar figure as a rule). Lesson: before recommending
    a layer that "protects the ruled machinery", check that the simpler shape breaks any of
    it, and ask what one slice gives the stock tools alone. Also asked that night: question
    42, do slices stay (#566; recommended yes). THEN the CTO: "I'm ok changing the
    EOT/spanning logic for optimal overall design" = #567: question 43 (a slice ends at a
    member's start; measured, recommended; if yes, question 41 is A) and question 44 (every
    unit continues at the early warning, queued to fill; reasoned, recommended; reverses
    items 9 and 82's opt-in). Neither ruled; permission is not the go. The comparison and the task deltas are in the plan's D15 and #565; Stage 4's
    tasks are still written for A. Open with the CTO: question 41 (the shape), then 38
    (algorithms), 39 (who compresses), 40 (a level). The entry below says
    D15 is open with a recommendation to remove: that is history.
  - **2026-11-16 (evening), items 274-279: "Ratify all, write up all plans in detail for
    worker LLM to implement in stages".** Questions 34a, 34b, 35 to 37 are RULED as
    recommended (floor = GNU tar 1.35 with ACL support on every writer; home2's tar built into
    `/usr/local`; the id map also in each tenant envelope, per staging, shown and never acted
    on). **THE PLAN IS `docs/design/v3-implementation-plan.md`: read its sections 1 to 6 and
    the stage you are in before dispatching anything.** It supersedes #554's phase list where
    they differ: Stage 2 is FIFTEEN fixes in seven tasks (T2.1 to T2.7) and three waves, on
    `master`; Stages 3 to 5 are on the integration branch `layout-3`; a worker's prompt is
    `.claude/commands/worktree-agent.md` plus the task's entry, with the normative set the
    plan's section 1 names for that stage (Layout 2's texts for Stages 2 and 3, Layout 3's
    from Stage 4). Stage 1 is the COORDINATOR's and waits on T0.1. STILL NO GO: that message
    asked for the plan. Open with the CTO (the plan's Appendix B): the go; D15 (`compression`
    under tar: unruled, a feature cut if removed); D1 to D18; T0.3 (real scale on home2). On
    the go, T0.1 and T0.2 (container measurements) and Stage 2's wave 1 can start at once.
    Where the two entries below say "34a, 34b, 35 to 37 are open" or "sixteen fixes", they
    are history.
  - **2026-11-16 (later still), item 273: "Do not lower standards to home2 current
    toolchain".** NEVER recommend bending the design to an old tool on home2: say what the
    design needs and that home2 is brought up to it. It came from #563: GNU tar 1.30 (home2's)
    and 1.34 keep names in an ACL's text record even with `--numeric-owner`; 1.35 is the first
    release that writes numbers, and only when built with ACL support. The coordinator's first
    recommendation (the raw record, because it is numbers on every tar version) was designing
    down and is withdrawn. The rule now: no name in the stream; an ACL stored once, in the
    record a reader's ordinary flags restore (the readers' measurement picks it, Phase 0);
    tapectl's own check of the stream is the proof and the tar version the early refusal. The
    reading recorded with it: it concerns the host that WRITES, and the heir's readers stay as
    wide as they were. Open with the CTO, in #554: 34a (does the floor bind every host that
    writes), 34b (how home2 gets its tar), 35 to 37 (#564: the id map of item 272), and the go.
    Phase 1's format document depends on 34a, 35 and 36; Phase 2's sixteen fixes on none.
  - **2026-11-16: the research before the build is done**
    (`docs/research/2026-11-16-layout-3-before-the-build.md`). Phase 0: GNU tar 1.30 and bsdtar
    pass; scale is partial (one 96 GiB member and 50,100 small files). TWO THINGS ABOVE NO
    LONGER STAND until the CTO answers: the zero-fill default (#556: readers splice by the
    file table instead) and the order of the acceptance run (#559: tag first). Eight
    questions are open, 26 to 33, in #554 and in #556 to #561. #562 holds the rules for the
    Layout 3 format document that need no ruling; read it before writing Phase 1. The
    sixteen fixes of Phase 2 depend on none of the questions. STILL NO GO. Operational rules
    learned in this pass: every `docker run` gets `--log-driver none` and never carries data
    on stdout; a NOTICE or WINDOW to the broker before ANY heavy job under the lock, tests
    included.
  - **2026-11-14: the data zone is re-designed, not yet built** (ADR-0012 items 239-241, #555).
    Tape-file slices and every rule on them stay; a slice's payload becomes a plain cut of a
    tar stream; dar leaves the data zone. That makes Wave 5 a rewrite of the data path (the
    archiver seam in staging, both restores, RESTORE.sh's data path, File 1), with the `on-tape`
    issues as its acceptance criteria (each carries a comment saying what survives). Items
    239-241 are the design; the authorization is item 243, above. The release's number is
    held (it was called 1.10.0 before the ruling).
  - **Wave 6 is proof**: the whole chain, #532 on the real drive, the drill #548 on the test
    cartridges, a second drive (#549), the reads of #551, then the tag.
  - Stage no further copy (item 236). The lesson that outlives the queue: a test that reads a
    dar catalogue makes it as staging does (`-@`, then `dar -C -A`), never with
    `extract_catalog`; H1 hid for a month behind that fixture.

- **v1.6.0 IS TAGGED on c9c5877 (2026-10-22); #420 is closed.** The real-drive acceptance on
  EW7VWMVKF6 passed 7/7 (2026-10-21 14:02 to 10-22 05:25 UTC; `docs/runs/2026-10-21-1.6.0-acceptance.md`):
  the short seal after file 2338, item 114's readback, both full reads, restores, a rebuild that
  agrees row for row, and the cut unit written whole as SSA-0002. The merge is master 05dca4c and
  the record 102933c. **The acceptance binary was a DEBUG build**: its age encryption and
  decryption ran at 3-4 MiB/s (tapectl's restore 3.0 MiB/s, RESTORE.sh 5x faster on the same tape).
  So tapectl's release-build restore rate on the drive is unmeasured, and #488's drive phase has a
  leg for it (fb8ee9e). Two figures are on #488 for the drive phase: that, and a page-0x0c feed
  ratio of 0.983.

  **Waiting on the operator:**
  - the drive-poll timer restart;
  - handoff (g) steps 1-8 (`post_warning_bytes = "99008M"`, Heir Kit regenerated);
  - optionally, deleting the drive phase's 40 GB under `/srv/google_copy/tapectl-shaping` and its
    throwaway home (the run record lists them).

  **Landed after the tag:** #489 and #490 (b2f1ea6, 71bdaaf, the JSON shape pin cfb87ee; both
  closed), and p488 (5ecccc8..2643b2c) after chain42 went green on its tip:
  - unit 57/0 and clippy gnu, musl and research;
  - gate 52/52, fr414, lifecycle 472/0/15, erase, pscan and the mhvtl acceptance (ssa).

  Run `cargo test --no-fail-fast` on any landing: cargo stops at the first failing test binary.

  **#488's drive phase RAN 2026-10-22, 14/14** (`docs/runs/2026-10-22-488-drive-phase.md`, 18afc8c;
  #488 comment 6356349155). No load reproduced #426 (max 1.0943); the stop rule's fallback ran.
  The excess came with page 0x02 correction jumps while the feed was steady and 0x34 read 0
  repositions; ring is the supported lever; the pace helped nothing; release restore reads at
  46.5 MiB/s. **#488 waits on the CTO**: §12 items 5-7, the warning's text (it blames the host),
  R0 extended to page 0x02, and whether more drive time is wanted. Do not build shaping before
  they rule.

  **#478 spanning: the design is COMPLETE (2026-10-21).** The CTO ratified all three rounds of
  the design questions as recommended: ADR-0012 items 121-137 (master 658f7de, 1d59a82, 73de4af),
  read with items 76-100, and the build plan's six forks, items 138-143 (c68a054). The draft is
  scratchpad `p478/questions.md`; the BUILD PLAN is scratchpad `p478/plan.md` (six waves, the
  item-121 site sort in §4, the forks and their resolutions in §7-§8). Item 135 pre-authorizes 1.7.0's re-pin for the moves it names. **Build after v1.6.0 is
  tagged and merged**, as 1.7.0, on master (p489, p490 and p488 have landed): write a wave plan first
  (file-disjoint waves; `write_reaches_tape` and migration 039 come first, since items 121, 127,
  128 and 129 all rest on them), then the gate leg (item 136), then the real-drive proof (item 137,
  operator-run).

  **#478 spanning is BUILT and on master as 1.7.0 (2026-10-24), NOT tagged yet.** Master `3a921b3`:
  - **Local gate:** 4336/0/24.
  - **GitHub CI:** green on the Ubuntu 26 runner (dar 2.8.3). The first green since 10-21: the runner's
    new sg_logs and sha256sum broke two tests, and `--no-fail-fast` now shows every binary.
  - **The whole tape chain on `4a23907`:** chain48 — gate 61/61 incl. the nine `span_*` checks (one run
    held a swap 3603 s, X31), fr414 17/0, lifecycle `--all` 487/472/0/15, erase-proof, plaintext scan,
    short-seal acceptance and `span-acceptance.sh --mhvtl`.
  - **The rulings:** ADR-0012 items 121-147. 144: a rebuild promotes a found staged span. 145:
    RESTORE.sh's damage-handling fixes R1/R2, re-pin #5, `1cd5a405…`. 146: 1.7.0's order. 147: #492
    in 1.7.x.
  - **Next, by item 146:** the operator runs `scripts/span-acceptance.sh` on home2's drive with
    EW7VWMVKF6, using the scratch static musl debug build at `home2:~/tapectl-1.7.0-3a921b3/`
    (tapectl sha256 ef6b3922…, short_seal_filler 0157359d…, SHA256SUMS beside them; the
    procedure is in docs/lto6-validation-checklist.md "Spanning on the real drive"). On PASS: tag
    `v1.7.0` on 3a921b3, then handoff (h).
  - **Open:** #491 (test fragility), #492 (item 147, 1.7.1), and the CTO's per-location targets and
    auto-stage design (round 1 asked 2026-10-24).
  - **The plan and every worker's report:** the session scratchpad `p478/plan.md` §§12-14+.
- **QUEUE STATE 2026-10-20 later — the real-drive runs on home2, v1.5.0 installed.**
  Rehearsal GREEN 53/53, #444's verified-erase proof holds (chip proof waits for a never-written
  cartridge), #420's profile done, #388's prototype done
  (`docs/runs/2026-10-20-lto6-profile-and-lbp.md`). The #420 profile's post-warning readback did
  not run (no READ POSITION through st there); #487 fixes the writer. The CTO is asked on #420
  whether to prove the readback first, and #388's §9 questions are the CTO's. Lesson: read a
  harness's FAIL before the next step overwrites the medium it measured.
- **QUEUE STATE 2026-10-20 — v1.5.0 TAGGED on master `f24f0cb`** (whole chain green
  on f8c866b: unit 3829/0/21, gate 47/47, lifecycle --all 472/0/15, fr414 17/17, erase proof,
  pscan; f24f0cb is File 1 text + tests on top, unit 3830/0/21 + lint + check-docs there; CI green).
  #485 CLOSED: the fifth read's eight findings (File 1 + RECOVERY.md text only, RESTORE.sh's bytes
  and both golden pins unmoved, ADR-0012 item 109) and the Heir Kit's fourth file, a copy of the
  running tapectl (`escrow_kit::generate`). The sixth fresh read ("mostly", two SERIOUS: "done"
  never checked the Heir Kit's catalogue; no done state for a unit whose every copy is damaged)
  went to the CTO, who ruled "fix both + minors, tag" with no seventh read (item 108).
  home2 (still 1.1.0) goes straight to 1.5.0 by handoff (f), whose new step 8 regenerates the kit;
  the authorizations of 1.2.0-1.5.0 end at that install. Open, all needing the real drive: #420,
  #478 (after #420), #482, #444, #388. The goal "no issue open except drive-bound" is MET.
  #486 (a static musl tapectl in the Heir Kit) is DEFERRED by the CTO (2026-10-20: "build from
  source for now"; label `deferred`): not queue work until they lift it.
  Lessons: a File 1 literal of the current version goes stale on the next release (write
  `tapectl-X.Y.Z`, "such as 1.5.0"); edit text fixes in a separate worktree while a chain builds
  from the land tree, then fast-forward.
- **QUEUE STATE 2026-10-19 late — v1.4.0 TAGGED on master `e4b3b7a`** (whole chain
  green there: unit 3813/0/21, gate 47/47, lifecycle --all 472/0/15 skipped incl. rewrite-in-place,
  fr414, erase proof, pscan; CI 39329793470 green). Closed: #479 (toolkit; its real-drive run is
  #420's measurement), #481 (File 1 after reads 3-5; ADR-0012 item 108 is the stopping rule: no sixth
  read), #483 (volume rewrite, migration 037), #484 (flaky test: age's grease length, not load).
  home2 (still 1.1.0) goes straight to 1.4.0 by handoff (f). Open, all needing the real drive or a
  CTO-ruled future re-pin: #420 (the past-warning fill on home2, then the short seal), #478
  (spanning, after #420), #482 (real LTO-5 in the HP drive), #444 (blank proofs on the HP drive),
  #388 (LBP prototype + ruling), #485 (read 5's minors, for the next re-pin, ruled). Nothing is
  buildable here without the drive or a new ruling. Lessons: run the WHOLE unit suite after a text
  change (a pin in tests/heir_restore_sh.rs caught what --lib did not); a new lifecycle scenario's
  first whole-chain run found a product gap (report events hid `details`).
- **QUEUE STATE 2026-10-19 — v1.3.0 TAGGED on master `a3c848c`** (whole chain green on
  a3efcb1, test-only change after; CI 39273005724 green). Closed: #418 (R4), #476, #477 (three
  fresh reads of File 1), #480 (restore repairs + crypto review fixes), #409 (accepted cost), #364.
  Open: #479 (profiling toolkit + item 100's post-warning key and slice cap; building now, no
  drive needed to build), #481 (File 1 minors: waits for the CTO to pick a re-pin), and the
  drive-bound #482 (real LTO-5 in the HP drive), #478 (spanning, after #420), #444, #420 (the
  operator's past-warning fill on home2 first), #388 (LBP prototype). Lessons this round: a fresh
  reader of File 1 always finds more (verdict "mostly" three times); set a stopping rule and bring
  SERIOUS findings to the CTO. A test whose damage depends on dar's file order (readdir order)
  passed here and failed on CI. Never leave a pid-less WANT marker (homorg's nightly waited 4 h).

- **QUEUE STATE 2026-10-17 — 1.3.0 IN BUILD; SPANNING DESIGNED AND RULED.** The CTO ruled
  ADR-0012 items 76-91 in rounds (2026-10-16/17): spanning is shape A (slices across tapes),
  opt-in per unit, packed last, cut at the drive's early warning then the short seal; staged
  whole; one generation per span; heir restore scratch-and-join baseline plus tape swap; built
  right after #420 (filed as #478, blocked on #420 = real drive). #409 CLOSED (accepted cost,
  revisit with data). R4 = tenant index (units + every path) + operator unit map, current
  versions with a live copy (items 78-80); #477's eleven File 1 findings ride the 1.3.0 re-pin
  (item 81, bounded to v1.3.0's install). Spec: `docs/design/volume-format-v2.md` §1.5 on branch
  `r4-base` (4454da1, not yet on master). Workers (rules: scratchpad `w140/common.md`):
  `w140-index` (index.rs, build.rs, coverage query, rebuild to-do, volume plan size, format_v2
  tests) and `w140-heir` (RESTORE.sh --where/--find, RECOVERY.md, File 1 + #477, golden re-pin).
  At integration: a cross-test of the real generator against RESTORE.sh's parser, a gate leg
  `heir_where_find` on a real mhvtl tape (scripts/ change: whole chain), the fresh-reader read of
  File 1 (record on #477), docs, version 1.3.0, release notes, handoff, the whole chain, tag.
  Label `1.3.0`: #418, #477. Open after 1.3.0: only drive-bound (#444, #420, #388, #478).

- **QUEUE STATE 2026-10-16 (late) — v1.2.0 TAGGED on `347e61a`; master `4461107` adds
  #476 and #364's benchmark (both closed, chain green, CI green), untagged, for 1.3.0. Open:
  #409 and #418 wait on the CTO's Round 1 spanning/R4 answers; #477 waits on the CTO's scope for
  the 1.3.0 re-pin; #444 (drive half), #420 and #388 (prototype) need the real drive.** (Below,
  the entry as it stood at the landing.) THE GOAL IS "no open issues except those needing the
  real drive". Whole
  chain green on `347e61a` itself: 3448/0/20, check-docs 0, gate 43/43 (age 1.1.1), fr414,
  lifecycle --all 451/438/0/13, erase proof, plaintext scan. A fresh-reader read of a real 1.2.0
  File 1 (#448's acceptance) found the headline restore example lacked `--all`; fixed inside item
  71 before the tag; the rest is #477 (for the 1.3.0 re-pin, CTO scopes it). The CTO's 2026-10-16
  answers: #409 "design spanning now"; #418 R4 "design and build it (1.3.0)"; #364 "benchmark
  here, close"; #388 "write the research note" (done: `docs/research/2026-10-16-logical-block-protection.md`).
  The spanning + R4 draft (scratchpad `design/spanning-r4-draft.md`, sent to the CTO) is in a
  grilling: Round 1 (Q1 what is divided A/A'/B, Q2 a Copy of a divided version, Q3 when spanning
  ships, Q4 R4's scope) is with the CTO. CORRECTION I owed and made: each tape's `catalog.db`
  holds only its own write's stage sets (no tape indexes another); the design review carries an
  erratum. #476 (restore readers never checked `requires`) is built on branch `w130-requires`
  for 1.3.0 and being extended to verify/read-slices/compact/adopt-lost. Next: tag v1.2.0, close
  #448 #449 #453 #455, the #364 benchmark on a quiet vm-desk1, then Round 2 on the CTO's answers.

- **QUEUE STATE 2026-10-16 (later) — 1.2.0, THE RE-PIN (history). The CTO said "Approve re-pin"
  and then "Both".** ADR-0012 items 71-75: 1.2.0 = #449's RESTORE.sh items (+ LC_ALL=C), RECOVERY.md's
  conditional catalogue line, #448's File 1 half, the golden re-pin in its own commit (authorized
  until v1.2.0 is installed), item 66's 365-day default and item 68's snapshot hook. Fixed points:
  `die_newer_needed` stays "tapectl 1.1.0"; `requires` stays empty. Worker rules:
  scratchpad `w120/common.md`. Branches `w120-repin` (layout.rs, heir tests, golden) and
  `w120-hook` (config, collection, staging root mapping). Then: integrate, docs hunks, version
  1.2.0, release notes, handoff (f) to 1.2.0, the whole chain, tag v1.2.0. Label `1.2.0`.

- **QUEUE STATE 2026-10-16 — 1.1.2 IS DONE AND TAGGED; THE LOOP STOPPED (history).** `v1.1.2` on
  master `e16dd77` (whole chain green: 3407/0/20, gate, lifecycle --all 451/438/0/13, fr414,
  erase proof, plaintext scan, CI). The `1.1.2` label is empty: W0 (the #452 review, 1 high)
  and W1–W4 landed #444–#475 in four waves. What is open needs the CTO or home2's drive:
  1.2.0 (#449 and #448's File 1 half at the next re-pin, #453 part 2, #455 part 2, #418 R4,
  #420 after its past-early-warning measurement), the real-drive session (#444's two proofs
  and sub-MiB measurement, #460's END OF DATA fact; handoff (f) step 7), and #388/#409/#364.
  The next step is the CTO's: upgrade home2 to 1.1.2 by handoff (f). Integration lessons this
  round: two workers on disjoint files can still each miss the other's change (the per-volume
  verify clock and the `[defaults]` interval); read each pair's reports together.

- **QUEUE STATE 2026-10-15 — THE 1.1.2 QUEUE (history).**
  Production is home2 on 1.1.0, upgrading in place to 1.1.1 (`docs/handoff.md` (f)).
  `v1.1.1` goes on master `d165ef7` once the mhvtl gate passes on it (its `src/`,
  `scripts/`, `Cargo.*` are byte-identical to `4cb98a0`, the last code commit).
  **The queue is issues #444–#457**, planned in `docs/audits/2026-10-15-design-review.md`
  §9 and ruled in ADR-0012 amendment "2026-10-15 (later)", items 65–70. Read §9: it names
  the release each item ships in (1.1.2 patch vs 1.2.0 re-pin), the files each touches and
  the waves:
  - **W0 #452** — the adversarial review of `cf4a371..v1.1.1` (1.1.0 was never reviewed as
    code). CTO said go 2026-10-15 ("/autopilot go" after the plan named it as waiting on
    them). Run as six read-only sonnet finders through the Agent tool (no Workflow: the
    CTO has not opted into workflows), rules in the scratchpad's `review-1.1/common.md`;
    the coordinator verifies every medium and high by reading the cited lines, then files
    and triages the findings into W1–W4 BEFORE W1 starts.
  - **W0 DONE 2026-10-15:** `docs/audits/2026-10-15-1.1-diff-review.md`, 66 raw / 1 high
    (#458) / 18 issues #458–#475. The label `1.1.2` holds the whole queue (30 issues).
    **The waves were redrawn there** (its "The plan, revised"), superseding the four lines
    below: W1 rebuild (#458, #459 1–3, #451) ∥ consent facts (#462, #463, #459.4) ∥ proofs
    (#444 Rust, #460), coordinator #444 gate leg + #446/#469 (branch `w112-scripts`);
    W2 #461→#445 ∥ #464, #465, #447-dar ∥ #466, #467, #447-config; W3 #448, #454 ∥ #453 ∥
    #474→#473; W4 #468, #475, #456, #472, #450, coordinator #470, #471, #455, #457.
  - *(superseded)* **W1** #444 ∥ #448 (cover sheet only) ∥ #446. **W2** #445 ∥ #447 ∥ #450.
    **W3** #454 ∥ #453 part 1 ∥ #451. **W4** #456 ∥ #455 part 1 ∥ #457.
  - **Not 1.1.2:** #449 and #448's File 1 half (they change generated on-tape text: the
    next CTO-approved re-pin, 1.2.0), #453 part 2 and #455 part 2 (1.2.0), #420, #388,
    #418 R4, #409, #364.
  - **Real drive:** never from this VM. The one afternoon on EW7VWMVKF6 that §9 lists
    (#444's two measurements, #420's past-EW count) is the CTO's or an agent's on home2 on
    their go-ahead.
  Standing directions still in force: commit autonomously; tapectl has priority on the
  shared build lock with homorg (`/scratch/tapectl-build.lock`), but ask before taking a
  window homorg was promised; debug/check builds only; keep token use moderate; a
  `scripts/` change is proven by the whole chain before it lands. The worker template is
  `.claude/commands/worktree-agent.md`; the 1.1.1 batch's worker rules are in the
  scratchpad's `w111/common.md`. mhvtl devices: nst3/nst4 are the LTO-8 drives (A1/A2,
  the gate's), nst1/nst2 LTO-6; the real drive is on home2. The next migration number is
  037 (verify with `ls src/db/migrations | tail -1`).

- **HOW TO RUN THE QUEUE — CTO rulings 2026-09-15. Read with the queue entry
  below; these six answers govern it.**
  1. **No separate verification pass; verify at pickup.** The adversarial check
     on the issue bodies never ran (session limit, twice), so every citation in
     every issue is a lead. `worktree-agent.md` process step 2 is now the
     substitute and is **mandatory in every worker prompt**: re-confirm the cited
     defect exists before writing anything, and report `DEFECT NOT PRESENT`
     rather than inventing work. A stale citation is a re-scope for you, not a
     problem for the worker to paper over.
  2. **Two issues do not land unattended: #153 and #147.** They change what the
     system tells the operator immediately before data is deleted. Land each on a
     branch and show the CTO the diff **and** the before/after terminal output of
     the affected commands on a fixture; merge only on their word. Every other
     issue follows standing integration policy (cherry-pick, gate, push).
  3. **#160 is split three ways** — #160 (catalog: serial write-once +
     `cartridge relabel`), #192 (tape: File 0 `cartridge_identity_source` + the
     no-serial `--cartridge` requirement), #193 (corroboration at every contact).
     Land in that order. #192 is the only one touching on-tape bytes; it gets a
     worker to itself.
  4. **No config migration.** The strict-keys work (#171/#172/#173) invalidates
     any config in the field, and that was already ruled acceptable. Whichever of
     the three lands last owns two things instead: the load error names the
     offending key and says to re-run `tapectl init`, and the installer (then
     `first-run.sh`, retired in 2.6.0) names an unloadable config.
  5. **The home2 real-drive rehearsal runs EARLY and independently of this
     queue** — whenever the CTO's week allows, not after the queue drains. It
     measures hardware facts (ENOSPC, the #182 MAM unit), which no queued defect
     can distort, and it is the only step that can invalidate an assumption
     before the whole queue of work is built on it. The *final* pre-write rehearsal
     still happens as ratified. Autopilot never starts a rehearsal itself: the
     drive is not on this VM.
  6. **Run the loop; accept the interruptions.** The account's session limit will
     stop the loop mid-queue. That is a pause, not a loss, because each item is
     committed and pushed before the next begins and this Policy block plus the
     memory checkpoint tell a fresh session exactly where things stand. Do not
     shrink the work to dodge the limit.

- **PARALLELISM — up to three workers, never two builds.** This VM has 9 GB of
  RAM and 16 cores: the bottleneck is memory during linking, and two concurrent
  cargo builds OOM-kill each other. The rule is therefore **per-worker
  `CARGO_TARGET_DIR` plus a shared `flock /scratch/tapectl-build.lock` around
  every cargo invocation** (`worktree-agent.md`, Build lock). Reading, editing
  and thinking run in parallel; only linking serializes. **The coordinator takes
  the same lock**: your own gate and the mhvtl gate both build, and a bare one
  beside a worker's link is the failure this prevents. Choose concurrent items
  so **no two touch the same file** — `src/volume/write.rs` is the hot one, named
  by #154, #160, #192, #193, #155 and #147, so at most one of those runs at a
  time. Pure-Markdown items (#180, #181) and pure-`scripts/` items (#156, #179)
  need no build at all and can always ride alongside.

  **Choosing concurrent items: grep the call sites, don't trust the module.**
  A wave is disjoint only if no two items touch the same FILE. H1 was planned
  as disjoint and was not: #159's ruling reached `quick_archive`, which lives
  in `src/cli/operations.rs` beside #153's `mark-tape-only`. Before
  dispatching, grep each symbol an item must change (`grep -rn "<symbol>("
  src/`) and fence on the answer. Where an overlap is real, give the file to
  one worker and have the other REPORT the edit for the coordinator to apply
  at integration — that is what kept H1 running three-wide.

  **The high tier, in waves** (→ means the next wave waits):
  - ~~**H1: #153 ∥ #159 ∥ #154**~~ — **LANDED 2026-09-15, all three closed.**
    Master `e346a5d`, 1107 tests, mhvtl gate 26/26 GREEN. #153 went to the
    CTO review gate and was merged on their word after a display fix. Three
    corrections worth carrying: #153's stated fix was unimplementable (the
    count expressions return SQL strings, not values); a second untested
    multi-`'current'` fixture lurked in `audit.rs` pinning the bug as
    expected behaviour; and #154 had a FIFTH refusal it did not name —
    `into_validated` re-checks capacity against the open drive, so
    `bind_late` now sits immediately before `plan()`. **#154's line numbers
    moved:** `bind_late` is at ~883, not ~748. Any issue body citing the old
    position is stale, not wrong — tell the worker so it does not stop on
    `DEFECT NOT PRESENT` over a line number.
  - *(original H1 plan, for reference)* **#153 ∥ #159 ∥ #154.** File-disjoint — `policy/coverage.rs` +
    `operations.rs`; `staging/` + `unit/` + `collection/`; `volume/write.rs`
    ordering. #153 goes to the CTO review queue when done and **must not block
    the wave** — that is the main reason to run three here.
  - → **H2: #160** alone (`binding.rs`, `cartridge.rs`, and `write.rs`'s serial
    guard). **#154 is merged, so this is unblocked.** Ride #180 alongside —
    but #180 names `cartridge relabel`, so it can only be written once #160
    creates that command. (#181 is already landed and closed, as are #189 and
    #191, which rode H1.)
  - → **H3: #192** alone (on-tape bytes; `layout.rs`, `format.rs`,
    `tests/format_v2.rs`, `docs/design/volume-format-v2.md`). Ride #156/#179
    alongside. Stop and report if `tests/on_tape_golden.rs` turns out to pin
    File 0 — a re-pin is a CTO decision.
  - → **H4: #155**, then **#193**, serially: both sit on `binding.rs`/`write.rs`.
  - → **H5: #147** (needs #153 merged for `operations.rs` and for "zero" to mean
    zero per version). Second CTO review gate.

  **Then #170 alone**, before the rest of the mediums: the `--generation` rename
  touches every CLI file and would conflict with almost any concurrent change.
  Everything filed after it writes the new spelling.

  **After that**, group the remaining mediums and lows three at a time by
  disjoint area, e.g. config (#171→#172→#173 serial, then #174, #186 serial on
  `backend.rs`) ∥ pipeline (#161, #175, #176, #177, #152) ∥ docs/comments (#189,
  #190, #191, #188). Cartridge/tape items (#162, #163, #164, #167, #183, #184,
  #187) and restore items (#158, #165) both depend on the identity set, so they
  come after H4.

- **THE QUEUE EMPTIED ON 2026-09-17, THE MANDATED REVIEW RAN, AND IT REFILLED IT.
  This is the process working, not a setback — read this entry before the one
  below, which describes the original 42-issue queue.**
  Master reached `c309509` with **zero open issues under the label, none parked,
  1425 tests, 0 clippy warnings, mhvtl 26/26, and lifecycle `--all` 338 checks /
  329 passed / 0 failed** — every criterion rule 4 names.
  Policy rule 7 then required the adversarial review of the full diff since
  `5d4cc43` before the CTO's real-drive rehearsal. It ran as a 21-agent
  workflow: ten dimension finders, an adversarial verifier per dimension told to
  REFUTE and to default to "not a defect" when unsure, and a completeness critic.
  Record: `docs/audits/2026-09-17-preproduction-review.md`.
  **29 confirmed, 33 rejected** — the verifiers killed more than half, which is
  the ratio to want. Filed as **#206-#226**: 2 high, 9 medium, 10 low.
  Work them in severity order as usual. **#208 first** (`check_tape_contact`'s
  identity-MATCHES branch never consults the tape's own seal pointer, so a
  sealed tape can be overwritten *without* `--force`) — an ADR-0003 violation
  with a data-loss outcome that **the harness cannot catch**: every ADR-0003
  scenario drives the identity-MISMATCH branch, so a green `--all` says nothing
  about it. Its acceptance must include a lifecycle scenario, not just a unit
  test. Then **#206** (a reverted or reclaimable unit can mint a version
  byte-identical to one already on tape, breaking the premise per-version copy
  counting rests on) — labelled high because its severity is UNKNOWN until
  someone proves reachability, and an unknown in the coverage-misstatement class
  is triaged early or not at all.
  **Three lessons about reviewing, worth more than the findings:**
  1. The dimensions that paid were the ones drawn from what this session kept
     finding, not from generic categories: operator-facing text naming commands
     that would be refused, tests pinning defects as correct, and
     single-derivation discipline. Choose dimensions from your own recent
     misses.
  2. **The completeness critic earned its place.** Four subsystems no dimension
     reached, including `scripts/` — 669 changed lines, the only end-to-end gate
     for the first write, containing four separate commits that fixed the
     harness for asserting states it never created, and **nobody reviewed those
     fixes** (#223). That was my design error: I told reviewers never to RUN
     anything in `scripts/` and then never assigned anyone to READ it. "Do not
     execute" and "do not examine" are different instructions.
  3. A grouped filing pass silently dropped one finding (caught by auditing
     filed-against-found, #222). Group issues if you like, but reconcile the
     counts afterwards.

- **THE PRE-PRODUCTION QUEUE — GitHub label `review-2026-09-13`, 42 issues
  (40 filed 2026-09-14; #160 split three ways on 2026-09-15). Nothing ships to a production tape until it is empty, documentation
  included.** The 2026-09-13 adversarial review
  (`docs/audits/2026-09-13-post-redesign-review.md`, 59 confirmed, ~44 distinct)
  was grilled question by question and **every ruling was ratified on
  2026-09-14**. The decisions are in
  `docs/adr/0012-copies-are-identical-content-cartridges-are-known-by-serial.md`;
  ADR-0010 and ADR-0011 carry dated corrections to their own text; `CONTEXT.md`
  has the vocabulary (*Copy*, *Version*, *Cartridge Identity*, *Barcode*); the
  process rulings are in `docs/handoff.md` "Decisions already ratified". Every
  issue states its ruling as **the** fix.
  1. **Work the label in severity order**, and inside a severity in the
     dependency order the issues state. **The high tier is now eight issues and
     runs in waves — see the PARALLELISM entry above, which supersedes the
     serial order this rule originally gave.** In short: #153 (copy count per
     Version — the one that can lose data), #159 (a Version is minted only when
     content changed) and #154 (bind after the contact check) run together;
     then the identity set #160 → #192 → #155 → #193; then #147 (the inverted
     consent tiers, which needs #153 merged for "zero" to mean zero per
     version).
     The `consent-path` label marks the twelve issues that touch ADR-0008 tiers
     or cartridge identity (#147, #154, #155, #158, #160, #161, #162, #163,
     #164, #165, #192, #193): sequence those together and gate them together.
  2. **Correct facts, never decisions.** A ratified ruling is not re-opened by
     autopilot, even where the audit's own "Fix:" bullet disagrees with it —
     several do, and the issues say so. If implementing exposes a genuine new
     fork that no ruling answers, park it (rule 4). If an issue's *facts* are
     wrong (a drifted line number, a claim the code no longer supports), correct
     the record in the issue and carry on.
     **Verify, don't trust — this applies to the issue bodies themselves.** They
     were drafted against ADR-0012 and their citations re-checked by their
     drafters, but the independent adversarial pass that was supposed to follow
     **never ran** (the account's session limit killed it twice). So every
     file:line in an issue is a lead, not evidence: grep it before acting on it,
     exactly as you would a sub-agent's report. Where an issue says "ratified",
     check it names the ADR paragraph it rests on; a step that only *applies* a
     ruling is ordinary engineering you may exercise judgement on (#166 and #178
     carry explicit comments drawing that line, and are the pattern for the rest).
  3. **Gate per item only for write-path and restore-path changes** (`src/volume`,
     `src/tape`, `src/store.rs`, RESTORE.sh — every issue's Acceptance section
     says which it is). For those, run
     `TAPECTL_GATE_TAPE=/dev/nst1 TAPECTL_MHVTL=1 bash scripts/mhvtl-verify-gate.sh`
     after integrating that item. **Do NOT wrap that command in an outer
     `flock /scratch/tapectl-build.lock` — it deadlocks.** This block told you
     to until 2026-09-16, and doing so hung for 13 minutes before the tree was
     read: `flock` locks are per-open-file-description, not per-process-tree,
     so there is no reentrancy, and the script's own internal
     `flock … cargo build` waits forever on the lock its own ancestor holds.
     The script takes the lock itself, scoped to `cargo build` alone and
     released before the tape legs — which is strictly better than an outer
     wrap, since the tape legs link nothing and must not block a worker for
     two minutes. The rule generalises: **take the build lock around cargo
     invocations, never around a script that takes it for you.** Wrap your own
     bare `cargo fmt/clippy/test` that way whenever a worker is live — those
     are cargo invocations, so the lock is yours to take. Everything else is gated in batches: the
     fmt/clippy/test gate after **every** integration as always, the mhvtl gate
     after each batch of non-tape items lands and before push. The lifecycle
     suite (`scripts/lifecycle-suite.sh --scenario first-year --device /dev/nst1
     --erase short --single-cartridge --i-will-lose-the-cartridge <barcode>`)
     runs once after the `consent-path` set has landed and once when the queue is
     empty — and it takes the build lock internally too, so it is run bare for
     the same reason the mhvtl gate is.
     `--scenario compaction` needs FOUR distinct cartridges and so cannot run
     under `--single-cartridge`; run it multi-slot on mhvtl. **Check `ls -l /dev/tape/by-id/` first**: `scsi-XYZZY_A*-nst` is
     mhvtl (nst1–nst4 at last check), `scsi-HUJ808A5L4-nst` is the REAL LTO-6 and
     is currently detached from this VM, physically on home2. **Never nst0.**
  4. **Park decisions and keep working; never report the queue empty while
     anything is parked.** A parked item keeps its label and gains a comment
     headed "PARKED — needs CTO" with the options and your recommendation; the
     batch goes to the CTO per "Talking to the CTO". "Queue empty" means: zero
     open issues under the label, none parked, gate green, mhvtl gate 26/26,
     and the lifecycle suite green — which as of 2026-09-16 means **a full
     `--all` pass, not just `first-year` 45/45**. "lifecycle 45/45" named only
     the `first-year` scenario, and issue #198 found `compaction` RED on master
     precisely because nothing routine ran the rest. Worse, working #198 showed
     the suite's own "second copy" idiom (`stage create <unit> --version N`
     after a write) is refused by `stage create` and so **cannot ever have run
     green** — `retire-and-reuse` uses it too. Treat the unrun scenarios as
     unknown, not as passing. That item was #203 and it is **CLOSED**: the
     first-ever `--all` run happened on 2026-09-16 and, after two harness
     fixes, is **GREEN — 338 checks, 329 passed, 0 failed, 9 skipped**, on
     master `b865764`, multi-slot on mhvtl with `--erase short`. All thirteen
     scenarios pass.

     **State the MODE or the number means nothing.** `--single-cartridge` — the
     invocation this block used to name as routine — is *weaker* than the full
     one: it sets a `copy_count` allowance that hid a `permute` failure
     completely. That is the same shape as #198's finding that
     `retire-and-reuse` passes under `--erase long` and fails under
     `--erase short`. The measured-green invocation is:
     `TAPECTL_MHVTL=1 bash scripts/lifecycle-suite.sh --all --device /dev/nst1 --erase short`
     (no `--single-cartridge`; `compaction` needs four cartridges). Both
     harnesses take the build lock internally, so run them BARE.

     Two lessons from fixing those scenarios, worth carrying to any future
     harness work: **a red can be propping up a green** (fixing
     `tape-only-and-reclaim`'s placement bug turned two passing checks red —
     they had only passed because an earlier failure meant the unit never
     became tape-only, so `mark-reclaimable` got the 1x rule instead of the
     tape-only 2x); and **a randomised scenario's per-step assertions can be
     seed-dependent** (`permute`'s copy_count check passed or failed according
     to where the RNG placed `write-next-volume`, so a green run proved nothing
     about another seed — the assertion had to move to the end of the walk).

     **NOTHING IS PARKED as of 2026-09-16.** #197 and #199 were parked and both
     were **RULED the same day**; the rulings are in ADR-0012 as a dated
     amendment (`42ef30c`) and repeated as "RULED 2026-09-16" comments on each
     issue, which supersede the "PARKED" comments above them.
     - **#199 — Option 2, as recommended:** `is_write_target` stops answering
       "does this volume hold bytes?" with a status and consults attached
       write/slice rows. Option 1 (rebuild marks the row `sealed`) was
       explicitly rejected: on a label collision it seals a *blank* tape, which
       ADR-0003 then makes unwritable without a real erase. **The trap is
       `volume resume`**, which exists to continue a volume that already has
       `writes` rows — the resumable states must be distinguished from
       `completed` or resume breaks quietly.
     - **#197 — neither option I offered.** The CTO ruled **two columns**:
       `serial_number` written only from a MAM read, a new `operator_serial`
       for the operator's claim. Worth remembering as a pattern: it *dissolved*
       the fork I raised (promote-or-refuse) instead of deciding it, because
       two values that never share a slot never need a precedence rule. When a
       question is "which of these two things wins", check whether they can
       simply stop competing.
     **#147 remains the second CTO *review gate*** — branch `pm-147`, 9 commits
     at `88ed22a`. **It is 125 commits behind master and touches
     `operations.rs` (+990), `coverage.rs` (+368) and `write.rs` (+205)** — the
     three most-churned files of waves 1–4 — so it needs a rebase through the
     consent path *before* the diff and before/after fixture output can be put
     in front of the CTO. Budget that as a task of its own, not as a step.
  5. **Excluded by ruling:** #143 (`config set/add/remove`) and #144
     (`--policy-aware` packing) stay open, unlabelled, and are not this queue.
     #145 (`volume calibrate`) is closed as rejected. **#182** — the MAM
     MiB-vs-MB question — is `needs:cto`, not queue work: it is settled by the
     operator's real-drive rehearsal, and the code fix follows the measurement.
  6. **Docs are in scope**, and so are `scripts/` (the
     harnesses) and `packaging/`. The coordinator edits those and the normative docs itself
     (`docs/design/`, `docs/adr/`, `CONTEXT.md`, `docs/design-errata.md`,
     `docs/operator-guide.md`, `README.md`, `CLAUDE.md`); workers still never do.
     When a clap definition changes, `cargo run --example gen_man` and commit
     `docs/man`. `--generation` is the only spelling (#170); no aliases.
  7. **After the queue is empty, two things remain before the first write, and
     neither is autopilot's to skip:** re-run the adversarial review on the full
     diff since `5d4cc43` (same shape as the 2026-09-13 one; record it under
     `docs/audits/`) and work what it finds under the same label; then STOP for
     the CTO's real-drive rehearsal on an expendable cartridge on home2, which
     also settles #182. Do not attempt the rehearsal yourself — the drive is not
     on this VM.
- **THE INVENTORY SURFACE — ratified 2026-09-15, ALL FOUR NOW CLOSED (verified
  2026-09-17).** Four angles onto the catalog, so the archive can be questioned
  from any direction. Ratified over four grilling rounds; the record is the
  artifact https://claude.ai/code/artifact/5f486244-2747-4d25-b5ba-0e5f0d78eca9
  and the trigger is recorded on #14.
  - **#195** (`volume list` / `volume info`) and **#196** (per-copy evidence age
    in `catalog locate`) — shipped and CLOSED. This block described them as
    "NEW, unlabelled" open work until 2026-09-17, when a pre-declaration audit
    of every open issue found them already closed. They were unlabelled by CTO
    ruling, which is why they never appeared in a label query and the staleness
    survived.
  - **#157** (location views show cartridges) and **#184** (`total_load_count`
    wired from MAM) — CLOSED; they carried the label and gated the first write.
  **The gating rule that produced this, kept because it will apply again:**
  `review-2026-09-13` is a DEFECT queue. A convenience feature must never be
  labelled into it, because letting one gate the first production write inverts
  the priority the queue exists to express. "Queue empty" means the LABEL is
  empty — an open unlabelled feature issue is not counted against it. The
  corollary learned here: an unlabelled issue is also invisible to every status
  check, so this block is the only record of it and goes stale silently. When
  declaring the queue empty, audit `gh issue list --state open` in full, not
  just the label.

- **QUEUE STATE 2026-09-21 (NEWEST) — REVIEW-3 RAN AND REFILLED THE QUEUE. 12 open:
  2 high, 8 medium, 2 low (#276-#287). Master `bf6f57d`.**
  Record: `docs/audits/2026-09-21-preproduction-review-3.md`. 31-agent workflow over
  `057a6591..HEAD` (45 commits, ~5,385 insertions): ten dimension finders, one adversarial
  verifier PER FINDING, plus the completeness critic. **20 raw, 8 confirmed, 12 refuted** —
  a 60% refutation rate, in line with both prior rounds.

  **Work #277 and #276 first, in that order; both are data-loss class.**
  - **#277 (high, `consent-path`)** — an `Inconclusive` confirm whose cause is an unreadable
    seal makes `check_tape_contact` return `Matches` (both seal probes go through
    `seal_marker_parses_at`, which returns false on a READ ERROR and so cannot tell
    unreadable from absent). `session.rs:868`'s arm is empty, so resume falls through to
    `reposition_for_resume` and `seal()` — **a write to a physically sealed cartridge with
    ADR-0003 bypassed**, and if the seal file is genuinely bad the overwrite converts a
    drive-side read failure into medium-side destruction. `8b061b7`'s own commit message
    asserts the false premise it rests on. **STOP AND ASK before changing what gets
    written** — this is the arm that lost a cartridge once already (#208).
  - **#276 (high)** — `retire_impacts` filters `writes.status = 'completed'`
    (`operations.rs:501`), so a confirm-failed volume yields ZERO impacts and
    `refuse_last_eligible_copy` never fires. `volume retire` + `cartridge mark-erased`
    then destroys the only copy of a sealed, restorable tape. **ADR-0012 names this defect
    verbatim and the diff does not close it.** Same fix shape as #199's `is_write_target`
    change — stop answering "does this volume hold bytes?" with a status.

  **THE CRITIC'S VERDICT IS THAT THIS DIFF MUST NOT PRECEDE A FIRST PRODUCTION WRITE** until
  #277 is fixed and re-read, with #276 and #285 also examined. Do not treat the rehearsal as
  unblocked on the strength of a green gate.

  **Three of the eight confirmed findings are in code landed the same day** (#278/#279 in
  #274's fix, #282 in #252's). Reviewing a range that includes the morning's own work is
  the point of reviewing the whole range.

  **#278 corrects a claim I made to the CTO** while presenting #274's options: that scoping
  `--force` to one unit made it "no longer wider than the gate it overrides". True ACROSS
  units, false WITHIN the named one — `clean_staging`'s force branch has no `EXISTS writes`
  guard at all, so the auto-emitted recipe also discards that unit's never-written staged
  sets. **When arguing that a narrowing makes a dangerous flag safe, state which axis it
  narrows.**

  **Review-design lesson that did NOT transfer.** Dimensions were drawn from this session's
  own misses, per the 2026-09-17 rule, and the highest-hope brief was **vacuous assertions**,
  written straight off #275. It produced three findings and **all three were refuted, all
  three correctly.** A brief aimed at a shape you just got burned by over-fires. The
  dimensions that paid this round were the ordinary ones — the session state machine,
  operator text, harness scripts — plus the critic, which again found the single
  highest-severity item by asking what NOBODY was assigned to look at.

- **QUEUE STATE 2026-09-21 (LATEST) — THE LABEL IS EMPTY AND PUSHED. Master `223f20b`.
  REVIEW-3 IS RUNNING; DO NOT DECLARE DONE UNTIL IT REPORTS.**
  #274 and #275 closed. Gate **1656 tests / 0 failed**, clippy 0, fmt clean; **mhvtl gate
  GREEN 27/27**; **lifecycle `--all` GREEN 412 / 402 / 0 failed / 10 skipped**, run as
  `TAPECTL_MHVTL=1 bash scripts/lifecycle-suite.sh --all --device /dev/nst1 --erase short`.
  All ten skips are documented precondition skips and their NAMES were checked, not just the
  total. Only open issues are the three excluded by standing ruling (#182 `needs:cto`,
  #143/#144 unlabelled).

  **Policy rule 7's third review is IN FLIGHT** over `057a6591..HEAD` — 45 commits, 36
  non-doc files, ~5,385 insertions that no review has seen, including migration 017, the
  session state machine (`ConfirmOutcome::Inconclusive`, resume re-confirm), the quarantine
  clear, and all three harness scripts. Both prior rounds refilled the queue with real
  defects, so **expect this one to as well** — that is the process working. Ten dimensions,
  one adversarial refute-by-default verifier per finding, plus the completeness critic.

  **#275 was found by the residual sweep, not by the queue, and is the shape to keep
  hunting.** The mhvtl gate's `no_plaintext_leak` check **could not fail**: it grepped
  `/opt/mhvtl/$LOADED_TAG`, a directory that is `0750 mhvtl:mhvtl`, while the gate runs
  unprivileged and contains no `sudo`. Every `grep -a -rq` exited 2 (permission error,
  never a match), both guards skipped, and it fell through to `return 0` — PASS on every
  green run, for 100+ commits, without reading a byte. **A negative assertion with no
  positive control cannot distinguish "searched and found nothing" from "searched
  nothing".** Both scans now read the tape DEVICE and must first find the volume label
  (which `volume-format-v2.md` puts in the ID thunk in plaintext by design) before they are
  allowed to report a needle absent; grep rc 1 (no match) is the pass, rc >= 2 is
  inconclusive and fails. The lifecycle suite had the same scaffolding and no scan at all.
  **Before adding a scan, check the needle is actually present on the target** — I nearly
  wired one onto VOL-G, where `compaction` reclaims v1 photos before compacting so the
  canary is not there, which would have been a new vacuous check inside the fix for vacuous
  checks.

  **Two operational facts about this VM, both cost time this session:**
  1. **The harness's low-memory reaper kills the WRAPPER, not the work.** A backgrounded
     `--all` run was reported "killed" twice; the first was still alive, orphaned to init,
     and finished GREEN. Check `ps` and whether the log is still growing before believing a
     run died, and never start a second — the tape lock (`/run/tapectl/tape.lock` since #603) refuses
     it anyway, which is how I learned the first was still running.
  2. **`/scratch/tapectl-build.lock` only serializes tapectl's builds.** The `homorg`
     project builds into `/scratch/homorg-target` without taking it; 16 concurrent rustc on
     this 9.7 GB box is what triggered the reaper. Cross-repo contention is invisible to
     this lock. Long suites are better run in the FOREGROUND, or accepted as orphans.

  **Worktree hygiene drifted again** — pm-a and pm-b were left behind by the previous wave,
  leaking ~7.8 GB. After cherry-pick integration `git merge-base --is-ancestor` is the WRONG
  safety test (the SHAs differ by construction); use `git cherry -v master <branch>` and
  require every line to be marked `-`.

- **QUEUE STATE 2026-09-21 — the second review's queue is being worked; 2 highs left and BOTH
  are parked on one CTO decision.** Master is past `89fb001`; gate 1625 tests / 0 failed,
  clippy 0, fmt clean; mhvtl gate GREEN **now with a sixth leg, `rust_e2e`**; lifecycle `--all`
  GREEN **410 / 400 passed / 0 failed / 10 skipped**; CI green.
  **THE MEASURED-GREEN NUMBER CHANGED ON 2026-09-21: it is 410/400/0/10, not 383/372/0/11.**
  Issue #252 found that `permute`'s end-of-walk restore matrix had been SKIPPED on every run
  since it was written — it read a `catalog locate --json` key (`label`) the command does not
  emit (`volume`), so no candidate ever matched and the skip branch fired, which looks
  legitimate because skipping a never-written unit is a real outcome. Turning it on added 27
  on-media checks, including the full ten-method restore matrix for all three permute units.
  Older entries below still quote 383; they are correct for their date and superseded here.
  **Closed this round:** #233, #241, #242, #247, #248, #256, #259, #263, #265, #266, #268.
  **Open: 15** (2 high, 9 medium, 4 low). Newly filed: #267/#268/#269 (uncovered write-path
  risks the triage found) and **#270**.
  **PARKED — the only pending CTO decision: #260 + #267 (+ the already-implemented #268).**
  The ADR ruled the OUTCOME (confirm gains `Inconclusive`: do not seal, do not condemn, stay
  re-confirmable). The MECHANISM is a fork the amendment does not answer, and the obvious
  implementation does not work: the only `writes.status` `rehydrate` selects is `interrupted`,
  but confirm runs AFTER `seal`, so a resume re-enters `check_tape_contact`, hits
  `AlreadySealed`, and quarantines — producing the exact false quarantine the ruling exists to
  prevent, one command later. Three options and a recommendation (teach `resume` to
  re-confirm) are on #260. **Not taken unilaterally** because the edit lands in the one arm
  whose failure mode is rewriting a sealed cartridge, and this project's own history records
  that path being got wrong once already.
  **A process correction worth keeping: #268 was OVER-parked.** It was grouped with #260/#267
  on "none is safe without the others" — true of the three *decisions*, false of #268's
  *implementation*, which has no dependency on the confirm mechanism and was more urgent while
  #260 is open. When parking a cluster, check whether each item's IMPLEMENTATION is actually
  coupled, not just its decision.
  **THE GATE NEVER RAN THE RUST ON-MEDIA SUITE (#259).** Five legs of bash, and
  `tests/mhvtl_e2e.rs` invoked by nothing — so "GATE GREEN 26/26" was true about the bash legs
  and silent about 12 tests unrun by anything routine for 105 commits. Leg 6 runs them in ~38s.
  **Asserting a destructive effect in a file nothing executes is not coverage** — the #259 fix
  would have been worthless without it.
  **Standing trap, third instance (#270):** `--json` captured with `2>&1` merges stderr into
  the file that is then parsed. #226 hit it, #265's `first-run.sh` (retired in 2.6.0) needed `run_capture_json`
  for it, and 38 sites in `scripts/lifecycle-suite.sh` still do it. tapectl writes progress to
  stderr ON PURPOSE so `--json` stdout stays parseable. Never copy the suite's `2>&1` idiom for
  a capture you intend to parse.

- **QUEUE STATE 2026-09-18 (late) — THE LABEL IS EMPTY. Master `c4b3d53`.**
  #233, #241, #242 and #247 all landed and closed. **Zero open issues under
  `review-2026-09-13`, nothing parked**; gate 1616 tests / 0 failed, clippy 0, fmt clean;
  mhvtl gate GREEN with `EXPECTED_FAIL=()`; lifecycle `--all` GREEN 383 / 372 passed / 0
  failed / 11 skipped; CI green. The only open issues are the three excluded by standing
  ruling: #182 (`needs:cto`, settled by the rehearsal) and #143/#144 (unlabelled, not this
  queue).
  **THE RULE THIS ROUND EARNED — a fence is a promise to come back.** #241 was fenced away
  from `operations.rs`/`db.rs` so it could run beside #233 on `main.rs`. It recorded TEN
  leaves as `Verdict::Excluded` in `tests/dry_run_contract.rs` — "not permitted to fix,
  reported to the coordinator" — and then stalled before reporting. One of them,
  `quick-archive`, took no `dry_run` parameter at all and ends in `volume write`: under
  `--dry-run` it staged a unit and sealed a real cartridge. Filed as #247 and fixed.
  **A fenced-off defect is invisible to the issue tracker by construction.** So before
  declaring any queue empty, grep the TREE for what workers recorded as out of scope
  (`Excluded`, "not fixed here", "reported to the coordinator"), not just the tracker. Third
  variant of one lesson: audit filed-against-found (#222), reconcile critic gaps (#227),
  now reconcile fences.
  **Workers stall after committing** — twice this round (#241, #247), both at the
  post-commit verify/report step, both with complete and gated commits. Recovery is
  TaskStop, then verify and integrate yourself. **What is lost is the report, and the report
  is where residuals live** — so read what a worker wrote into the tree, not only what it
  says. Also: when a worker stalls mid-negative-control, RUN THE CONTROL YOURSELF. Doing so
  for #241 (red confirmed at pre-fix code) is what surfaced the `Excluded` list, because one
  of its two tests passed and I chased why instead of accepting the red.
  **WHAT REMAINS IS A CTO DECISION, NOT WORK.** Policy rule 7's adversarial review fired
  once (2026-09-17, `docs/audits/2026-09-17-preproduction-review.md`) and its findings were
  worked to closure. Since that review's recorded point `c309509`, **105 commits and ~15,100
  non-doc insertions across 56 files have landed** (24 label issues closed), with
  `src/volume/write.rs` alone moving >1000 lines. Whether a SECOND adversarial pass is owed
  over that delta before the first production write is the open question, and it is the
  CTO's. It does **not** block the home2 rehearsal — the 2026-09-15 ruling decoupled those
  deliberately, and autopilot never starts a rehearsal itself.

- **QUEUE STATE 2026-09-18 — #242 LANDED; TWO ITEMS LEFT (#233, #241), both dispatched.**
  Master `96b0a1a`. Gate 1589 tests / 0 failed, clippy 0, fmt clean; mhvtl gate GREEN (0
  expected failures); **lifecycle `--all` GREEN 383 / 372 passed / 0 failed / 11 skipped**;
  CI green. Nothing parked.
  **#242 shipped ADR-0012's "the status column is the operator's" amendment:** migration 017
  adds `volumes.observed_condition` (`ok`|`quarantined`) and rebuilds `volumes` to drop
  `quarantined` from the `status` CHECK; all four quarantine writers target the new column;
  `eligible`/`in_service` consult both; `is_write_target` takes the condition as a second
  argument. **Two mechanics decided by the coordinator and recorded in the migration header,
  not to be re-litigated:** the column is `observed_condition` (not `medium_condition` — the
  two resume-path contact failures routed through it are not medium facts), and the
  no-events fallback is `initialized` (not the ADR's blanket `sealed` — the three
  `session.rs` writers quarantine sessions that never sealed).
  **THE REVIEW CATCH WORTH CARRYING: a migration that restores a value out of an audit
  trail must constrain that value to what its own new constraint permits.** 017 restored a
  quarantined volume's prior status from the `events` row recording the transition into
  quarantine — but the pre-017 writer had no guard, so re-verifying an already-quarantined
  tape recorded `quarantined -> quarantined`, and restoring that wrote a value the new CHECK
  forbids: migration aborts, `db::open` fails, **every command fails including
  `db fsck --repair`** — #233's bricked-database shape, manufactured by the fix for #242.
  The audit trail was written under the old rules and is not obliged to satisfy the new
  ones.
  **AND THE PROCESS RULE #244 EARNED: when a change GATES a command, grep the harness for
  EVERY invocation of that command** — not just the site a worker reported. The first
  `--all` after #244 came back 2 RED in `compaction` (one failure, one cascade its own
  comment predicted); enumerating properly found a third in `permute` that PASSED and was
  worth nothing, since a randomised walk's result depends on the seed. Fixed at `96b0a1a`.
  **Ordering for the last two:** #233 (`src/db/mod.rs`, `src/cli/operations.rs`) and #241
  (`src/cli/mod.rs` + the command modules) are NOT file-disjoint — every dispatcher is a
  `cli::<mod>::run(...)` call in **`src/main.rs`**, not in `cli/mod.rs`, and #233's fix
  lands in that same file. They run concurrently under a line-level fence: #241 owns the
  dispatch argument lists, #233 owns the `db::open` call sites and the `Commands::Db` arm.
  Also corrected on the issue: it is **thirteen** dispatchers ignoring `--dry-run`, not ten.

- **QUEUE STATE 2026-09-17 (late) — #226 LANDED; the first write is no longer gated by a
  missing test.** Master `ef48cf6`. **Lifecycle `--all` is GREEN at 383 checks / 372
  passed / 0 failed / 11 skipped** (was 338/329/0/9 on `b865764`); gate 1570 tests, 0
  clippy, fmt clean. The measured-green invocation is unchanged and must be run BARE:
  `TAPECTL_MHVTL=1 bash scripts/lifecycle-suite.sh --all --device /dev/nst1 --erase short`.
  Two scenarios were added — `cartridge-displacement` and `collection-second-copy` — and
  **both skip visibly under `--single-cartridge`** (each needs two cartridges; the first
  also needs a real `mt erase`, instant on mhvtl and hours on a real LTO).
  **Open: #232, #233, #240, #241, #242, #243, #244, #245, #246.** Nothing parked.
  **Two CTO rulings arrived 2026-09-17 and are in ADR-0012 (`ef48cf6`) — do not
  re-litigate:**
  - **#242 — a separate condition column**, NOT the narrower fix I recommended.
    `volumes.status` is operator-owned; a medium's observed condition becomes its own
    column. The load-bearing consequence: `eligible` is `status = 'sealed'`, so quarantine
    today removes a copy BY moving the status out of `sealed` — once condition is separate
    that mechanism is gone and `eligible` must consult both, or every quarantine silently
    stops reducing the copy count (#153's class). The three unconditional writers in
    `session.rs` move with verify's; `quarantined` is retired as a status value, not
    repurposed. Migration + `coverage.rs` + every volume-listing surface: **a worker to
    itself**, conflicting with anything touching `coverage.rs` or `session.rs`.
  - **#244 — refuse unless `--force`**, as recommended. `clean_staging` stays policy-free;
    the gate goes in the CLI caller, routed through `policy::coverage::copy_count_expr`
    against `policy::resolve(...).min_copies` — the same derivation `execute_batch` uses.
  **A process rule earned the hard way, now standing:** a change to operator-facing text
  or a `--json` shape needs a **grep of `scripts/` before it lands**. The first `--all`
  since `b865764` came back 2 RED, both in untouched scenarios, both because a correct
  change (`f7f2431`, `9b42828`) moved a string the harness pinned. The mhvtl gate does not
  run those scenarios and nothing ran `--all` in between, so the interval between breaking
  one and finding out is measured in commits. Both assertions now pin the RULE, not the
  sentence.
  **And a sharpening of the RED-first rule:** running the negative control is not enough —
  **read which checks stayed GREEN and ask why each one did.** #226's control reddened 12
  of 19 checks while the single most important one passed, because it diffed two
  fingerprints that were identically *empty* of the thing being measured. Every
  comparison-based check must assert its inputs are live before comparing them.

- **QUEUE STATE 2026-09-17 (evening) — the review-of-the-review is what is left.**
  The 21 issues filed from the 2026-09-17 audit (#206-#226) are all closed except
  #226. What is open now came from the FOLLOW-UP passes over the gaps that audit did
  not reach, so the label is growing rather than shrinking. That is the process
  working; do not read it as regression.
  **Open: #226, #227, #228, #229 (PARKED), #230, #231, #232.**
  - **#229 is PARKED and is the only pending CTO decision.** `collection run --label
    L1 --label L2` cannot complete: `execute_batch`'s write-N-copies loop
    (`src/collection/batch.rs:148-152`) runs `volume_write` against ONE `device` with
    no prompt, eject, pause or changer anywhere in `src/`, so copy 2 always meets
    `claim_mismatch_label` with copy 1's cartridge still loaded. §11 of
    `v2-open-questions.md` settles the SHAPE ("stage once, write N times, cartridge A
    then cartridge B") but not how cartridge B reaches the drive. Options and a
    recommendation (refuse >1 label rather than prompt) are on the issue.
    **It blocks half of #226** — the multi-label on-media scenario cannot be written
    until the feature can complete, which is precisely WHY that test never existed.
  - **#227 and #228 are follow-up review findings**, not audit findings: #227 is
    critic gap 9 (migration 012's rebuild + four CLI modules read narrowly by two or
    three dimensions each and by none as a subsystem); #228 is `main.rs`'s startup
    path.
  - **#230 is a CLASS, not an instance** — `--dry-run` is global and documented,
    honoured by `volume retire`/`cartridge relabel`/`db`, silently ignored by
    `collection run`, `cartridge move`, `volume move` and all of `location`. Two
    reviewers hit it independently in unrelated subsystems, which is what identified
    it. The worst instance stages a whole batch and seals a real cartridge under a
    flag whose help says "without making changes".
  **Ordering note:** #230 touches `main.rs`, `collection.rs` and `location.rs`, so it
  conflicts with #228 (`main.rs`), #231 (`location.rs`) and #232 (`collection.rs`).
  Run it alone on the code side; review passes are read-only and always ride along.

- **THE 2026-09-17 REVIEW'S CRITIC GAPS ARE NOW FULLY RECONCILED (2026-09-17).**
  The completeness critic listed NINE gaps; the queue only ever carried issues
  for eight of them, and nothing recorded which. Reconciled at the #214 pickup:
  gap 1 `scripts/` → #223 (closed), gap 2 `destination_budget` → #224 (closed),
  gap 3 version-minting → #159/#206 (closed), gaps 4/5/6 Collection +
  `location.rs` + `main.rs` → **#225 (open)**, gap 7 on-media coverage →
  **#226 (open)**, gap 8 the seal-pointer data-loss finding → #208 (closed),
  **gap 9 → nothing.** Filed 2026-09-17 as **#227** (migration 012's table
  rebuild — the only rebuild in the range, indexes and `foreign_key_check`
  unverified — plus `catalog.rs`/`report.rs`/`archive_set.rs`/`snapshot.rs`
  read narrowly by two or three dimensions each and by none as a subsystem).
  **Had this not been checked, "queue empty" would have been declared false.**
  The general rule, now twice learned: when an audit produces a list, reconcile
  the list against filed issues item by item before trusting the queue count.
  Filing in a batch drops entries silently (#222 was caught the same way).
  **Rules if this work is ever extended:** catalog-only, never opens a drive (so
  no mhvtl gate is owed and it stays usable on a rebuilt machine with no
  `backend add`); every status visible by default, since ADR-0011 makes retired
  mean unfit-to-write and not unreadable; unplaced rows appear as
  `(not placed)`; counts route through `policy::coverage`, escrow through
  `policy::escrow`, evidence age through `policy::evidence` — never re-derived,
  and never `audit.rs`'s `verify_age` query, which would make never-verified
  volumes vanish. No new top-level command: `browse` is taken twice over and
  `CONTEXT.md` reserves `library` for the changer.
  **Declined and still declined:** TUI, FUSE mount, web view, daemon (#13, #14).
  The changer (`mtx`, slot addresses) is deferred until a real fleet exists.

  8. Standing constraints, unchanged: no new dependencies; never weaken a gate,
     test, clippy setting or `EXPECTED_FAIL`; `tests/on_tape_golden.rs` is never
     re-pinned (a byte change is a CTO decision); `git stash` is banned in every
     form; cargo synchronous, never backgrounded; no GitHub closing keywords in
     commit messages; workers never touch `/dev/nst*` or `/dev/sg*`; the real
     `~/.tapectl` is never touched from this VM; migrations are forward-only and
     the next free number is **017** (016 is
     `016_cartridge_operator_serial.sql` from #197). This line has now been
     stale THREE times — 014 until the #184 worker caught it on 2026-09-16, 015
     until the coordinator caught it later the same day, 016 until 2026-09-17.
     It will go stale again: **verify with `ls src/db/migrations/ | tail -1`
     before writing one, and do not trust this line.**

- **DEEPENING QUEUE 2026-09-11 (attended; CTO said "do all") — COMPLETE, all seven + C2b landed; real-drive pass #4 45/45 on 2026-09-12.**
  The CTO asked for an architecture review and then `/autopilot do all`. The
  queue is the seven candidates of the architecture review — not in the repo
  (report: `/tmp/architecture-review-20260911-180729.html`, artifact
  https://claude.ai/code/artifact/5625257c-2dcb-43ee-aaf5-6c679cb5c3f1).
  Take in this order — dependency and blast radius, not preference:
  1. ~~**C1**~~ — **LANDED `..7b26f57`** (sonnet worker, 7 commits + 1
     coordinator). `policy::escrow::stage_set_coverage(conn, Scope, escrow)`
     owns the SQL; `Scope::{Unit, AllUnits}` filter volumes by `in_service`
     and skip `encrypted = 0` (audit's `encryption` violation owns that);
     `Scope::StageSets` is the write pre-flight (no volume join, fail-closed
     on a missing id); `Scope::UnitAnyVolume` is `catalog locate`, which
     lists retired cartridges on purpose (#57) and so answers escrow for
     every row. The write pre-flight's private JSON parse and its two
     divergent reason strings are gone. **User-visible:** quarantined
     volumes no longer appear in audit/report escrow findings (they are not
     in_service; Copy is defined as unquarantined) — flag to the CTO as FYI,
     not a question. 760 lib / 878 total, gate GREEN.
  2. ~~**C3**~~ — **LANDED `bed8338..ed14c92`** (cherry-picked from a sonnet
     worker, 4 commits). `volume::manifest::Manifest` with `to_toml` (the
     moved hand format, byte-identical — `tests/on_tape_golden.rs` passed
     unchanged) and `from_toml` (serde, tolerant of pre-#134
     `layout_version`); `layout::ManifestUnit`/`envelope::*` are re-exports,
     `EnvelopeManifest` stays a nested view because `rebuild.rs` reads
     `.manifest.manifest.tenant`; `tape_position` is i64 on both sides. Two
     of the three awk fixtures now come from the writer; the #135 decoy
     fixture stays hand-typed because the writer cannot emit a `name` inside
     a slice block. 749 lib / 867 total, gate GREEN, CI read after push.
  3. ~~**C6**~~ — **LANDED `..6551b46`** (sonnet worker, 3 commits). Six
     `pub(crate)` consts in `volume::restore_script` (`AWK_PARSE_FILE_LIST`,
     `AWK_CHECK_FILE_LIST`, `AWK_FIND_ENVELOPE`, `AWK_MANIFEST_HAS_UNIT`,
     `AWK_UNIT_LIST`, `AWK_SELECT_VERSION`) spliced by `.replace` into the
     template; six plain field-extraction awks stay inline. The golden hash
     passed unchanged; three new tests pin fragment presence, no surviving
     placeholder, and no apostrophe in any fragment. Tests reference the
     #131/#133/#135 rules by name now. 763 lib / 881 total, gate GREEN.
  4. ~~**C7**~~ — **LANDED `..ae2c4ee`** (sonnet worker, 4 commits).
     `volume_identify`, `read_slices`, `compact_read` and `restore_raw` take
     `&mut dyn Store`; the CLI opens `TapeStore::open_read` once (the
     `Compact` arm scopes its read store so the fd closes before
     `compact_write` reopens the device); `restore_raw`'s private test twin is
     gone — it had silently dropped the mismatch `tracing::error!`, which is
     what a twin is for. `rebuild_from_volume` already sat over
     `rebuild_from_store` and was left alone. One line in `tests/mhvtl_e2e.rs`
     changed for the new signature (standalone commit). Write sessions'
     `TapeStore::open` (the capacity seam) untouched. 769 lib / 887 total.
  5. ~~**C5**~~ — **LANDED `..e6d800c`** (sonnet worker, 5 commits).
     `db::ontape_catalog` owns SCHEMA, `Generation::{Original,
     WithOwnershipAndReceipts}`, `detect_generation` (probes `tenants` +
     `key_fingerprints`; a file with one but not the other is refused as
     corrupt/hand-edited, naming which half is present), typed rows,
     `write`/`read`; `catalog_snapshot` is a compatibility surface;
     `rebuild::Supplement::load` is a caller. Shape unchanged. **Queued CTO
     question:** a generation STAMP inside catalog.db (bytes on tape) — not
     needed today; the probe is the reader. 766 lib / 884 total, gate GREEN.
  6. ~~**C2**~~ — **LANDED `..d13de21`** (sonnet worker, 4 commits). The
     JSON shape of every row listing was PINNED first (one test per struct,
     from the pre-refactor `json!` arm), then eight row structs got typed
     fields + `Serialize` with `#[serde(rename)]`/`serialize_with` so both
     views derive from one struct; `catalog.rs` no longer reverse-parses its
     own display strings. Three commands (`tenant list`, `key list`, `unit
     list`) keep serializing `db::models` directly — richer than the row,
     so wiring the row would change the contract either way; they got
     `Serialize` + a parity pin and a doc comment. **Queued CTO question:**
     twelve table-only columns have no `--json` counterpart (e.g.
     `FileRow.modified`, `SnapshotRow.{files,size,created}`); adding keys is
     a contract change. 777 lib / 895 total; no tape path, no gate owed.
  7. ~~**C4**~~ — **LANDED `..308b664`** (sonnet worker, 2 commits).
     `cli::audit::CHECKS` — 11 rows (8 per-unit with their statuses, 3
     archive-wide), one runner; `policy_unresolvable` is what the runner
     emits when `resolve` fails, not a row. Findings text and order
     identical; 45 tests unchanged + 4 (the #138 scope table is now a
     property test). One edge made real: `audit --unit <retired-unit>` now
     runs no checks — the #138 table always said `retired: no`; the old code
     only honoured that for the bulk path. 767 lib.
  **All seven landed.** CTO batch answered 2026-09-11 evening: (Q1) **no
  generation stamp** in catalog.db — the shape probe is the reader;
  (Q2) **add the twelve table-only columns to `--json`** — additive, pins
  updated deliberately (follow-up **C2b**, LANDED — twelve keys, raw values, names following each command family's existing `--json` conventions; pins extended in place); (Q3) **keep
  `in_service`** for escrow findings — quarantined volumes excluded, per
  Copy's definition.
  **#139 LANDED `..b10b089`** (2026-09-12, sonnet worker, 5 commits): `init
  --escrow-public-key <KEY_OR_FILE>` adopts the original escrow identity at
  init through `key::adopt_escrow_recipient`, shared with `key import
  --escrow` so the two cannot drift; the key is parsed BEFORE the first side
  effect, so a bad value leaves nothing on disk (verified: exit 2, empty
  home); conflicts with `--no-escrow`; `--json` keys unchanged; man pages
  regenerated, zero drift; five smoke tests. The DR recipe is now one
  command. 784 lib / 907 total. **The queue is empty; the software side is
  at a plateau — what remains is the CTO's: the Heir Kit ceremony and the
  first production write (`docs/handoff.md`).**
  **Lesson (C4 caught it in the act): `git stash` is shared across every
  worktree of one `.git`.** A worker popped another worker's entry. No loss —
  it noticed and restored — but the template now bans `stash`; baselines run
  in a detached worktree or from a patch file.
  Rules for this queue: one worktree sub-agent per item (sonnet), coordinator
  reviews and cherry-picks, full gate after each, mhvtl gate for anything under
  src/volume, src/tape, src/store.rs or generated RESTORE.sh, push, READ CI.
  Golden tests for C3/C6 are written by the coordinator FIRST and must pass
  before dispatch, so a worker cannot move bytes and re-pin.
- **RUN 2026-09-11 (unattended, then attended) — CLOSED 2026-09-11 evening.**
  Three rounds: #125/#126/#130/#132/#133 + symlink restore; #134/#135/#136
  (`catalog rebuild`); the design review's six items (#138, third escrow
  state, catalog.db as rebuild source, attestation, DR docs, lifecycle arm d).
  Real-drive passes #1–#3 all 45/45 with bytes read back off the cartridge.
  Full account in `docs/runs/2026-09-11-unattended.md`; rules that outlived
  the run are in `.claude/skills/unattended-run/SKILL.md`. Open follow-up:
  #139 (`init --escrow-public-key`).
- **DEVICES MOVED — the 2026-09-10 entry below is superseded on this point.**
  The VM reboot happened. The **mhvtl gate is GREEN 26/26** against an empty
  `EXPECTED_FAIL` manifest and is fully usable again; real-LTO-6 validation no
  longer substitutes for it. Resolve drives by serial through
  `/dev/tape/by-id/`: `scsi-HUJ808A5L4-nst` is the **real HP LTO-6**
  (now `/dev/nst0`, cartridge `EW7VWMVKF6`, expendable), `scsi-XYZZY_A1..A4`
  are **mhvtl** (now `/dev/nst1`-`nst4`, changer `/dev/sg4`, 43 slots loaded).
  The numbers swapped across the reboot and will swap again — a gate leg that
  defaulted to `/dev/nst0` read the real drive for three runs and passed
  against the wrong tape. Always set `TAPECTL_GATE_TAPE`.
- **RUN 2026-09-10 (real-LTO-6 follow-through) — CLOSED 2026-09-11.** Landed
  #115-#124, #127-#129 and #131; lifecycle suite 277/2/27; mhvtl gate GREEN
  26/26; CI green at `7150132`. Full account in
  `docs/lto6-session-journal-2026-09-10.md`. Its device and gate claims are
  superseded by the entry above; its **lessons stand**, chiefly: two of the
  three most serious hardware findings were in the *measuring instrument*, and
  every failure #128 blamed on single-cartridge media was a real bug. Any
  harness number arguing for a design change gets a controlled re-measurement
  first, and "the test environment can't do this" is a hypothesis, not a
  diagnosis — the cheap discriminator is re-running multi-cartridge on mhvtl.
  CTO batch answered 2026-09-10: (Q2) pre-escrow-tape copy →
  `--allow-missing-escrow` override, default refuse. (Q3) `init` creates the
  escrow identity. (Q4) backend error+example now, `backend add` is #126.
  Recorded in design-errata §2.16/§7.
- **CTO BATCH ANSWERED 2026-08-01 (five decisions, recorded in ADR-0009,
  commit 9ee0658). #69 IS UNBLOCKED AND IS NEXT — it is the only open
  `severity:high`.** The deferral covers the **ceremony** (printing,
  tamper-evident envelopes, distribution), NOT the command; #68 is closed
  and the escrow recipient is live in the write path. Ratified:
  1. Build `key escrow-kit` end-to-end, stop at the printed artifact.
  2. The bundle is the **full `tapectl.db`**, not #83's filtered
     `catalog.db` — the filtered schema has no `locations`/`cartridges`, so
     it tells an heir what exists but not which cartridge to fetch. Safe
     because the DB holds no secret material (only `tenants.public_key`;
     private halves are files under `keys/`).
  3. Output is **self-contained HTML (inline SVG QR, print styling) + a
     plain-text `COVER.txt` twin** carrying the same words and the key in
     retypable Bech32. The `.txt` is the decades-scale artifact. PDF was
     rejected (heavy dependency, less inspectable).
  4. **Kit staleness is recorded and warned about advisorily** — an
     `events` row on generation, and an `audit` check at exit 1, never 2,
     when volumes were sealed since. ADR-0005 names that failure and
     rejects *enforced* discipline; an advisory check is neither
     enforcement nor memory, so it sits in the gap. ADR-0004 holds.
  5. #113's fix was the deterministic park hook — **landed first on
     purpose**, so the gate is trustworthy before it is used to validate
     #69. Fix the measuring instrument before the measurement.
  Open risks named to the CTO and not yet decided: the **QR crate is a new
  dependency** in a tree that pins deliberately (pick one with no
  transitive image stack, pin it), and #69 grows `audit` to a **seventh**
  operator-facing check. #69 lands in `src/crypto/` ⇒ full mhvtl gate.
- **Mode: PHASE 3 (from 2026-07-31), CTO-scoped.** Phase 2 ran to completion
  — every phase-2 issue closed except **#69 (Heir Kit)**, deferred by the
  CTO for a physical step (printing, tamper-evident envelopes) no agent can
  perform. R&D exited 2026-07-28; the design docs are settled reference.
  Gate `EXPECTED_FAIL=()`, so zero slack — any failure is a hard stop.
  The three hard stops are untouched and remain CTO calls: the first
  production write, the LTO-6 hardware session, and #69's physical step.
- **Phase-3 queue, re-triaged 2026-07-31 against shipped code. Take in
  this order — the ordering is a dependency, not a preference:**
  1. ~~**#70**~~ — **LANDED 2f62aad, closed 2026-07-31, CI green.**
     `contrib/systemd/` (wrapper + service + timer; in `packaging/tree/` since 2.6.0) plus an operator-guide
     section; no Rust change. Three decisions worth not re-litigating:
     `report verify-status` KEEPS exit 0 (the verification-age check with
     real exit codes is already one of `audit`'s six §2.20 checks — do not
     give a report command an exit code to serve a wrapper); **audit exit 1
     is a unit SUCCESS** via `SuccessExitStatus=1`, only exit 2 fails,
     because alerting on advisory warnings makes the audit blocking by the
     back door (ADR-0004); and healthcheck pinging **fails open** — unset
     URL, missing curl, or a failed ping never changes the run's exit
     status (same rule as #97's dar probe). The service must set `User=`
     AND `Environment=HOME=` explicitly: `src/config.rs` resolves the
     config root purely from `$HOME` and a systemd service inherits none.
     Documented caveat, not a defect: an audit firing during a
     `volume write` logs a spurious "recovered orphaned write sessions"
     event, because `db::open`'s sweep marks `in_progress` sessions
     `interrupted` (resumable, revalidates on resume — nothing is lost).
     The original entry, for context: **#70** (systemd timer for `audit` +
     `report verify-status`). Its
     stated hard dependency #45 is CLOSED and verified in code
     (`fsck_exit_code`, `exit_if_nonzero`, `init_tracing` → stderr), so the
     scheduled jobs can signal failure. #13 permanently rejected the daemon
     shape; a **timer is the sanctioned alternative** — do not drift toward
     a daemon. Metadata-only: no tape, no restore path, no new deps.
     Scheduling changes *when* the audit runs, never *whether* it blocks.
  2. ~~**#73**~~ — **LANDED `654093a..4ac27aa` (11 commits), closed
     2026-07-31. Gate GREEN 26/26, CI green, 694 tests (was 656).**
     Migration 007 (`locations.kind`, `archive_sets.warehouse_copies`,
     `volume_deposits`), the `warehouse_copies` knob through all three
     policy layers, `location add --kind`, `volume deposit add|list|
     remove`, deposits first-class in every copy/location derivation, an
     `audit` check, warehouse evidence as its own class, operator-guide
     section. What to know before touching any of it:
     - **A warehouse copy is a DEPOSIT of an existing sealed volume**, in
       `volume_deposits` — never a new `volumes` row, never a change to
       `volumes.location_id` (single-valued on purpose: "where do I go to
       fetch this cartridge"). The migration header argues this at length
       so nobody "unifies" it into a `volume_locations` join table.
     - **No checksum / uri / credential columns**, ever. tapectl did not
       perform the upload, so a typed-in checksum is a claim about a
       claim; `locations.description` holds `s3://bucket/prefix`.
     - **`policy::coverage` now owns `copy_count_expr` /
       `location_count_expr`.** SIX sites hand-wrote the location count
       and would each have under-counted a warehouse copy — #96's failure
       mode in a new dimension. Twelve call sites route through them now.
       Never inline either expression again.
     - **`unit mark-tape-only` and `snapshot mark-reclaimable` now pass on
       one tape + one deposit.** Intended (ADR-0006: the catalog claims
       the copy so it can reason about it; ADR-0004 keeps it advisory),
       but both greenlight deleting local data, so the evidence line at
       those moments names the deposit and says it is never re-verified.
     - **A deposit stops counting when its source volume stops being
       `sealed`.** Conservative by choice: a deposit can never be the
       thing that keeps a unit looking covered after its tape went bad.
     - Residuals filed: **#100** (`volume move` still accepts a warehouse
       destination) and **#101** (`volumes.storage_class` did NOT "become
       meaningful with #73" as errata row 32 claims — decide populate/
       surface/drop and correct the errata row in the same commit).
  3. ~~**#72**~~ — **LANDED 7a92dce, closed 2026-08-01, CI green.** The
     documented rclone/aws-cli procedure (native S3 stays out; ADR-0006 is
     NOT amended and `WarehouseStore` stays open on the same seam). Docs
     only, composing `restore raw-volume` (#63) + `volume deposit add`
     (#73). **The retrieval path was verified end-to-end on a real dumped
     volume before it was written**, which caught two traps that
     transcribing the on-tape system guide would have got wrong:
     - **The front index and seal marker dump as FULL NUL-PADDED tape
       blocks** (524288 bytes, 520311 NUL) — they are the two files that
       cannot carry their own hash, so there is no length to truncate to.
       Content files ARE trimmed exact. Applying `tr -d '\0'` uniformly,
       or omitting it, is wrong for half the files.
     - **Slice number is NOT tape position, and slices do not start at 0**
       (position 8 on the verified volume, after the envelopes). The
       mapping is each `[[units.slices]]` block's `number` +
       `tape_position` in the envelope MANIFEST.toml. Filename order
       yields a broken archive.
     Proof: decrypted slice matched manifest `sha256_plain`; `dar -x` was
     `diff -r`-identical to source. The guide states which of its own
     lines were executed (tapectl/age/dar) and which were not (rclone/aws
     — not installable from apt here). Heir-kit obligation recorded on #69.

  **THE PHASE-3 QUEUE IS EMPTY (2026-08-01), and the three CTO calls it
  raised have all been executed:**
  - **#20 CLOSED as delivered.** All 15 children closed, gate GREEN 26/26
    with `EXPECTED_FAIL=()`. #26 (EOT) was *rejected* by ADR-0007, not
    built. The block-size question survives independently in
    `v2-open-questions.md` §5 — closing the epic did not lose it.
  - **#65/#66/#67 AUDITED, DECOMPOSED, CLOSED.** Full item-by-item verdict
    tables are recorded as closing comments on each. Roughly a third were
    already DONE or SUPERSEDED — the usual rate; **#66's `key export --qr`
    rider was correct**, and **#65's `--depth` item was invalid as
    written** (no such flag exists; it is a vestigial fn parameter).
  - **#101 DROPPED the column** (migration 008, `7b546f4`), errata row 32
    corrected in the same commit. Note **migration 008 is now taken** —
    #107 (`tape_alerts`) is 009.
  **PHASE 4 = the decomposed backlog, severity then value:**
  ~~**#102**~~ — **LANDED 57d731e, closed 2026-08-01. Gate GREEN 26/26, CI
  green, 704 tests (was 694).** `RestoreScratch` RAII guard removes
  `.tapectl-restore-tmp` on every path out of `restore_unit`. Keep three
  things: it is **not** `tempfile::tempdir()` on purpose (the scratch dir
  must sit under the destination — dar extracts from it, and a slice set
  can be hundreds of GB, so a tmpfs `/tmp` is the wrong home);
  removal failure **warns naming the path and does not escalate** (the
  operator must know plaintext remains, but a cleanup error must not mask
  the original failure, and `Drop` cannot return one); and the **wiring
  test** is the one that matters — deleting only the `let _scratch = ...`
  binding fails exactly that test and none of the three guard tests. The
  mhvtl gate does NOT cover this path: its restore legs use fresh
  destinations and succeed, so they never fail partway.
  ~~**#103**~~ — **LANDED b46ffe1, closed 2026-08-01. CI green, gate GREEN
  26/26 (see the flake note below), 726 tests.** New `src/naming.rs`:
  `validate_tenant_name` / `validate_unit_name` / `validate_volume_label`,
  called at the FOUR creation sites (`tenant add`, `unit init`, `unit
  rename`, `volume init`) and **never on the load path** — which is what
  makes it safe for existing installs and dissolves the
  grandfather-vs-migrate question entirely. Keep in mind:
  - **It was a real defect, demonstrated:** with validation removed,
    `add_tenant("../../escaped")` returns `Ok(1)` and writes BOTH PRIVATE
    KEYS two directory levels above `keys/`. That capture is the negative
    control.
  - **Unit names are hierarchical** (`tv/breaking-bad/s01`, and
    `collection sync` generates `{collection}/{relative path}`), so `/` is
    a validated SEPARATOR for units and a rejected character for tenants
    and labels. Never "simplify" the three functions into one.
  - **Volume labels were the same defect at a third site** the issue did
    not name (`{staging}/clone-{from_label}-{unit_name}`).
  - Allowlist, not blocklist; leading `-` and `.` also refused.
  ~~**#113 — THE GATE FLAKE IS FIXED.**~~ **LANDED f5e716e, closed
  2026-08-01. Five consecutive gate runs GREEN 26/26, CI green, 718 tests.**
  Fixed at the source, not tuned: `TAPECTL_TEST_PAUSE_AFTER_PLAN` names a
  marker path, `execute` parks at exactly the BOT state and creates that
  file, and the gate waits for **the file** — a fact, not a timing guess —
  before signalling. No sleeps anywhere in that arm. What to keep:
  - **The env var is read at ONE boundary (`park_marker_from_env`) and
    passed into `run_entries` as a parameter.** Not decoration: env vars
    are process-global, so an in-process test that set one would leak into
    every other test running in parallel in the same binary — the exact
    nondeterminism being removed. Never move the lookup back inside.
  - **A test hook on the production write path is justified, not hidden:**
    runtime check because `#[cfg(test)]` can't reach integration binaries
    (#87); unset ⇒ not one branch taken (pinned by a test); warns loudly so
    it can never park silently on a real tape; times out after 120s into a
    normal write so a gate that never signals fails on its assertion rather
    than hanging.
  - **One green run proves nothing about a 1-in-3 flake.** Five consecutive
    full runs was the bar (~13% under the old behavior). Use that standard
    for any future flake fix.
  - The two "retune the sleep" remedy strings were stale and are fixed; they
    now name the park hook and forbid widening the bound.
  **Historical note — the flake as originally recorded:**
  `resume_bot` failed 1 run in 3 with "expected between 0 and 0
  confirmed-written positions, got 1". It is structural, not tuning: the
  arm waits on `writes.status='in_progress'` (true at `plan()`, before any
  entry) and then signals, so the writer can confirm entry 0 inside the
  delivery window. **Do NOT widen the bound to `0 1`** — that converts arm
  1 into a duplicate of `resume_midwrite` and deletes the BOT case. Also
  note the assertion's own remedy text ("retune the sleep") is stale;
  there is no sleep any more. If the gate reds on `resume_bot`, check
  #113 before assuming your change caused it — but never just re-run
  until green.
  ~~**#104**~~ — **LANDED e1def28, closed 2026-08-01. CI green, 712 ungated
  tests (was 704). No gate — no tape-path file touched.** `db fsck` now
  collects every `PRAGMA integrity_check` row, shares one transaction across
  both `--repair` DELETEs, and logs a `system`/0/`db_fsck_repair` event
  **inside** that transaction. Three things to keep:
  - **The clean-case predicate is `len()==1 && [0]=="ok"`.** A healthy
    SQLite DB returns exactly one row reading `ok`, never zero — so
    `integrity_ok` must not be derived from emptiness, from
    `contains("ok")`, or from "first row is ok" (which *was* the bug).
    Fixing the loop and leaving that test naive only relocates it.
  - **`db::open*` sets `PRAGMA foreign_keys = ON`, so orphans of this shape
    can no longer be created through tapectl at all.** The orphan checks
    serve older, hand-edited, or partially-restored databases. The fixture
    drops the pragma only to insert, then restores it so the repair runs
    under production FK semantics — don't "simplify" that away.
  - **`FsckReport::repaired` counts deleted ROWS, not categories.** Nothing
    reads it (`fsck_exit_code` does not); it renders as `repaired=N`, where
    a category count is meaningless. The fixture is deliberately asymmetric
    (2 writes + 1 slice) so the two cannot be confused.
  Not covered, stated rather than implied: the genuinely-corrupt multi-row
  integrity path needs a real damaged file the ungated suite cannot
  synthesize portably.
  ~~**#105**~~ — **LANDED f41c339, closed 2026-08-01. CI green, 715 ungated
  tests (was 712). No gate — only `src/policy/mod.rs` touched.** Every layer
  of `policy::resolve` now propagates instead of falling through to the
  weaker system defaults. Four things to keep:
  - **THREE sites, not the two the issue names.** `required_locations` was
    `if let Ok(arr) = serde_json::from_str(..)`, so corrupt JSON yielded an
    EMPTY vec — "no locations required" — the same downgrade in a third
    place. Checked all three writers first: each stores a `serde_json`
    array or NULL, so a non-NULL unparseable value is only ever corruption.
    Had any writer been able to store `''`, propagating would have newly
    failed healthy units.
  - **The absent dotfile MUST stay silent.** `dotfile_path.exists()` is the
    whole absent-vs-present split (#92: absent = defer upward). A test pins
    it, because conflating the two makes every unit without a dotfile fail.
    TOCTOU (present at the check, gone at the read) deliberately errors.
  - **A dangling `archive_set_id` is MAPPED, not propagated raw** — bare
    "Query returned no rows" reaching an operator through `audit`'s message
    is unactionable, so the error names the unit and the id.
  - **A pre-existing test asserted the defect as intended behavior.** Its
    own comment showed the real intent was panic-safety, which `Err`
    satisfies as well as `Ok` — so the assertion was TIGHTENED, not the
    behavior loosened. Worth expecting more of these: a silent-fallback
    fix will often collide with a test that pinned the fallback.
  Residual filed as **#114** (`audit`'s `policy_unresolvable` action line
  always blames the dotfile; now often wrong). Deliberately NOT folded in —
  the honest fix needs a policy-source discriminant on the error, and the
  cheap alternative trades wrong advice for vague advice.
  **#106** (fire-risk global threshold), **#107**
  (`tape_alerts` — gate, migration 009), **#108** (staging-clean permanent
  orphan — gate), **#109** (`--home`/`--config` — looks gate-free, is NOT:
  the gate script depends on the hijack), **#110** (grouped one-liners),
  **#111** (harness hygiene), **#112** (`main.rs` extraction), **#100**
  (`volume move` to a warehouse). Every one was verified against shipped
  code on 2026-08-01, so for once the backlog is NOT stale — but re-check
  anything that sat unworked for a while.
- **Not in the phase-3 queue, but needing a CTO call soon:** **#20** is an
  open `severity:high` epic whose stated acceptance — *"verify-gate legs 1
  and 4 green with EXPECTED_FAIL empty"* — is literally the current state,
  with its Store-seam child #71 closed and the typestate session shipped in
  the v2 regear. It looks complete-but-unclosed (the #27 pattern) and is
  misrepresenting project state. Surface it; do not close an epic
  unilaterally. The LOW umbrellas (#65/#66/#67) are 2026-07-20 grab-bags
  that likely overlap work #61/#62/#97 already landed — decompose or close
  them, never implement as written.
- **Queue (re-triaged 2026-07-29; highs cleared 2026-07-30):**
  **CTO ruled ALL phase-2 issues gate exit**, so severity drives *ordering*,
  not scope. **Every phase-1/phase-2 high is now closed** — the four numbered
  highs (#45, #89, #48+#47, #49) plus #27 and #25. What remains is mediums,
  then lows. **#69 (Heir Kit) deferred by CTO** — it has a physical step
  (printing, tamper-evident envelopes) no agent can perform. Skip `epic`,
  `wontfix`, `needs-human`.
  **Next up (mediums, no hard order — pick by blast radius):** #87, #56, #55,
  #54, #53, #52, #44, #46, #93, #95, #51. Prefer ones outside the gate's path
  set when parallelising. (#94, #90, #96, #92, #87, #56, #54, #55, #52,
  #53, #93, #44, #46 closed 2026-07-30; #97/#98 filed as residuals.)
  **ALL phase-2 mediums are now closed.** Remaining queue is lows only:
  **THE PHASE-2 QUEUE IS EMPTY (2026-07-31).** Every phase-2 issue is
  closed except **#69 (Heir Kit)**, which the CTO deferred because it has a
  physical step — printing, tamper-evident envelopes — that no agent can
  perform. `EXPECTED_FAIL=()` is empty, so the mhvtl gate has zero slack.
  Closed 2026-07-30: #91. Closed 2026-07-31: #59, #50, #51, #98, #62, #43,
  #61, #97, #99, #95, #63, #83.
  **Before starting new work, re-triage.** The remaining backlog is phase-3
  (#70 scheduled advisory ops, #72 WarehouseStore, #73 warehouse locations)
  plus the LOW umbrellas (#65/#66/#67) and the epic (#20) / map (#1). Those
  were written pre-v2 and against older code — the single most valuable
  habit from this session was **auditing each issue against shipped code
  before implementing it**; roughly half of phase-2 turned out materially
  stale. Do that first, and expect phase-3 to need re-specing more, not
  less, since ADR-0006's store seam landed after those issues were filed.
  **`restore raw-volume` exists (#63)** — `src/volume/raw.rs`, DB-less by
  signature (`restore_raw(device, block_size, dest, expect_label)`),
  read-only (`TapeStore::open_read`), streaming. It dumps by position from
  the front index, naming files `{position:04}_{type_label}.bin` — the
  index carries no unit/tenant names by invariant, so friendlier naming is
  impossible without reintroducing the DB dependency the command exists to
  avoid. Verified on a real sealed tape: 23 files, 21 verified, 0
  mismatched, from a home whose DB had never seen that volume.
  **#83 changes what is written into the operator envelope — i.e. bytes on
  tape.** It is the one remaining item that touches the tape format, so it
  needs the envelope traps from #87 (hand-rolled `Header::new_gnu()`, never
  `append_file`/`append_path_with_name`, whose pax/ustar records pass every
  Rust test and break only the bash-`tar` heir legs) and a full mhvtl gate.
  **Session-dir GC is live (#95).** `staging clean` reclaims
  `{staging.directory}/sessions/*` matched to `writes.session_dir` by
  **exact equality** (never prefix/label — two attempts on one volume
  differ only by uuid). RETAIN while any row is `planned`/`in_progress`/
  `interrupted` (the resumable set); RECLAIM when all are `completed`/
  `failed`/`aborted`. §3.5 literally says "terminal-success", which would
  retain failed dirs forever; its own parenthetical names `interrupted` as
  the thing that must not be reaped, so the retention set is the resumable
  set. Reasoning is in the code comment — do not "correct" it back.
  **Orphan session dirs (zero referencing rows) are NOT deleted without
  `--force`** — a live `build()` that hasn't committed its `plan()` rows
  yet is indistinguishable from crash garbage. Leaking beats racing a
  writer. Same instinct as #98's sweep.
  **Lockfiles are reclaimed only for terminal stage sets** (`staged`/
  `failed`/`cleaned`, never `staging`) — deleting one while a process
  holds the flock lets a second process lock a different inode at the same
  path with both believing they hold it.
  **ADR-0004 Tier-1 evidence display is now COMPLETE (#99)** at all three
  destructive ops the ADR names — `volume retire`, `unit mark-tape-only`,
  `compact-finish`. `remaining_coverage_evidence` takes `Option<i64>`
  (`None` = "all eligible coverage", a real SQL branch, never a sentinel).
  If a fourth destructive op ever appears, wire it here too.
  **`compact_finish` returns a per-unit report** and BOTH its CLI call
  sites print it (`CompactFinish` and the combined `Compact`) — wiring one
  and not the other is the easy miss.
  **External-capability checks must FAIL OPEN (#97).** `dar -V` capability
  parsing (`dar::version::parse_capabilities`) starts with everything
  supported and only REMOVES on a positively-parsed `NO`; a missing block,
  absent line, odd verdict, garbage, or an unrunnable dar all leave the
  algorithm accepted. Hard-rejecting on unrecognised external output turns
  a helpful check into a tool that refuses to run on someone else's distro.
  Same rule for any future probe of an external binary.
  **This box reports YES for every dar compression algorithm**, so
  rejection cannot be tested against the real dar — use synthetic `-V`
  text for the parser, and a stub `dar` script for the end-to-end wiring.
  Parser tests alone would pass even if the caller propagated the error
  instead of failing open, which is the defect that actually matters.
  `lzma` rides the `xz compression (liblzma)` line; all eight allowlist
  entries are verified-valid dar names — do not "clean up" that list.
  **`meta.schema_version` is a STALE RELIC — never trust it (#61).**
  Migration 001 writes it as `'1'` and nothing bumps it;
  `rusqlite_migration` keeps the real applied level in `PRAGMA
  user_version` (currently 6). Any code needing the schema version reads
  `user_version`. The stale row is inert only because nothing else reads
  it — do not wire anything to it.
  **`db export` streams a full dump** (`src/db/export.rs`): tables
  enumerated from `sqlite_master` at runtime (never hardcode — that drift
  is what made the old version wrong), rows written straight to a
  `BufWriter<StdoutLock>` so peak RAM is one row, and FTS5 virtual tables
  plus their `<vtab>_*` shadows excluded as derived binary state. If you
  add a virtual table, the exclusion handles it automatically.
  **`dar` is a documented HARD test dependency (#43).** The ungated suite
  is NOT hermetic — 13 tests shell out to a real dar.
  `tests/test_dependencies.rs` asserts it once by name and **fails** rather
  than skipping: those tests are the staging-pipeline regression guards, so
  a silent skip yields a green suite that verified none of the pipeline.
  If you add a dar-dependent test, add it to that file's list. Fixtures
  resolve `"dar"` via PATH — never hardcode `/usr/bin/dar`.
  **"Honest skips" means VISIBLE, not merely present.** #43's tempting fix
  was to skip the 13; that would have converted 12 loud failures into
  invisible non-events one iteration after a months-long signal loss was
  found. When a test can't run, prefer a named failure over a quiet pass.
  **Staging is now flock-guarded (#98).** `stage_create` holds an exclusive
  flock on `<db_parent>/locks/stage-<id>.lock` for its lifetime; the
  `db::open` sweep probes that lock to tell a crash from a live run.
  Three rules any future change here must keep:
  (a) **the sweep MARKS ONLY, never touches files** — it runs on every
  `db::open` including read-only commands, so deleting there means a read
  can destroy staging data; deletion belongs to `clean_staging`;
  (b) **order is INSERT → flock → COMMIT** — under WAL the row is invisible
  until commit, which is what stops a concurrent sweeper seeing a live row
  with a free lock;
  (c) **the `writes` sweep stays NOT lock-aware** — `layout-session.md`
  (~line 157) makes "still `in_progress` at open ⇒ live writer" load-bearing
  for `rehydrate`, and `interrupted` degrades safely anyway.
  Use `nix::fcntl::Flock` (guard type); the free `flock` fn is deprecated
  since nix 0.28 and fails the clippy gate.
  **`tests/cli_smoke.rs` now costs ~37s** (was ~0.2s): #98's two tests need
  dar to run long enough to be caught mid-flight, on a deliberately
  incompressible fixture. Accepted — shrinking it would make a safety test
  racy. Budget for it when judging suite wall-clock.
  **Two CTO decisions ratified 2026-07-31 and recorded in
  `docs/design-errata.md`** — read the rows there before touching either:
  `preserve_acls` KEEPS its config field and column (dar has no
  independent ACL switch; ACLs ride EAs), with the no-op surfaced by
  `config check` via `policy::subsumed`; and restore uses **detect-and-fail**
  on overwrite collisions.
  **The restore-collision detector is counter-intuitive — do not
  "simplify" it.** dar under `-Q` silently skips a colliding file and
  EXITS 0. The skip is tallied under `ignored (excluded by filters)`,
  while `not restored (overwriting policy decision)` — the counter whose
  name fits — reads **0**. The only per-file signal is the stdout line
  `<path> not restored (user choice)` (stdout, not stderr). A test pins
  the real captured output and asserts a skip is found despite that zero,
  precisely to stop a future refactor from reading the summary block.
  **`#62` inherits two decorative keys from #59** (`backends.lto[].block_size`,
  `packing.min_free_for_append`) — parsed by serde, read by nothing.
  **A real-dar test pattern now exists** (`src/dar/restore.rs`'s
  `real_dar_collision_is_reported_as_a_failed_restore`): it shells out to
  `dar` and skips when absent, keeping the ungated suite free of
  external-binary requirements. Use that shape if wiring needs real-dar
  coverage — and note the mhvtl gate does NOT cover restore collisions,
  since its restore legs use fresh destinations.
  **`parse_size_to_bytes` now returns `Result` (#59) and `policy::resolve`
  with it.** Sizes are validated at `Config::load` (`validate_sizes`), so a
  bad `defaults.*` or backend value fails loudly at the boundary. A bare
  number is VALID and means bytes — do not "tighten" this into a suffix
  allowlist. `audit` catches `resolve`'s Err and reports
  `policy_unresolvable` as a VIOLATION that names the skipped checks;
  keep that shape, because a unit whose policy won't resolve has none of
  its other checks run and would otherwise read as clean.
  **`backends.lto[].block_size` and `packing.min_free_for_append` are
  decorative** — parsed by serde, read by nothing. #59 deliberately left
  them unvalidated (validating a field that does nothing gives false
  assurance). They belong to **#62**'s decorative-key honesty work.
  **`slice_arg_for_dar` (`staging/mod.rs` ~695–770) stays as-is.** Its doc
  justifies handing dar the operator's raw string BECAUSE the parser was
  untrustworthy. That premise is now gone, so "simplify it to use the
  parsed byte count" looks obvious and correct — it is not: it moves real
  on-tape slice boundaries for every unit. Leave it alone absent a ticket
  that decides that explicitly.
  **Lesson from #91 (2026-07-30): scope the issue against the ADR, not just
  against the issue's own Acceptance clause.** #91's Acceptance named only
  `volume retire`, but ADR-0004 names THREE destructive ops that must show
  the Tier-1 display (retire, `unit mark-tape-only`, `compact-finish`). The
  worker satisfied the issue exactly and still left two-thirds of the ADR
  unimplemented — and did not flag it, because nothing in its prompt asked
  it to read past the issue. #99 tracks the remainder. When an issue cites
  an ADR, read the ADR and diff its claims against the issue's scope before
  writing the worker prompt.
  **Second #91 lesson — a formatter is only as honest as its narrowest
  render context.** `describe` named the WEAKEST remaining copy using
  ADR-0004's single-copy wording ("coverage ... rests on L6-0009, never
  verified"), which asserts sole dependence. In `print_retire_impact` and
  the `--json` array the copy count sits alongside, so it reads correctly;
  but `cli::consent::confirm` prints each fact as a STANDALONE line, and
  ADR-0008 calls that prompt the one moment the operator is guaranteed to
  read. The misleading render landed exactly where it hurt most. Any string
  destined for `confirm`'s `facts` must be true read alone, with zero
  surrounding context — check every new fact line against that bar.
  **`src/policy/evidence.rs` is now the single place for evidence-age
  derivation** (`remaining_coverage_evidence` + pure `describe`). It
  deliberately does NOT match `audit.rs`'s `verify_age` query: per-volume
  rows not a unit-level MAX, `outcome='passed'` in a LEFT JOIN's ON clause
  (a WHERE turns it back into an inner join and never-verified volumes
  vanish), `coverage::eligible` on the volumes alias, and exclusion of the
  volume being consumed. Copy `audit.rs`'s query into a new evidence call
  site and the line will cite the very volume being retired as its own
  remaining coverage.
  **The gate now has leg 5: interrupt+resume (#93), 3 arms + verify/restore,
  and it RUNS LAST because it erases the tape legs 1-4 wrote.** Gate is now
  ~1m50s. Two facts any future gate work needs: **bash sets SIGINT to IGNORED
  for background jobs** in a non-interactive shell, so a signal sent before
  tapectl's `ctrlc::set_handler` runs is silently dropped; and `volume write`
  spends its first seconds in build/validate (full-hashing every staged
  slice under `--prewrite-hash`, off by default since ADR-0012 2026-09-30) with the front zone + envelopes written before any slice — so
  "sleep N then signal" is unreliable at both ends. Wait on a DB precondition
  instead; the observed wait for one arm varied 4s..30s across runs.
  **There is now a process-level test layer (`tests/cli_smoke.rs`, #44).** It
  spawns the compiled binary via `env!("CARGO_BIN_EXE_tapectl")` — no
  `assert_cmd` dep. The config root resolves purely from
  `std::env::var("HOME")` (`src/config.rs:58`), so a `TempDir` as `HOME` fully
  satisfies the never-touch-real-`~/.tapectl` guardrail — but assert
  `<tmp>/.tapectl/tapectl.db` exists, because an exit-code-only assertion
  passes just as happily if the redirect silently failed. **Every `--json`
  assertion must parse the WHOLE stdout**, which is the only live guard
  against the #56 trailer defect; extend this file rather than inventing a
  second CLI harness. **All DB test fixtures now run the real ordered
  migration runner via `db::open_memory()`** — never hand-apply an
  `include_str!` migration again, especially not a non-contiguous subset
  (001+005 and 001+002+003 were the two real defects #44 removed).
  **Staging file naming is now `{uuid12}_v{version}_s{stage_set_id}.`** (#53)
  and lives in ONE place: `archive_base_name` / `archive_base_prefix` in
  `staging/mod.rs`. `stage_create` and `cleanup_failed_stage_set` both call
  them — if you change one, the other follows automatically. #54's
  end-to-end test is the lockstep guard (verified: reverting cleanup to the
  old per-snapshot shape fails it). `catalog_base` stays PER-SNAPSHOT on
  purpose — the `existing_catalogs == 0` guard extracts once and later stage
  sets reuse it; "making the naming consistent" is the wrong move.
  **Re-staging vs read-slices:** a re-stage yields DIFFERENT checksums (dar
  timestamps + randomized age) and that is correct. §2.21 read-slices is the
  identical-bytes path (tape→staging); re-stage is the fresh-bytes path
  (source→staging). Never treat them as substitutes.
  **`snapshot_create` now takes `config: &Config`** (replaced its
  `global_excludes` param, #52) and enforces design lines 184/185/203:
  nesting is an ERROR, empty units warn (gated on `file_count`, never
  `total_size`), large files warn. Warnings go through `tracing::warn!` —
  a `println!` on this path corrupts `--json` (the #56 defect).
  **Nesting predicates exclude by unit id, never by path.** A unit's own row
  makes `check_path.starts_with(existing)` trivially true, so a naive
  `check_nesting` call from `snapshot_create` fails EVERY snapshot. Two units
  can legitimately share a `current_path` after a bad `unit discover`, so
  path-comparison exclusion would hide a real conflict.
  `check_nesting{,_conflict}` now delegate to their `_excluding` forms.
  **`stage_slices.staging_path` rows are the ONLY handle on staged `.age`
  files** — `clean_staging` finds them exclusively by joining that table.
  Any code path that deletes those rows must unlink the files first, or the
  ciphertext is stranded forever, invisible to every cleanup path. #54 and
  #55 were the same defect at two entry points; assume more exist and check
  before deleting `stage_slices` anywhere. Order: collect paths, commit the
  DB change, THEN unlink — unlinking first strands a live snapshot pointing
  at nothing, which is worse than an orphaned file.
  **Verify the negative control mutated what you think it did.** Chasing
  #55, two attempts silently hit the wrong code (`snapshot_purge`'s
  transaction instead of `snapshot_delete`'s; then leaving `let tx = ...`
  alive so `conn.execute` still joined the open transaction). Both times the
  test "passed" and looked like weak coverage — the control was wrong, not
  the test. Print/grep the mutated region before believing a passing NC.
  **Staging-file prefixes must be dot-terminated (from #54).** dar names
  slices `{base}.{N}.dar` and `archive_base` is `{uuid12}_v{version}`, so a
  bare-base prefix makes `_v1` match `_v10.1.dar` and one stage's cleanup
  eats another's live plaintext. Matching rules, both load-bearing: plaintext
  `.dar`/`.sha512` by dot-terminated filesystem prefix (dar writes all slices
  up front, so most orphans have NO db rows); `.age` strictly by
  `stage_slices.stage_set_id` (`archive_base` is per-*snapshot*, so a prefix
  scan crosses stage sets).
  **Never wire cleanup to `stage_sets.status='failed'`** — `db/mod.rs`'s
  startup sweep marks every `'staging'` row failed and cannot see that
  another process is mid-stage, so cleanup keyed on that status deletes live
  files. Inert only because nothing targets `'failed'` today. Tracked in #98.
  **#53 has a hidden prerequisite:** `archive_base` is per-snapshot, so
  allowing a second stage set per snapshot makes two stage sets write
  identically-named `.age` files. Make `archive_base` per-stage-set as part
  of #53, or it silently corrupts.
  **Long-running work must not sit in one transaction.** `unchecked_transaction`
  is DEFERRED — it takes SQLite's single write lock at the first write. #54
  transactions only `stage_create`'s finalization block, not the dar run:
  a whole-function transaction would hold the lock for hours AND roll back
  the `stage_sets` row a crash needs to leave behind as its signal.
  **`audit` now implements all six §2.20 checks** (#56). Its dirty check
  reuses `report.rs::dirty_rows` (now `pub(crate)`) — one scan, one place.
  Note `audit` with no `--unit` now walks the filesystem per active unit;
  `tests/performance.rs::perf_many_units_audit` replicates the *queries*, not
  `run`, so it will not track that cost.
  **Watch refactors that move a `println!` across a `json_output` branch.**
  #56's `collect_findings` extraction hoisted the summary line out of the
  non-JSON arm, so `audit --json` emitted JSON plus a human trailer. Every
  test asserted on findings or exit codes, so nothing caught it. The fix
  shape is reusable: make rendering a pure `render() -> String` and assert
  the WHOLE output parses. Any command with a `--json` mode is exposed to
  this; there is no test that pins the others.
  **H9 (whole-object buffering) is fully closed with #87.** Envelopes now
  stream `File -> util::HashingWriter -> age StreamWriter -> tar::Builder`;
  the HashingWriter must stay on the *ciphertext* side or the front index
  records a plaintext hash. Two envelope traps are now pinned by tests, but
  keep them in mind for any future envelope work: (a) `OperatorEnvelopeBackup`
  is an `fs::copy` of the primary, never a second encrypt — age is randomized
  per call and the tar layer stamps `set_mtime(now)`, so re-encrypting yields
  an unrelated ciphertext that defeats the redundant copy; (b) envelope tars
  keep the hand-rolled `Header::new_gnu()` shape — never `append_file` /
  `append_path_with_name`, whose pax/ustar extension records pass every Rust
  test and break only the bash-`tar` heir legs.
  **`#[cfg(test)]` is not a usable negative control in this crate.** It does
  not propagate to integration-test binaries, which link the library
  normally; gating a `pub fn` they use breaks the build. #87 tried this and
  had to back it out.
  **Status-predicate discipline (from #96):** every `volumes.status` read
  filter now routes through `policy::coverage` — `eligible` ("is a finished
  copy", `sealed`), `in_service` ("holds bytes we account for", + `active`/
  legacy `full`), `in_service_or_provisioned` (+ `initialized`). Never inline
  a status list again; five inlined copies are how #96 happened.
  **Dotfile policy contract (from #92, landed 2026-07-30).** Dotfile
  `[policy]` fields are `Option`; `write_dotfile` omits the whole `[policy]`
  table when unset; absent = defer upward. `policy::resolve` was NOT changed —
  its layer 1 reads raw TOML, so absent keys always fell through correctly;
  the bug was purely in the writer. Never reintroduce a serde `default` on a
  policy field: a filled default is indistinguishable from an operator choice
  and silently outranks the archive set. `config check` flags pre-existing
  shadowing dotfiles via `policy::shadowing::scan` — it advises, never
  rewrites operator-owned files, never changes the exit code.
  **Lesson from #92 (worth generalising): a field nothing could reach hides
  the bugs behind it.** Making archive-set `compression` reachable
  immediately exposed that `dar/create.rs` had *never* worked for any
  non-`none` value — it passed `-z` and the algorithm as two argv tokens, but
  dar's `-z` takes an *optional* argument, so getopt only binds a glued
  `-zgzip`. Both defects were invisible for the same reason. When unblocking a
  dead config path, budget for the code downstream of it being untested too.
  Also: the worker weakened the acceptance test (archive_set `"none"`) to
  route around that dar defect — but `"none"` was exactly the old hardcoded
  dotfile value, so it passed for the wrong reason. **Check that a
  regression test still fails against the pre-fix code**, not just that it
  passes after.
  **Cross-issue sequencing (recorded on the issues too):** #50/#51 must also
  patch the generated RESTORE.sh in `layout.rs` (`-O` appears there too) or
  the heir path keeps the fixed-away behavior; #50's remedies are impossible
  as written (`dar --acl` does not exist, `--hash sha256` is invalid) —
  remove, don't implement. (#45-before-#44 is discharged: #45 is closed.)
  *Landed and closed:* #27, #35/#84/#85/#86 (H9 streaming class), #32,
  #34 (slice numbering), #33 (symlinks), #36 (dirty detection), #45, #89,
  #48, #47, #49, #38, and #25 (CLI resume — rehydrate-don't-regenerate;
  see the new cross-process bullet in `layout-session.md`).
  **Lesson from #25 (2026-07-30):** an issue can be *implemented but never
  closed* — #27 was fully landed on master while its issue sat open, and the
  Policy block said "closed" while `gh` said otherwise. Survey by grepping
  the code for the symbol, not by trusting either. `EXPECTED_FAIL=()` is now
  empty, so the mhvtl gate has **zero slack**: any failure is a hard stop.
- **Issues were re-triaged 2026-07-29 against shipped code** — verdicts and
  rescopes are in each issue's comments and supersede the original text.
  Four were partly/wholly stale, four over-severed, three escalated, one
  (#64) a RESPEC whose prescribed fix would make the docs *less* accurate.
  Read the comments before implementing. Where an issue still contradicts the
  shipped design, the design wins and the issue is wrong.
- **Normative set (authority order):** `docs/design/volume-format-v2.md`
  (on-tape bytes) → `docs/design/layout-session.md` (session state machine) →
  `docs/design/v2-open-questions.md` (resolved decisions) →
  `docs/design-errata.md` (superseded v4.0 sections). ADRs
  (`docs/adr/0001`–`0007`) govern all of them. `CONTEXT.md` is the vocabulary —
  note **Collection** (source roots) vs **Tape Library** (the changer): never
  write a bare "library".
- **The three sacred invariants** (playbook preamble — a violation is
  stop-the-line): the seal marker is written only inside the session
  lifecycle; `Layout::validate` checks staged slices (full hash opt-in via
  `--prewrite-hash` since ADR-0012 2026-09-30, by the CTO's ruling); no plaintext file
  carries tenant/unit names, filenames, `sha256_plain`, or key fingerprints.
- **Integration authority: PM review + cherry-pick onto master, then push.**
  Chosen deliberately over merge-on-green: during the v2 regear, CI-green code
  still carried a hollow-map gap, a ~1-in-900 seal-timestamp flake, and a
  resume path that would rewrite a SEALED tape — all three passed
  fmt/clippy/test and were caught only by reading a flagged residual and
  deciding it was unacceptable. So: no PRs, no merge-on-green. Push master
  after each land so CI runs as an independent man-page/build check (it cannot
  run the mhvtl gate — that stays with you). Gate after EVERY integration:
  `cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings &&
  cargo test`. Never pipe clippy through `tail` (warnings print above
  "Finished").
- **Verify, don't trust.** Re-run the gate yourself; read the diff for scope;
  check wall-clock, not just pass counts. Sub-agent reports are leads, not
  evidence. Treat a flagged residual as a decision you must make, not an FYI
  to file.
- **After pushing, actually READ the CI result** (`gh run list` / `gh run
  watch --exit-status`). On 2026-07-31 CI was found red going back past #56
  — 12 tests, every commit — because the ungated suite shells out to `dar`
  and the workflow never installed it, while the workflow's own comment
  claimed "the ungated suite is hermetic: no external binaries". Fixed in
  `8485f73`. Five pushes in one session treated CI as an independent check
  while it was providing no signal at all. A job that is red on every
  commit is not a check; confirm green, don't assume it.
- **Issue key/file lists go stale — re-audit before implementing.** #62
  named 8 "parsed-but-ignored" config keys; 5 were wrong (already wired by
  #52/#59, or never existed). Verify each claim against shipped code and
  report the corrected table, exactly as with #50/#51's dar flags.
- **"Wire-or-delete" on operator-facing surface now resolves to SURFACE**
  (CTO precedent, #50/#92, in `docs/design-errata.md`): keep the knob and
  report the no-op via `config check`. `policy::subsumed`, `policy::
  decorative` and `policy::depth_check` are the established shape — a
  `scan()` plus a pure `describe()`, advisory, never touching the exit code.
  Never delete a key whose consumer is merely *deferred* (`block_size` is
  owned by #20 / the open 512K-vs-1M hardware question).
- **Restore-path gate:** any diff touching `src/volume/`, `src/tape/`,
  `src/staging/`, `src/crypto/`, or generated RESTORE.sh/RECOVERY.md content
  MUST pass `TAPECTL_MHVTL=1 ./scripts/mhvtl-verify-gate.sh` before the branch
  is offered to the CTO. Tests/docs-only diffs skip it. If a fix resolves a
  manifest entry, shrink `EXPECTED_FAIL` in the same commit — the gate fails
  on unexpected passes. **Note:** the e2e suite is expected RED between
  playbook T8 and T9 — that is the one sanctioned red window; land them
  consecutively and do not run the gate in between.
- **Single-drive rule:** the gate takes `/run/tapectl/tape.lock` (flock; #603);
  never run two tape-touching processes. Sub-agents never touch `/dev/nst*` —
  the coordinator runs the gate (see `worktree-agent.md`).
- **Docs cite commands; commands drift.** Nothing gates a wrong flag in prose,
  so hand-verify every `tapectl …` line you write against real `--help` output
  — `--help` short-circuits clap, so `<cmd> --bogus --help` still exits 0 and
  proves nothing about the flags. Writing #46's runbook this way caught three
  errors in the first draft. Write docs from `--help` and shipped code, never
  from the ADRs: ADRs describe intent, and open issues (#91, #69, #70) are
  exactly where intent is not yet reality. `docs/operator-guide.md` now names
  those gaps explicitly, so closing one of those issues means editing the guide
  in the same commit.
- **Man pages:** any clap change regenerates `docs/man` in the same commit
  (`cargo run --example gen_man`). **Regenerate again AFTER a rebase, before
  integrating** — a branch's generated artifacts are stale by definition once
  it moves onto a newer base. #147 changed the GLOBAL `--yes` help, so all 123
  pages moved; but it had regenerated before being rebased onto a master that
  had since gained `cartridge edit` (#167) and `cartridge unretire` (#163), and
  those two pages kept the old wording. The local gate does not check man-page
  drift — CI's "Man pages in sync" job is the only thing that does, which is
  why the Policy says to READ the CI result rather than assume it.
- **Model tactics:** you keep judgment (task selection, review, integration,
  anything crypto/tape-semantics/state-machine). Sonnet workers for spec'd
  legwork via the `worktree-agent` template; haiku for fully-specified
  mechanical work. **Create each worktree yourself** from the feature branch —
  never `isolation: "worktree"` (it forks from stale master; see
  `worktree-agent.md`).

## Iteration — one task, run to done

1. **Survey.** Feature branch, clean tree. A dirty tree is a STOP: say what is
   dirty and commit it or `git checkout -- .` it deliberately — **never `git
   stash`** (`refs/stash` is shared across every worktree; banned 2026-09-11).
   Confirm the branch gate is green BEFORE dispatching — never build on a red
   base. Pick the next queue item whose stated dependencies have landed.
2. **Viability gate.** Read the task entry fully plus the design sections it
   cites. Confirm it is decidable without the CTO. A design fork with one
   clearly-defensible option is viable — take it and record the reasoning in
   the commit. A genuine judgment call, a normative-doc conflict, or anything
   that changes bytes-on-tape or a ratified decision is NOT — queue it (step 5).
3. **Dispatch.** Create the worktree, verify its base, build the sub-agent
   prompt from `worktree-agent.md` (mandatory reading, scope fence, traps,
   stop-and-ask). Correctness-critical tasks (byte formats, state machines,
   integrity checks) require the test FIRST, confirmed failing.
4. **Review and integrate.** Verify-don't-trust (Policy). Work every flagged
   residual to a decision: fix it, or record why it ships as-is. Cherry-pick,
   re-run the gate, then `git worktree remove`. Record what landed and what
   surprised you in the project memory checkpoint.
5. **Escalate instead** when blocked: write the question down with the
   options and your recommendation, and **keep working** — take the next
   viable task. Do not stall the loop on a pending decision.

## Talking to the CTO — batch, don't interrupt

Accumulate decisions in a queue. Surface them with `AskUserQuestion` when
either: **two or more** are pending, or **every** remaining task is blocked on
one. Present each as: the question, 2–4 concrete options, your recommendation
first with its reasoning, and what it costs to defer. One question per genuine
decision — never ask about mechanics you can settle from the docs, and never
ask the same thing twice (ratified decisions live in
`v2-open-questions.md` §§1, 7).

If a decision arrives, fold it into the design docs FIRST (so it cannot be
re-litigated), then implement.

## Stopping the loop

Stop (end the /loop, not just the iteration) when: the current queue (the
Policy block names it — since 2026-09-14 the GitHub label `review-2026-09-13`)
is empty with nothing parked AND the gate's EXPECTED_FAIL manifest is empty
AND the post-queue re-review the Policy block requires has been run and its
findings worked; or every remaining task is blocked on a CTO decision and the
batch has been surfaced; or two consecutive iterations ended in escalation
with nothing landed. **Stop before any first production write** — that, the
real-drive rehearsal on home2, and #69's physical Heir Kit step are CTO
calls, not autopilot's.

Before stopping: post a summary (landed with SHAs, decisions pending with
their options, residuals accepted and why), update the memory checkpoint, send
a push notification.

## Hard guardrails

Never weaken a gate to make progress — not the EXPECTED_FAIL manifest, not a
test, not clippy. A green achieved by lowering the bar is a regression. Never
edit `tapectl-design-v4_0.md`, `docs/adr/`, `CONTEXT.md`, or the normative
design notes to make an implementation fit — if the code cannot satisfy the
spec, the spec wins and the mismatch is a CTO escalation (the one exception:
the spec is *demonstrably* wrong, in which case fix the doc FIRST, in its own
commit, with the evidence in the message). Never run the tapectl binary
against the real `~/.tapectl` — temp homes only. (R&D mode has exited: pushing
master after a verified land, and filing issues for real findings, are now
expected — see the Integration authority and Mode lines above. This sentence
previously forbade both and contradicted them.)
