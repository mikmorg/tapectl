# 04. Tests, docs, release mechanics and rulings that depend on `first-run.sh`, `install-systemd.sh`, the profile, `tapectl-op` and the home pointer

Research for tapectl 2.6.0 (packaging and a system-mode `tapectl setup`). Read-only; nothing in the
repository was changed, no cargo, no test, no tapectl binary, no tape device, no ssh.

- **Tree read:** `/home/mikmorg/git/tapectl/.claude/worktrees/r65` at `e8a6d140`
  (`git describe`: `v2.5.0-2-ge8a6d140`). Every path below is relative to that directory.
- **ADR12** means `docs/adr/0012-copies-are-identical-content-cartridges-are-known-by-serial.md`
  (6,128 lines; its last item is 371, of 2026-12-25).
- A statement I inferred, and did not read, is marked **(inferred)**.

Contents: A tests and harnesses · B CI and release · C docs · D rulings · E the plan's format ·
F the "must not be lost" checklist · G what I could not determine.

---

## A. Tests and harnesses

### A.0 The totals, and how root, sudo and systemd are faked

- **192 test functions in 19 files** under `tests/` run or read the things 2.6.0 replaces
  (`first_run_*` alone: 100 in 9 files). All 192 are **ungated**: no `#[ignore]` in any of
  them, so they run in plain `cargo test` and in CI's `check` job, which runs
  `cargo test --locked --no-fail-fast` (`.github/workflows/ci.yml:90`).
- **Three shell harnesses** prove the installer on a tape; they run **only on mhvtl, by hand
  or in the release chain, never in CI** (`ci.yml:1-7`): `scripts/first-run-reentry-mhvtl.sh`
  (35 checks), `scripts/upgrade-mhvtl.sh` (30 checks) and `scripts/check-tapectl-op.sh`
  (run by the first of them). The gate (`mhvtl-verify-gate.sh`) and the lifecycle suite have
  **no** installer or wrapper leg of their own (A.4).
- **How the ungated tests fake the host.** There is no root, no account and no systemd in any
  of them. The means are, in order of use:
  1. **`--no-service-user`**, which turns off first-run.sh's one privilege seam `as_svc`
     (`scripts/first-run.sh:44-48`, `:421-424`), with `HOME`, `USER` and `XDG_STATE_HOME`
     pointed into a temp dir (`tests/first_run_profile.rs:56-70`; `tests/first_run_pq.rs:90-107`).
  2. **Stub executables first on `PATH`**, written by `tests/common/stub.rs:15-29` (a child
     `sh` writes the file, to avoid ETXTBSY). The `sudo` stub **only records its arguments
     and exits 0** (`tests/first_run_pq.rs:36`), or records and exits 97 where the installer
     must not reach root (`tests/install_completions.rs:21-25`). `systemctl` is a stub that
     says `inactive` (`tests/first_run_pq.rs:40`); `curl`, `pgrep`, `mt`, `sg_*`, `lsscsi`,
     `setfacl` are stubs too (`tests/first_run_pq.rs:35-50`). `tapectl` itself is a stub in
     the step-13 and upgrade runs (`tests/first_run_volume_state.rs:459-470`;
     `tests/first_run_upgrade_records.rs:226-229`).
  3. **Environment seams the scripts and the binary read.** In the scripts:
     `TAPECTL_INSTALL_BIN` (where the binary is "installed", default `/usr/local/bin/tapectl`,
     `scripts/first-run.sh:404-408`), `TAPECTL_UNIT_DIR` (default `/etc/systemd/system`,
     `scripts/install-systemd.sh:107-109`), `TAPECTL_HOME_POINTER` (default `/etc/tapectl/home`,
     `scripts/first-run.sh:430-437`), `TAPECTL_COMPLETION_DIR`, `TAPECTL_MAN_DIR`
     (`scripts/install-systemd.sh:75-79`), `TAPECTL_TMPFILES_DIR`, `TAPECTL_TAPE_LOCK`,
     `TAPECTL_LOCAL_PROFILE`, `TAPECTL_UPGRADE_BACKUP_MAX_AGE`,
     `TAPECTL_UPGRADE_BACKUP_UNIT_FOR_HOME` (named in `scripts/upgrade-mhvtl.sh:27-30`, `:43-44`).
     In the binary: `TAPECTL_HOME_POINTER` (`src/startup.rs:232`), `TAPECTL_SETUP_UNIT_DIR`,
     `TAPECTL_TEST_SETUP_GROUPS`, `TAPECTL_TEST_SETUP_BY_ID_DIR` (`tests/setup.rs:1-6`, `:66-68`).
  4. **`install-systemd.sh --render-dir` and `--dry-run`**, which render the units and the
     wrapper and install nothing (`tests/scheduled_backup.rs:1-4`; `tests/install_completions.rs:1-6`).
  5. **The Python helper `tests/common/first_run_tty.py`** (49 lines): it forks the command
     on a **pty** of its own (`:22-27`, 2000 columns, `TERM=dumb`), reads the output, and
     types an answer whenever the text since the last answer matches a rule from a JSON list
     of `[regex, [answers…]]` (`:1-9`, `:41-47`); exit 124 after 120 s of silence (`:30-32`).
     It is how a test answers first-run.sh's `/dev/tty` prompts ("type WORD to proceed",
     `[y/N]`): `tests/first_run_pq.rs:74-88`.
  6. **Source-text pins**: several tests never run the script and assert on its text between
     two `hdr N` / `uhdr N` markers (`tests/first_run_upgrade_records.rs:18-27`, `:161-170`;
     `tests/first_run_refusal_phrases.rs:8-9`; `tests/script_tape_lock.rs:360-385`).
- **The whole suite runs with the system pointer switched off**: `.cargo/config.toml` sets
  `TAPECTL_HOME_POINTER=/nonexistent/tapectl-home-pointer` for everything cargo runs, because a
  host that has `/etc/tapectl/home` would otherwise send a test's `HOME=<tmp>` to the service
  home (`.cargo/config.toml:1-8`); `tests/home_pointer.rs:507` pins that it is in force.
- **One test needs real root and skips without it**:
  `as_root_beside_a_pointer_only_a_named_home_runs` (`tests/home_pointer.rs:197-204`); CI and
  the dev VM run unprivileged, so in practice only the unit test
  `root_is_refused_beside_a_pointer_unless_the_home_is_named` in `src/startup.rs` holds item 213.

### A.1 The `first_run_*` suites (100 tests; all in `cargo test` and CI)

| File | Tests | What it proves | How |
|---|---|---|---|
| `tests/first_run_profile.rs` (2,109 lines) | 32 | The host remembers its profile (item 187); a profile may set only the documented variables; steps are 0 to 14; step 12 stops and restarts the poll timer (item 190) and refuses a cartridge the catalog knows (item 192); `TAPECTL_HOME_DIR` (item 197); step 5, 7, 8, 10, 11, 14 details. Header `:1-15`. | The real script, `--no-service-user`, temp `HOME`/`XDG_STATE_HOME`; most runs stop at `--to 0`; step-12 runs stub `sudo`, `systemctl`, `age`, `sg_read_attr` (`:8-15`) |
| `tests/first_run_adopt.rs` (440) | 7 | `ADOPT_KEYS_FROM` adopts the operator's key (step 7) and each tenant's (step 11); `--auto` mints an escrow identity only with `--mint-escrow` (item 188); `--auto` never regenerates an unloadable config (item 189). Header `:1-10`. | The real script and the real binary, `--from 7 --to 7` and `--from 11 --to 11`, a throwaway home, no tape |
| `tests/first_run_pq.rs` (675) | 9 | `--upgrade` from 2.0/2.1 refuses by name before anything changes (item 337); step 2 requires age ≥ 1.3 and installs the pinned release when older (item 336); step 7 waits for the word `written` and asks again after an interrupted run. Header `:1-11`. | Stubs on `PATH`; the installed binary is a stub through `TAPECTL_INSTALL_BIN` (`:113-131`); prompts through `first_run_tty.py` (`:74-88`) |
| `tests/first_run_volume_state.rs` (1,245) | 20 | Step 13 can be re-entered after an interrupted write (issue #414): `scripts/lib/volume-state.sh` classifies `volume info --json`; resume, the sealed path, `--full-confirm` as the first verify (item 218); a sealed label is never offered; this catalog's own sealed volume is ejected, never erased. Also pins two sentences of `docs/install.md` §5 (`:400-411`). Header `:1-10`. | Sources the bash library; the real binary for the fresh JSON; step 13 run for real (`--from 13 --to 13 --auto`) over a stub `tapectl` and stub `sudo`, `/dev/null` as the drive, `TAPECTL_TAPE_LOCK` in the rig (`:454-470`) |
| `tests/first_run_refusal_phrases.rs` (445) | 9 | Step 13 routes `volume init`'s refusals **by phrase**; the phrases exist in `src/volume/write.rs`; only the sealed and other-layout refusals go to `cartridge erase` (item 341 OPS-1); step 14's "what next" texts. Header `:1-9`. | Source text of the script and of `src/volume/write.rs` |
| `tests/first_run_step2_tools.rs` (139) | 3 | Every tool `tests/test_dependencies.rs` names is checked by step 2 and installed by its apt line, and `home2-prep.sh` installs its package (item 341 OPS-3); `home2-prep.sh` and the profile name no release. Reads `docs/handoff.md` (`:117`). Header `:1-9`. | Source text |
| `tests/first_run_upgrade_records.rs` (520) | 11 | #543's low findings in `--upgrade`: steps 4 and 5 refuse without the records of steps 2 and 3; a reused backup states its age; step 11 says what the backup service did; step 7 leaves the host's pointer alone under `--home`; the rollback names the old wrappers; `docs/install.md` agrees with `tapectl-op` on `volume init`; step 6 fails when step 14 installed nothing (item 359); kit tidy; step 9 refuses a kit directory it must not chown; the preflight refuses an interrupted write session. Header `:1-6`. | Mostly source text; two real runs over stubs, the second from a scratch checkout at an annotated tag (`:395-402`) |
| `tests/first_run_drive_generation.rs` (100) | 4 | `scripts/lib/drive-generation.sh` derives the drive's generation from its INQUIRY product id (issue #178). Header `:1-7`. | Sources the bash library |
| `tests/first_run_reentry_scenario.rs` (85) | 5 | `first-run-reentry-mhvtl.sh` parses, and refuses with exit 2 without the opt-in, without a drive, or with a drive no mhvtl link names. Header `:1-6`. | `bash -n` and precondition runs; no device |

Test names, with the line of each `fn`:

- `first_run_profile.rs`: `a_recorded_profile_is_required_by_name_until_none_is_said`:97,
  `a_profile_variable_outside_the_documented_set_is_refused_by_name`:187,
  `both_checked_in_profiles_pass_the_allowlist`:220, `the_steps_are_numbered_0_to_14`:257,
  `step_7_names_the_staging_parent_the_account_cannot_traverse`:316,
  `step_8_sets_post_warning_bytes_from_the_profile_and_never_replaces_it`:442,
  `step_8_without_post_warning_bytes_says_once_what_is_lost`:514,
  `step_12_stops_an_active_poll_timer_and_starts_it_again_at_its_end`:662,
  `step_12_starts_the_poll_timer_again_when_it_dies`:686,
  `step_12_waits_for_a_running_poll_and_leaves_an_inactive_timer_alone`:703,
  `step_12_refuses_a_drive_that_is_not_ready_before_asking_for_the_serial`:734,
  `step_12_reads_the_chip_again_on_a_unit_attention_and_says_what_else_failed`:777,
  `step_12_refuses_a_cartridge_its_catalog_knows`:898, `step_12_refuses_when_the_catalog_cannot_say`:931,
  `tapectl_home_dir_is_the_home_every_command_opens`:974,
  `step_10_arms_the_profiles_two_places_as_setup_does`:1028,
  `a_relative_tapectl_home_dir_is_refused`:1115,
  `a_value_the_installer_refuses_is_refused_before_step_1`:1137,
  `a_home_rehearsal_checks_the_profiles_tapectl_home_dir`:1224,
  `an_upgrade_is_refused_before_its_step_1`:1263,
  `step_14_installs_for_tapectl_home_dir_and_only_plans_for_a_home`:1284,
  `step_7_never_makes_a_staging_directory_under_a_missing_parent`:1365,
  `step_7_writes_staging_and_tar_through_config_set`:1439,
  `step_8_reads_the_drives_post_warning_bytes_with_config_get`:1498,
  `step_11_adds_collections_with_collection_add_and_a_sync_warning_is_a_note`:1543,
  `step_11_a_failing_unit_discover_prints_its_note_on_a_from_11_run`:1632,
  `step_7_sets_the_profiles_ops_group_over_another_groups_ops_table`:1776,
  `step_11_adopts_a_registered_directory_on_a_config_with_no_watch_roots_line`:1834,
  `step_14s_next_step_keeps_profile_none`:1915,
  `step_5_refuses_an_existing_accounts_missing_home`:2008,
  `step_5_makes_the_tapectl_home_only_under_an_existing_parent`:2029,
  `step_5_still_makes_a_new_accounts_home`:2075.
- `first_run_adopt.rs`: `first_run_adopts_the_operator_and_the_profile_tenants_dry_run_then_real`:159,
  `a_missing_adopt_file_stops_the_step_before_anything_is_created`:220,
  `without_adopt_keys_from_first_run_mints_as_before`:252,
  `escrow_public_key_in_a_profile_is_adopted_at_init`:283,
  `auto_mints_an_escrow_identity_only_with_mint_escrow`:325,
  `auto_never_regenerates_an_unloadable_config`:372,
  `redacted_blanks_post_quantum_and_x25519_secrets_and_keeps_the_hints`:416.
- `first_run_pq.rs`: `upgrade_from_2_0_or_2_1_is_refused_by_name_before_anything_changes`:166,
  `upgrade_from_2_2_or_1_x_passes_the_item_337_refusal`:205,
  `step_2_installs_the_pinned_age_when_the_one_found_is_older_than_1_3`:233,
  `step_2_takes_an_age_of_1_3_or_newer_and_names_it`:269,
  `step_7_asks_for_written_again_after_an_interrupted_run`:298,
  `a_run_that_skips_step_7_asks_for_written_first`:358,
  `step_7_forgets_the_escrow_question_of_an_init_that_made_nothing`:454,
  `step_7_refuses_an_x25519_escrow_public_key_before_the_paper`:522,
  `step_7_stops_after_the_escrow_secret_until_it_is_on_paper`:596.
- `first_run_volume_state.rs`: `an_unwritten_volume_goes_to_the_write`:88,
  `an_interrupted_session_goes_to_volume_resume`:93, `a_live_or_merely_planned_session_is_not_resumed`:114,
  `a_sealed_volume_goes_to_the_post_write_block`:128, `everything_else_stops`:136,
  `the_real_volume_info_json_of_an_unwritten_volume_reads_fresh`:162,
  `the_real_volume_info_json_of_a_written_volume_classifies`:240,
  `an_aborted_session_with_its_seal_recorded_is_sent_to_verify_then_resume`:299,
  `a_wrong_cartridge_at_the_post_write_verify_is_named_not_blamed_on_the_drive`:326,
  `a_planned_session_is_cleared_and_written_again_under_the_same_label`:361,
  `step_13_resumes_and_finishes_instead_of_dying`:418,
  `step_13_writes_once_and_its_full_confirm_is_the_verify`:663,
  `step_13_reads_how_the_write_ended_from_its_exit_status`:705,
  `a_medium_proved_bad_names_the_rerun_with_a_new_label_and_this_runs_place`:770,
  `step_13_resumes_with_a_full_confirm_and_reads_its_exit_status`:829,
  `a_sealed_reentry_with_a_full_readback_recorded_reads_nothing`:885,
  `step_13_never_offers_a_sealed_volumes_label`:945,
  `a_heir_kit_that_fails_stops_step_13_and_its_command_finishes_it`:1080,
  `a_sealed_reentry_without_a_full_readback_recorded_runs_the_verify`:1138,
  `this_catalogs_own_sealed_volume_is_ejected_never_erased`:1198.
- `first_run_refusal_phrases.rs`: `every_phrase_step_13_routes_on_is_in_a_volume_init_refusal`:85,
  `only_the_sealed_and_other_layout_refusals_route_to_cartridge_erase`:116,
  `step_13_offers_cartridge_erase_for_a_volume_of_another_layout`:146,
  `no_force_phrase_appears_in_a_refusal_force_cannot_override`:169,
  `step_13_routes_this_catalogs_own_sealed_volume_to_eject_on_the_refusals_words`:202,
  `step_14_names_no_step_13_run_when_no_tape_is_owed`:270,
  `step_14_says_no_tape_is_owed_only_when_no_unit_is_below_its_floor`:317,
  `step_14_names_the_write_by_hand_first_while_a_copy_is_owed`:381,
  `step_13_subset_advice_names_the_write_by_hand`:415.
- `first_run_step2_tools.rs`: `step_2_checks_and_installs_every_layout_3_tool`:47,
  `home2_prep_installs_every_layout_3_package`:92, `home2_prep_and_its_profile_name_no_release`:116.
- `first_run_upgrade_records.rs`: `steps_4_and_5_refuse_without_the_records_of_steps_2_and_3`:29,
  `a_reused_step_2_backup_states_its_age_and_is_not_reused_past_a_bound`:51,
  `step_11_says_what_the_backup_service_did`:67,
  `step_7_leaves_the_host_home_pointer_alone_under_home`:82,
  `the_rollback_puts_the_old_releases_wrappers_back_too`:130,
  `install_md_agrees_with_tapectl_op_on_volume_init`:144,
  `upgrade_step_6_fails_when_step_14_installed_nothing`:174,
  `upgrade_step_9_regenerates_a_kit_without_the_installed_binary`:196,
  `upgrade_tidy_takes_a_cover_txt_folder_for_a_kit_only_with_the_catalog`:212,
  `step_9_refuses_a_kit_directory_it_must_not_chown`:320,
  `upgrade_preflight_refuses_an_interrupted_write_session`:402.
- `first_run_drive_generation.rs`: `recognised_drive_models_yield_their_own_generation`:34,
  `every_recognised_answer_round_trips_generation_parse`:54,
  `an_unrecognised_model_yields_nothing_and_fails`:74, `type_m_is_never_a_drive_generation`:88.
- `first_run_reentry_scenario.rs`: `the_scenario_parses`:30,
  `without_the_mhvtl_opt_in_it_refuses`:40, `with_no_drive_named_it_refuses`:51,
  `a_drive_that_is_not_mhvtl_is_refused_before_anything_opens_it`:66,
  `only_kill_and_int_are_signals_it_sends`:77.

### A.2 The pointer, `tapectl setup`, the units, the wrapper, the scripts' shared rules (92 tests; all in `cargo test` and CI)

| File | Tests | What it proves | How |
|---|---|---|---|
| `tests/home_pointer.rs` (645) | 12 | The pointer `/etc/tapectl/home` through the real binary (#437): a plain command reaches the home it names; an own `~/.tapectl` and `--home` outrank it; a wrong pointer is a named error, not a fresh home; as root beside a pointer only a named home runs (item 213); `status` and `config check` name the home and why; "not initialized" offers `init` only without a pointer; `init` ends with the next steps. Header `:1-11`. | Each child names its own pointer file through `TAPECTL_HOME_POINTER`; never touches `/etc`; the root test skips unless euid 0 (`:197-204`) |
| `tests/setup.rs` (1,330) | 32 | Today's `tapectl setup` (items 227, 229, 231): `--yes` with the needed flags finishes a working home; a second run is a no-op; `--dry-run` writes nothing; no terminal and no `--yes` refuses; `--yes` without `--mint-escrow` mints nothing (item 320); adopted escrow keys; a config it finds is kept; `copies_at` for its two places; a failed `collection sync` fails setup; **setup refuses a home chosen by the pointer** (`:905`); user timers, and a re-run replaces only the timer and service it wrote (items 349 Q41, 350 Q46, 365 Q14); a tar below the floor stops setup before it makes a home (item 274). One test reads first-run.sh's text (`:1169`). Header `:1-6`. | The real binary, `--home` in a temp dir, `TAPECTL_SETUP_UNIT_DIR` for the user unit directory, group membership and the drive listing through two `TAPECTL_TEST_SETUP_*` variables (`:55-72`); a stand-in tar for the floor tests |
| `tests/install_completions.rs` (176) | 2 | `install-systemd.sh` installs bash completion for `tapectl` and `tapectl-op` (one function bound to both) and the man pages (item 211). Header `:1-6`. | `--render-dir` / `--dry-run`, `sudo` stub that records and exits 97, `TAPECTL_UNIT_DIR`, `TAPECTL_HOME_POINTER`, `TAPECTL_COMPLETION_DIR`, `TAPECTL_MAN_DIR` (`:21-49`) |
| `tests/ops_group.rs` (142) | 1 | `[ops] group`, set by the very `config set ops.group` step 7 runs, opens `status` and the logs to another account and nothing else (#393). Header `:1-12`. | The real binary on a fresh `init`; the group is the test process's own primary group; "a second uid reading through the group" is not provable ungated (`:9-12`) |
| `tests/scheduled_audit.rs` (172) | 4 | `contrib/systemd/tapectl-scheduled-audit.sh` reads `audit`'s exit code; only 2 is VIOLATIONS; any other code is "no verdict" (#408); the warnings check stays red until the audit is clean (item 371 Q6). Header `:1-10`. | The real wrapper, `TAPECTL_BIN` → a stub, a `curl` stub that records pings |
| `tests/scheduled_backup.rs` (876) | 19 | The backup wrapper's retention, a failed fsck prunes nothing, a missing backup directory is refused not made, exit 75 on a busy catalog; and the installer's render: units take 75 as success; `&`, `'`, `"`, `%`, a relative path, a path inside the home, the `TAPE_IONICE` shapes are refused by reason (items 360 Q98, 361 Q105, 363); a re-run without `--backup-dir` refuses to move the installed one (#502); an existing backup directory that is not the service user's 0700 is refused; a reinstall names the `Environment=` lines it drops (item 191); a `~/.tapectl` beside the tapectl home is refused (item 197). Header `:1-4`. | Wrapper over a `tapectl` stub (`:20-36`); installer in `--render-dir` mode. The first five tests (`:99-240`) are the wrapper's, the other fourteen the installer's **(inferred from the names and the header)** |
| `tests/scheduled_drive_poll.rs` (206) | 5 | The poll wrapper's exit codes (0 ok, 1 `/fail`, 75 no ping); the poll's unit may open `/dev/sg*` only **and** the audit's unit still has `PrivateDevices=true`, asserted together (item 29 of 2026-10-07); the installer installs the poll. Header `:1-15`. | Wrapper over stubs; unit files read as text |
| `tests/script_access_checks.rs` (116) | 3 | No script asks the external `/usr/bin/test` as another user through `sudo -u` (uutils ignores groups and ACLs, #617); first-run.sh asks through `svc_test`. Asserts the scan reached `scripts/first-run.sh` (`:88-89`). Header `:1-10`. | Source scan with a positive control |
| `tests/script_tape_lock.rs` (463) | 13 | The tape lock is `/run/tapectl/tape.lock` (#603, item 333): every tape script sources `scripts/lib/tape-lock.sh`; the directory must exist, be the caller's and 0700; first-run.sh's step 6 and `--upgrade`'s step 6 install `/etc/tmpfiles.d/tapectl.conf` before anything takes the lock. `LOCK_SCRIPTS` is a hard-coded list of ten scripts that begins with `first-run.sh` (`:33-44`), and the positive control requires it to equal the scripts that call the library (`:120-137`). Header `:1-13`. | The library run for real against directories of the rig (`TAPECTL_TAPE_LOCK`); `sudo` and `systemd-tmpfiles` stubbed (`:390-400`) |
| `tests/scripts_answer_the_host_question.rs` (120) | 1 | Every scripted `volume write` and `volume resume` passes `--yes` (items 346, 347 Q24). Its positive control **counts** `resumes("scripts/first-run.sh") == 1` and four in the gate (`:99-105`). Header `:1-13`. | Source scan over `scripts/**/*.sh` |

Test names, with the line of each `fn`:

- `home_pointer.rs`: `a_plain_command_reaches_the_home_the_pointer_names`:85,
  `without_a_pointer_file_nothing_changes`:109, `an_own_home_and_the_home_flag_outrank_the_pointer`:120,
  `a_wrong_pointer_is_a_named_error_not_a_fresh_home`:159,
  `as_root_beside_a_pointer_only_a_named_home_runs`:198,
  `status_and_config_check_name_the_home_and_why`:251,
  `status_names_the_home_even_when_the_logs_cannot_be_read`:361,
  `not_initialized_names_the_path_and_offers_init_only_without_a_pointer`:388,
  `a_new_home_has_no_catalogs_directory`:435, `init_ends_with_the_next_steps`:459,
  `the_suite_runs_with_the_system_pointer_switched_off`:507,
  `a_home_that_lost_its_catalog_comes_back_by_the_ways_the_error_names`:524.
- `setup.rs`: `yes_with_the_needed_flags_finishes_a_working_home`:152,
  `a_second_run_is_a_no_op_that_says_done`:360, `a_second_run_says_the_timers_were_never_turned_on`:389,
  `a_dry_run_writes_nothing`:414, `no_terminal_and_no_yes_refuses_with_the_hint`:432,
  `yes_refuses_a_question_without_a_default_and_a_rerun_finishes`:446,
  `yes_without_mint_escrow_refuses_and_mints_nothing`:498, `mint_escrow_and_an_adopted_key_conflict`:529,
  `an_adopted_escrow_key_prints_no_secret`:542,
  `an_escrow_public_key_file_as_age_keygen_writes_it_is_adopted`:559,
  `a_bad_escrow_public_key_is_refused_before_anything_is_made`:579,
  `a_dry_run_shows_the_escrow_key_short_with_its_fingerprint`:611,
  `setup_keeps_a_config_toml_it_finds`:669, `setup_dry_run_says_it_would_keep_a_config_toml_it_finds`:686,
  `setup_dry_run_on_a_kept_config_with_a_collection_does_not_panic`:703,
  `setup_writes_its_two_places_to_copies_at`:724, `one_location_does_not_send_both_copies_to_it`:763,
  `a_collection_sync_that_fails_fails_setup_and_names_the_fix`:780,
  `a_rerun_names_the_steps_it_did_not_do`:839, `a_bad_config_on_a_made_home_is_never_to_be_moved_aside`:863,
  `setup_refuses_a_home_chosen_by_the_pointer`:905, `the_escrow_line_checks_the_paper_copy_on_stdin`:961,
  `a_collection_sync_with_warnings_only_finishes_setup`:981,
  `timers_written_for_another_home_are_not_already_done`:991,
  `setup_again_replaces_a_weekly_backup_timer_with_the_daily_one`:1037,
  `setup_again_replaces_a_backup_service_that_kept_every_copy`:1096,
  `setup_again_replaces_the_weekly_timer_and_the_old_service_together`:1149,
  `first_run_step_12s_eject_hint_names_the_home_through_op_cmd`:1169,
  `a_tar_below_the_floor_stops_setup_before_it_makes_a_home`:1239,
  `the_configs_tar_binary_is_the_one_checked`:1264, `a_config_naming_a_tar_at_the_floor_gets_past_it`:1287,
  `setup_refuses_a_deleted_tenant_for_the_collection`:1306.
- `install_completions.rs`: `the_rendered_completion_completes_tapectl_and_tapectl_op_alike`:91,
  `the_install_plan_puts_completion_and_man_pages_where_the_overrides_say`:122.
- `ops_group.rs`: `an_ops_group_from_first_run_shares_the_logs_and_nothing_else`:49.
- `scheduled_audit.rs`: `the_warnings_check_is_red_until_the_audit_is_clean`:89,
  `the_audits_named_codes_keep_their_meaning`:108, `exit_70_is_the_audit_s_own_error_not_violations`:139,
  `any_other_code_is_no_verdict_never_violations`:156.
- `scheduled_backup.rs`: `a_backwards_clock_never_prunes_the_copy_just_written`:99,
  `retention_keeps_the_newest_including_the_new_copy`:123, `a_failed_fsck_prunes_nothing`:202,
  `a_missing_backup_dir_is_refused_not_made`:226, `a_busy_catalog_exits_75_and_prunes_nothing`:240,
  `the_rendered_units_take_75_as_success_and_let_the_backup_write`:291,
  `a_backup_dir_with_an_ampersand_is_refused`:318, `a_tapectl_home_with_a_single_quote_is_refused`:330,
  `a_path_systemd_would_reread_is_refused_by_name`:401,
  `a_relative_or_inside_the_home_backup_dir_is_refused`:437,
  `the_tape_priority_shapes_are_refused_by_reason`:463, `clean_paths_still_render`:509,
  `a_rerun_without_backup_dir_refuses_to_move_the_installed_one`:601,
  `a_backup_dir_under_a_missing_parent_is_refused`:631,
  `an_existing_backup_dir_not_the_service_users_0700_is_refused`:686,
  `a_named_backup_dir_moves_the_installed_one_and_says_so`:721,
  `the_same_disk_under_two_filesystems_is_warned`:750,
  `a_reinstall_names_the_environment_lines_it_drops`:783,
  `a_dot_tapectl_beside_the_tapectl_home_is_refused`:837.
- `scheduled_drive_poll.rs`: `a_reported_problem_fails_and_a_clean_reading_does_not`:86,
  `a_held_drive_is_skipped_without_a_ping`:109, `any_other_code_is_no_reading_and_fails`:119,
  `the_poll_may_open_sg_nodes_only_and_the_audit_still_none`:150, `the_installer_installs_the_poll`:191.
- `script_access_checks.rs`: `the_matcher_finds_each_shape_it_forbids`:63,
  `no_script_asks_the_external_test_as_another_user`:85,
  `first_run_asks_through_bash_as_the_service_user`:101.
- `script_tape_lock.rs`: `every_tape_script_sources_the_library_and_names_no_tmp_lock`:93,
  `the_default_lock_is_in_run_tapectl_and_the_tmpfiles_line_makes_that_directory`:140,
  `a_0700_directory_the_caller_owns_is_accepted_and_the_lock_is_held`:175,
  `a_missing_directory_is_refused`:192, `a_symlinked_directory_is_refused_and_not_followed`:200,
  `a_file_in_place_of_the_directory_is_refused`:219,
  `a_directory_group_or_others_can_write_is_refused`:230,
  `a_directory_another_account_owns_is_refused`:248, `the_tape_lock_does_not_follow_a_symlink`:263,
  `a_held_lock_is_refused_and_tape_lock_free_says_so`:278,
  `tape_lock_mkdir_makes_only_the_default_directory`:320,
  `first_run_takes_the_lock_through_the_library_and_installs_the_directory_early`:360,
  `install_tape_lock_dir_renders_the_operator_into_the_tmpfiles_file`:393.
- `scripts_answer_the_host_question.rs`:
  `every_scripted_volume_write_and_resume_answers_the_host_question_with_yes`:86.

### A.3 Other tests that name these things in passing (they move a line, not a suite)

- `tests/config_edit.rs:943-947` (1 of 30 tests, `the_existing_key_forms_work_beside_the_new_ones`):
  the `config set` key forms first-run.sh step 8 uses keep working.
- `tests/cli_smoke.rs:3014`, `:3041`: `status --json`'s `note` is the literal
  `the overview needs the service user: tapectl-op status` (the constant is
  `src/cli/status.rs:440`, pinned again at `:1894`).
- `tests/no_drive_answers.rs:395`: "What `setup` and `first-run.sh` write: no `device_sg` line".
- `tests/lto_profile.rs:164-166`: the Python drive-generation reader agrees with the bash
  library first-run.sh uses. (The other 26 "profile" hits in that file are the LTO profiler,
  not the host profile.)
- `tests/heir_restore.rs:7113`, `:13534`: "python3 is needed (first-run.sh needs it too)".
- Unit tests in `src/`: `first_run_pins_the_same_age_release` reads `scripts/first-run.sh` and
  holds `AGE_TAG`, `AGE_URL` and `AGE_SHA256` (`scripts/first-run.sh:1772-1776`) equal to the
  Heir Kit's pin (`src/crypto/heir_age.rs:369-392`); `age_1_2_1_is_refused_naming_its_version_and_path`
  requires setup's text to contain `scripts/first-run.sh step 2` and `/usr/local/bin`
  (`src/setup.rs:2477-2500`); `src/startup.rs:1785-1792` pins the default pointer path, and
  `:1898-1907`, `:1981`, `:2051` pin that refusals name `tapectl-op`.
- Tests that pin docs the installer owns: `docs/install.md` by
  `tests/first_run_volume_state.rs:400-411` and `tests/first_run_upgrade_records.rs:137`, `:150`;
  `docs/handoff.md` by `tests/first_run_step2_tools.rs:117`.
- Generated references follow any clap change: `tests/man_fresh.rs` (1 test, `docs/man/`)
  and `tests/cli_md_fresh.rs` (3 tests, `docs/cli/`) fail while stale; `tests/help_text.rs`
  (12), `tests/runtime_text.rs` (4) and `tests/refusal_recipes.rs` (7) hold every help and
  runtime string to their rules, the last one resolving every `tapectl <sub>` mention in
  `src/**` against the clap tree. The binary's own text names the installer at
  `src/setup.rs:341-349`, `:814-851`, `src/cli/mod.rs:463`, `:705`, `src/startup.rs:26-48`,
  `:390`, `:426`, `:465`, `:507`.

### A.4 The mhvtl harnesses (never in CI; `ci.yml:1-7`)

**`scripts/first-run-reentry-mhvtl.sh` (1,071 lines, 35 `check` calls; "fr414").** Issue #414's
acceptance and #432's (tape priority). Every first-run.sh invocation is "the real script
driven by a profile, `--auto`, against an mhvtl drive; nothing is stubbed" (`:8-9`).

- setup: discovers the drive (fails closed on a non-mhvtl one), builds the **debug** binary
  under the build lock, copies it where the service user can execute it, writes a private
  profile from `contrib/hosts/vm-desk1-mhvtl.profile` with every path moved into the run's
  workspace (`:11-16`).
- A: `first-run.sh --to 12`, the whole install with the step-12 rehearsal, so the marker is
  "earned, never written by hand" (`:17-22`). B: `--from 13` in the background, the
  `tapectl volume write` process killed mid-tape (`:23-31`). C: `--from 13` again must resume
  with `--full-confirm` and finish the post-write block (`:32-37`). D: a third `--from 13`
  reads nothing (`:38-41`). E: copy 2, with `--erase-label` consent that must not reach this
  catalog's own sealed volume (`:42-69`).
- It runs `scripts/check-tapectl-op.sh` before phase A (`:71-73`, `:450-452`) and samples the
  nice value and I/O class of every tapectl process per phase (`:74-85`).
- Needs: mhvtl, **real sudo, the real `tapectl` service user** (step 5 creates it), GNU tar
  ≥ 1.35 with ACL support, setfacl, age, lsscsi, mtx, mt, python3, cargo (`:102-104`).
  Workspace `/scratch/tapectl-fr414` (`:99`). Under `--home`, step 14 only prints the
  installer's plan (`scripts/first-run.sh:57-60`), so the units and the wrapper are **not**
  installed by this harness.
- Its ungated shadow is `tests/first_run_reentry_scenario.rs` (5 tests, preconditions only).
- Last recorded run: 35 checks, 0 failed, at `925a9fff` (`docs/releases/2.5.0.md:446`).

**`scripts/check-tapectl-op.sh` (264 lines).** The wrapper's proof with no tape and no real
tapectl: it renders `tapectl-op` exactly as `install-systemd.sh --render-dir` would, points it
at a probe that reports its own priority, and runs it **through the real sudo** (`:2-5`).
Seven verdicts: raised, plain, parity, fallback, off, home, names (`:7-35`); "names" checks
that every tape subcommand the wrapper lists exists in the binary and that the only global
options that take a value are `--config` and `--home` (`:32-35`). Needs passwordless sudo, the
service user, `runuser`, `ionice` (`:37-39`). Called only by fr414
(`scripts/first-run-reentry-mhvtl.sh:450-452`) and named in `docs/install.md:729`.

**`scripts/upgrade-mhvtl.sh` (791 lines, 30 `check` calls).** Issue #505's acceptance of
`first-run.sh --upgrade` (item 192).

- Two throwaway **clones** (never worktrees): the previous release tag and HEAD; a candidate
  not newer than the tag is stamped X.Y.(Z+1) with a stub release note and tagged in its
  clone only; a **debug** build of each (`:10-16`).
- **P: "the previous tag's own first-run.sh, `--from 5 --to 11`, installs it into a throwaway
  home"** with its binary at `$RUN/install/tapectl` through `TAPECTL_INSTALL_BIN`; the old
  binary writes one sealed volume (`:22-25`).
- A: step 2's backup and its records (`:26-33`). U1: the candidate's `--upgrade` refuses the
  production cartridge at the rehearsal (`:34-38`). U2: resumed on a second cartridge to a
  green rehearsal and a regenerated kit (`:39-42`). S: step 11 through
  `TAPECTL_UPGRADE_BACKUP_UNIT_FOR_HOME=1` against a stand-in `tapectl-backup.service` in
  `/run` (`:43-49`). U3: the tidy lists leftovers, then the printed rollback is run as
  printed (`:50-54`). R: refusals (`:55-57`).
- Stand-ins for systemd: a transient `tapectl-drive-poll.timer` in `/run/systemd/system`
  whose service runs `/bin/true`, an "installed" `tapectl-backup.service` under
  `TAPECTL_UNIT_DIR` (`:17-21`). The candidate is run as
  `bash "$CAND/scripts/first-run.sh" --profile … --auto --upgrade --skip-build --tapectl …` (`:354`).
- **Not covered, on purpose**: tidy's removal (a typed word), the host's real backup service,
  **a rollback that puts the previous release's wrappers back** (under `--home` step 14 only
  plans), a release build (`:65-70`; item 330).
- It refuses to start when the newest tag before HEAD is below `v2.0.0` (`:119-140`); it was
  out of 2.0.0's and 2.2.0's chains and returned from 2.2.1 (ADR12:4780-4781).
- Needs sudo without a password, the service user, two cartridges of the drive's generation,
  git, systemd (`:84-86`). Last recorded run: from `v2.4.0`, 30 checks, 0 failed
  (`docs/releases/2.5.0.md:447`).

**`scripts/mhvtl-verify-gate.sh` (4,617 lines): no installer or wrapper leg.** The only
mentions are two comments (`:369`, `:2580`); the second says the gate's erase leg exists
because "first-run.sh step 13 depends on exactly this" (`:2577-2583`). The gate never calls
first-run.sh, install-systemd.sh, `tapectl-op` or `tapectl setup`.

**`scripts/lifecycle-suite.sh` (4,888 lines): no installer or wrapper leg, but the installer
depends on it.** It "runs unprivileged with no sudo anywhere" (`:625`). First-run.sh's step 12
**is** this suite: `bash scripts/lifecycle-suite.sh --scenario first-year --device … --erase
short --single-cartridge --i-will-lose-the-cartridge SERIAL`, run from the repository
checkout with `TAPECTL_BIN` set to the installed binary (`scripts/first-run.sh:2605`;
`scripts/lifecycle-suite.sh:90-91`, `:328-336`; `docs/development.md:109-116`). On green,
step 12 writes the marker `rehearsal-ok-<first 16 hex of the binary's sha256>` in the
operator's state directory (`scripts/first-run.sh:2609`), and step 13 under `--auto` refuses
to write without it (`:2659-2666`).

**Four acceptance harnesses guard against production's homes by the pointer and by home2's
paths**: `scripts/span-acceptance.sh:65-66`, `:319-321`, `:463`;
`scripts/short-seal-acceptance.sh:39-40`, `:247-249`, `:347`; `scripts/lbp-acceptance.sh:78-79`,
`:314-316`, `:431`; `scripts/shaping-drive-phase.sh:49`, `:309-311`, `:444`. Each reads
`/etc/tapectl/home`, refuses when it cannot, and exports `TAPECTL_HOME_POINTER` to a file that
does not exist. `scripts/record-recorded-tape.sh:98` refuses a `--work` under `~/.tapectl` or
`/etc/tapectl`. `scripts/lto-profile.sh:476` names `tapectl-op drive status`. A new default
home (`/var/lib/tapectl`) or a moved pointer changes what these guards must name.

**The shared libraries**: `scripts/lib/install-values.sh` (147 lines; every path and value
refusal, sourced by first-run.sh and install-systemd.sh, item 363 Q109),
`scripts/lib/tape-lock.sh` (117), `scripts/lib/volume-state.sh` (99),
`scripts/lib/drive-generation.sh` (50).

---

## B. CI and release

### B.1 `.github/workflows/ci.yml` (235 lines)

Triggers: pushes and pull requests to `master` only (`:10-14`); a newer run of the same ref
cancels the older (`:16-18`). The mhvtl gate is deliberately absent: it needs a kernel module
a hosted runner cannot load, and a self-hosted runner is rejected while the repo is public
(`:1-7`). Four jobs, all on `ubuntu-latest`:

| Job id | Name | Timeout | Installs | Runs |
|---|---|---|---|---|
| `check` (`:24`) | "Check, Lint & Test" | 30 min (`:30`) | Rust 1.94.1 with rustfmt and clippy (`:37-40`); `acl attr gzip xz-utils zstd` (`:68-74`) | `cargo fmt --all -- --check` (`:46`); `cargo clippy --all-targets --locked -- -D warnings` (`:49`); `cargo check --locked` for the lib and bin alone, so no X25519 encryption reaches production (item 336; `:51-54`); `tar --version` (`:80`); `cargo test --locked --no-fail-fast`, debug (`:90`); `python3 scripts/check-docs.py --tapectl target/debug/tapectl` and `--self-test` (`:98-100`) |
| `heir-script` (`:102`) | "RESTORE.sh lint" | 60 min | Rust; **the pinned age v1.3.2** by sha256 `cbe24006…ac10` from the upstream tarball (`:133-143`); `shellcheck gawk mawk busybox acl attr gzip xz-utils zstd` (`:148-155`) | `bash -n` and `shellcheck -S warning` on `src/volume/heir/RESTORE.sh` (`:159-160`); `cargo test --test heir_restore lint_` under `TAPECTL_REQUIRE_HEIR_TOOLS=1` (`:163-167`); `heir_restore`, `heir_restore_s6`, `recorded_tape_2_2_0`, `recorded_tape_2_5_0`, `file1_as_written` with the real age (`:169-174`) |
| `static-asset` (`:176`) | **"Static binary runs without AVX"** | 30 min | Rust with the `x86_64-unknown-linux-musl` target (`:190-194`); `musl-tools qemu-user` (`:196-199`) | `cargo build --release --locked --target x86_64-unknown-linux-musl` with `CFLAGS_x86_64_unknown_linux_musl="-march=x86-64 -mtune=generic"` (`:184-186`, `:202`); downloads the **v2.2.0 asset** as the control and checks its sha256 `b7a29992…bdec` (`:210-211`); `scripts/prove-static-asset.sh --expect-sigill` on the control, then on the new binary (`:213-214`). "The binary is proven and dropped, never published" (`:180-183`) |
| `audit` (`:216`) | "Dependency audit" | 10 min | `cargo install cargo-audit --locked` (`:232`) | `cargo audit`, blocking (item 323; `:220-222`); ignores live in `.cargo/audit.toml`, whose list is empty (`.cargo/audit.toml:3-4`) |

Notes: there is no separate man-drift job any more; `tests/man_fresh.rs` replaced it
(ADR12:5728-5729), although `CLAUDE.md:83` still says CI runs "a `docs/man` drift check". The
main job has no age CLI (ADR12:4881-4883). `rust-toolchain.toml` pins `1.94.1`.

### B.2 `scripts/prove-static-asset.sh` (60 lines)

Runs the binary under qemu's user-mode emulator as a **Westmere** (SSE4.2, AES, no AVX) and
has it open a catalog: `HOME=<tmp> TAPECTL_HOME_POINTER=/nonexistent timeout 600 qemu-x86_64
-cpu Westmere BIN --home <tmp>/h init --operator probe --no-escrow` (`:25-33`). Pass: exit 0
**and** `<tmp>/h/tapectl.db` exists (`:42-50`). With `--expect-sigill` the binary must die
with SIGILL (exit 132 or "target signal 4"), which is the control: "the probe that passes a
good build must fail it, or the emulator is not refusing AVX and the pass proves nothing"
(`:12-13`, `:34-39`, `:52-58`). Why it exists: every asset up to 2.2.0 died with SIGILL at the
first command that opens a catalog, and `--version`, the only thing the release job ran,
never reaches that code (`:2-7`; item 339 RV-1).

### B.3 `.github/workflows/release.yml` (137 lines): how the asset and `SHA256SUMS` are made

- **Trigger: a pushed tag `v*`, and nothing else** (`:11-13`). `permissions: contents: write`
  (`:15-16`). It is "the CTO's standing permission for one release build per tag, by CI;
  every other build stays debug or check" (`:4-6`; item 230).
- **The asset's name is a contract**: `tapectl-<X.Y.Z>-x86_64-linux-musl`, because the Heir
  Kit names it (`:6-8`; `src/crypto/escrow_kit.rs:168`, and the download URL at `:174`).
- Steps: checkout of the tag with `fetch-depth: 0`, "so build.rs's `git describe --tags`
  names it in `--version`" (`:36-41`); Rust 1.94.1 with the musl target (`:43-48`);
  `musl-tools file qemu-user` (`:50-54`); `cargo build --release --locked --target
  x86_64-unknown-linux-musl` with the baseline-x86-64 `CFLAGS` (`:25-28`, `:56-57`).
- "Name the asset and prove it" (`:59-103`): no program interpreter in `readelf -lW`, and
  `file` or `ldd` says static or static-pie (`:68-84`); the second word of `--version` equals
  the tag without its `v` (`:86-93`); **`-dirty` in `--version` fails the job** (`:94-96`);
  then `cp` to `dist/<name>`, mode 0755, and **`sha256sum "$name" > SHA256SUMS`** in `dist`
  (`:98-101`). `SHA256SUMS` therefore holds exactly one line; the published one is 98 bytes
  (`gh release view v2.5.0`: assets `SHA256SUMS` 98 bytes and
  `tapectl-2.5.0-x86_64-linux-musl` 18,520,632 bytes).
- "Prove it runs without AVX" (`:105-118`), as B.2, with the v2.2.0 control.
- "Attach to the release" (`:120-137`): when no release exists for the tag,
  `gh release create "$tag" --verify-tag --title "tapectl $VERSION" --notes-file
  docs/releases/${VERSION}.md` (empty notes when the file is absent, `:128-135`); then
  **`gh release upload "$tag" "dist/$NAME" dist/SHA256SUMS` with no `--clobber`**: "an asset
  that exists fails the upload, so a release is never replaced" (`:136-137`; #546;
  `docs/development.md:137-143`).
- It **runs no test and does not wait for CI** (`docs/audits/2026-12-22-comprehensive-review.md:128-129`).
  The release's author is `github-actions[bot]` (`gh release view v2.5.0`). The v2.5.0 run was
  51980661375, 5 m 10 s, 2026-12-26 (`gh run list --workflow release.yml`).
- What follows for a second asset (a `.deb`, a tarball) **(inferred)**: `SHA256SUMS` is
  written once and cannot be uploaded twice, so every asset has to be listed in it and
  uploaded by the same step, or the sums file needs a second name.

Other release facts:

- There is **no `docs/release-process.md`** and no release or chain script under `scripts/`
  (`ls scripts`). The procedure is spread over `docs/development.md:137-143` ("Releases are
  never replaced"), ADR-0018 (`docs/adr/0018-the-host-and-releases.md:73-97`), the plan's T6.5
  to T6.7 and S7 (`docs/design/v3-implementation-plan.md:2797-2850`) and item 361's tag
  checklist (ADR12:5649-5651: `Cargo.toml` to the version, `docs/releases/<version>.md`;
  "`first-run.sh --upgrade` refuses a tag without notes", `scripts/first-run.sh:1285-1286`).
- **The chain before a tag** (prose, not a script): `cargo test`; clippy for the gnu and musl
  targets and the `research` feature; `check-docs.py`; the mhvtl gate, every check;
  first-run.sh's rehearsal; the lifecycle suite `--all`; the erase proof; the plaintext scan;
  the short-seal and span acceptances; `mhvtl_lbp` on a TD6 drive; the heir suite in the
  `tapectl-u26` container as uid 1000; the PR's CI; and from 2.0.1 on `upgrade-mhvtl.sh` from
  the previous tag (`docs/design/v3-implementation-plan.md:2797-2805`;
  `docs/adr/0018-the-host-and-releases.md:82-97`). For 2.5.0 it also held fr414 and a
  real-drive run (`docs/releases/2.5.0.md:439-454`).
- `docs/releases/2.5.0.md` (468 lines): "Read this first" `:16-39`; "Removed in 2.5.0" `:41`;
  setup and the scheduled jobs `:226-245`; "How 2.5.0 was tested" `:439-457`; "Upgrading"
  `:459-468`, which has **two** routes: a host first-run.sh installed (`first-run.sh
  --upgrade` from a checkout of the tag, `:461-463`) and a host `tapectl setup` installed
  ("`first-run.sh` refuses it": stop the timers, `db backup`, replace the binary,
  `config check`, `db fsck`, start the timers, `setup` again, `:464-467`).
- Published releases: v1.9.1 to v2.5.0, v2.5.0 the latest (`gh release list`).

### B.4 `Cargo.toml`, profiles, `build.rs`

- `[package]`: `name = "tapectl"`, `version = "2.5.0"`, `edition = "2021"`, a `description`,
  `license = "AGPL-3.0"`, `rust-version = "1.94"` (`Cargo.toml:1-7`). **No** `authors`,
  `repository`, `homepage`, `readme`, and **no `[package.metadata.deb]` or any other
  packaging metadata** (the file's sections are `[package]`, `[dependencies]`, `[features]`,
  `[dev-dependencies]`, the `[profile.*]` tables and `[patch.crates-io]`).
- `[features] research = []`, off in every production build (`Cargo.toml:59-63`).
- `[profile.release]`: `lto = true`, `strip = true` (`Cargo.toml:123-125`).
  `[profile.dev.package.*] opt-level = 3` for sixteen crypto crates, so the post-quantum path
  is fast in debug builds; "No release byte changes" (`Cargo.toml:82-121`).
- `[patch.crates-io] rusqlite_migration = { path = "vendor/rusqlite_migration" }`
  (`Cargo.toml:127-131`): a vendored crate is part of the source a package build needs.
- The bundled C (SQLite through `rusqlite`'s `bundled`, zstd, `liblzma` with `static`, `ring`)
  is what the baseline `CFLAGS` are for (`Cargo.toml:13`, `:28`, `:56-57`;
  `release.yml:25-28`).
- **How `--version` gets its version, tag and date.** `build.rs` stamps two variables at build
  time: `TAPECTL_GIT_DESCRIBE` = `git describe --tags --always --dirty`, or the word `unknown`
  when git cannot answer ("a source tarball"); it never fails the build (`build.rs:10-13`,
  `:66-83`); and `TAPECTL_BUILD_DATE` = the UTC day, from `SOURCE_DATE_EPOCH` when set
  (`build.rs:14-16`, `:129-142`). `src/build_info.rs:53-60` joins them:
  `VERSION = "<CARGO_PKG_VERSION> (<describe>, <date>)"`, for example
  `tapectl 2.5.0 (v2.5.0, 2026-12-26)`. `--version` and every journal row's `tapectl_version`
  use `VERSION`; **what reaches the tape is `PKG_VERSION` alone**, pinned by
  `on_tape_writer_string_is_the_package_version` (`src/build_info.rs:20-39`, `:117-127`).
- Known gap: `--dirty` reflects any tracked file, but an edit confined to `docs/` or
  `scripts/` does not re-run the build script (`build.rs:24-28`).
- Two things read that string as an identity: the release job (`release.yml:86-96`) and
  first-run.sh's `installed_is_new`, which accepts only a `--version` that begins
  `tapectl <new> (<tag>, ` (`scripts/first-run.sh:1207`). A binary built from a source tarball
  says `unknown` there and would fail the second **(inferred)**.

---

## C. Docs

### C.1 What `scripts/check-docs.py` checks, and what it would reject

- **Files** (`scripts/check-docs.py:32-35`): `README.md`, every `docs/*.md` whose name does
  not match `journal|handoff|decisions-pending|design-errata|perf-baselines`, and every
  `docs/cli/*.md`. So `docs/install.md`, `quick-start.md`, `operator-guide.md`,
  `troubleshooting.md`, `keys-and-recovery.md`, `configuration.md`, `concepts.md`,
  `walkthrough.md`, `development.md`, `docs/README.md` are checked; **`docs/handoff.md`,
  `docs/coordinator-handoff.md`, `docs/releases/*`, `docs/design/*`, `docs/adr/*`,
  `docs/runs/*`, `docs/audits/*`, `docs/research/*` and `CLAUDE.md` are not** (`:19-21`).
- **Which lines**: inside a fenced block whose language is empty, `bash`, `sh`, `shell`, `zsh`
  or `console` (`:275`); a leading `$ ` prompt and a trailing ` #` comment are stripped
  (`:278-279`); backslash continuations are joined (`:158-172`).
- **What counts as a tapectl invocation** (`:175-195`): the first word of a pipeline segment,
  after `VAR=` assignments, `time`, `exec`, `env`, is `tapectl`, **`tapectl-op`**, or a path
  ending in `/tapectl` (`:193`); `sudo -u USER -H` in front is stripped (`:189-190`); **any
  other line that starts with `sudo` is skipped** (`:191-192`).
- **It rejects**: an unknown top-level command or subcommand (`:217-222`); a long flag that
  the command's `--help` option lines and the global options do not list (`:230-235`; flags
  are read from option lines only, never from prose, `:90-106`, item 340); too many positional
  arguments (`:236-266`); `--device /dev/nstN` (`:283-284`); and a ` ```toml ` block that
  contains a line starting `[tar]`, `[staging]` or `[defaults]` and does not pass `config
  check` on a throwaway home, unless it contains the words `check-docs: skip` (`:288-307`).
- `--self-test` is its positive control: seven known-bad lines must be reported and eight
  known-good ones must not (`:310-342`).
- It runs in CI after `cargo test` (`ci.yml:92-100`).
- **What that means for 2.6.0's pages (inferred from the code above):**
  - `sudo tapectl setup --system …` is **not checked at all**: the line starts with `sudo`
    and is not the `sudo -u U -H` form. A wrong flag there passes. The checker needs a rule
    for it before the new pages rely on it.
  - A leftover `tapectl-op status` keeps passing after the wrapper is gone, because
    `tapectl-op` is treated as `tapectl` and `status` is a real command.
  - `apt install ./tapectl_…deb`, `dpkg -i`, `systemctl …`, `sha256sum -c` lines are never
    checked.
  - A `config.toml` example with new paths must still pass `config check`.
  - `docs/handoff.md` and `docs/releases/2.6.0.md` are outside the checker; their commands
    are proven only by a person or by tests that read them.

### C.2 Lines per file that name the things being replaced

Counted on `e8a6d140` with one regular expression per column; "lines" is the number of
distinct lines that match any of: `first-run`, `install-systemd`, `.profile` / `--profile`,
`tapectl-op`, `/var/lib/tapectl`, `/usr/local`, `/etc/tapectl`, `sudo -u tapectl`,
`--upgrade`. The last column counts "service user" / "service account" lines, which overlap.

| File (total lines) | Lines | first-run | install-systemd | profile | tapectl-op | /var/lib/tapectl | /usr/local | /etc/tapectl | sudo -u tapectl | "service user" |
|---|---|---|---|---|---|---|---|---|---|---|
| `docs/install.md` (1,175) | **168** | 43 | 12 | 42 | 26 | 15 | 23 | 6 | 24 | 41 |
| `docs/operator-guide.md` (4,921) | **58** | 22 | 4 | 4 | 16 | 2 | 8 | 4 | 3 | 27 |
| `docs/handoff.md` (549) | **50** | 10 | 2 | 11 | 25 | 0 | 5 | 1 | 0 | 6 |
| `docs/troubleshooting.md` (4,252) | **44** | 20 | 2 | 6 | 6 | 0 | 6 | 2 | 3 | 16 |
| `docs/configuration.md` (1,228) | 14 | 4 | 0 | 2 | 5 | 1 | 1 | 3 | 1 | 7 |
| `docs/quick-start.md` (433) | 12 | 3 | 0 | 0 | 0 | 0 | 9 | 0 | 0 | 3 |
| `docs/keys-and-recovery.md` (1,650) | 9 | 3 | 0 | 1 | 1 | 4 | 0 | 0 | 1 | 4 |
| `README.md` (266) | 8 | 4 | 0 | 4 | 0 | 0 | 0 | 0 | 0 | 1 |
| `CLAUDE.md` (274) | 7 | 4 | 0 | 1 | 0 | 0 | 0 | 0 | 0 | 0 |
| `docs/lto-profiling.md` (360) | 5 | 2 | 0 | 3 | 1 | 0 | 0 | 0 | 0 | 0 |
| `docs/lto6-validation-checklist.md` (542) | 4 | 1 | 0 | 1 | 0 | 0 | 1 | 1 | 0 | 2 |
| `docs/development.md` (169) | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `docs/concepts.md` (1,094) | 2 | 1 | 0 | 0 | 1 | 0 | 0 | 0 | 1 | 1 |
| `docs/walkthrough.md` (860) | 2 | 1 | 0 | 0 | 1 | 0 | 0 | 0 | 1 | 1 |
| `docs/README.md` (67) | 2 | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 1 |
| `docs/coordinator-handoff.md` (207) | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `docs/design/threat-model.md` (311) | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `docs/cli/*.md` (generated) | 9 in 6 files | 2 | 1 | 0 | 6 | 0 | 0 | 1 | 0 | 6 |
| `docs/releases/2.5.0.md` (468) | 9 | 8 | 2 | 1 | 0 | 0 | 0 | 0 | 0 | 1 |
| `docs/releases/1.1.0.md` … `2.4.0.md` (21 files) | 120 in all | | | | | | | | | |
| `docs/design/v3-implementation-plan.md` (2,966) | 26 | 17 | 1 | 2 | 3 | 0 | 3 | 1 | 0 | 0 |
| `contrib/hosts/home2-prep.sh` (254) | 25 | 9 | 0 | 3 | 1 | 1 | 12 | 0 | 1 | 5 |
| `contrib/hosts/home2.profile` (146) | 12 | 3 | 1 | 4 | 3 | 0 | 1 | 2 | 0 | 3 |
| `contrib/hosts/vm-desk1-mhvtl.profile` (53) | 7 | 4 | 0 | 5 | 0 | 0 | 0 | 0 | 0 | 0 |
| `contrib/systemd/*.service`, `tapectl-op.in`, `contrib/tmpfiles.d/tapectl.conf` | 24 in 5 files | | | | | | | | | |

Where the lines are, for the pages a person follows:

- `README.md`: the two install routes at `:156-183` (the service-user route is
  `scripts/first-run.sh`, `:163-170`; the profile rule, `:172-179`); "Upgrading" `:185-203`.
- `docs/quick-start.md`: sends a service-user host to first-run.sh (`:13-14`); the static
  asset and `SHA256SUMS` (`:16-29`); the age and tar floors (`:37-59`); "The root block"
  (`:299`); "Upgrading" (`:355`, with the asset again at `:387-388`).
- `docs/install.md`: the whole page is first-run.sh's runbook. §2 "The one command" `:108`,
  "Host profiles" `:162`, §3 "What each step creates on the host" `:239-265` (the path
  table: `/usr/local/bin/tapectl` `:251`, the account `tapectl` with home `/var/lib/tapectl`
  `:253`, `/var/lib/tapectl/.tapectl/` `:255`, the marker in `~/.local/state/tapectl/` `:260`,
  the six units, `/usr/local/lib/tapectl/`, the backup directory `:262`), §4 "The tapectl
  home" `:269-314`, §5 "Resuming" `:318`, §6 `:420`, §7 "The timers and the operator wrapper"
  `:501-737`, §8 "Getting the catalog back" `:739`, §9 "Moving to a new host" `:892`, §10
  "Upgrading in place" `:951-1082`, §11 "Uninstall" `:1083-1150`, §12 `:1152`.
- `docs/handoff.md`: the fresh start on home2 by `home2-prep.sh` and first-run.sh with
  `contrib/hosts/home2.profile` (`:128-265`); `tapectl-op` in every operator command (25
  lines); the static asset proven on home2 before it goes into the kit (`:318-345`).
- `docs/configuration.md`: `:12-15`, `:51`, `:243`, `:252`, `:400`, `:609-631`, `:1117`.
- `docs/keys-and-recovery.md`: `:11-14`, `:251`, `:430-431`, `:1490`, `:1526`; the kit's
  static binary and its name at `:550`, `:570-584`.
- `docs/operator-guide.md` and `docs/troubleshooting.md`: the 58 and 44 lines are spread
  through the page; the densest runs are `operator-guide.md:87-106`, `:892-954`, `:3044-3057`
  and `troubleshooting.md:433-441`, `:4092-4144`, `:4189-4200`.
- `CLAUDE.md`: `:42` (the 2.0.0 install), `:179-181` and `:190-195` (the upgrade harness),
  `:250` (step 2's tools), `:257` (the age pin); and `:83` is already stale (B.1).
- There is **no `docs/operations*.md`**; the operator's page is `docs/operator-guide.md`.
- `docs/cli/*.md` and `docs/man/*.1` are generated from clap and held by tests (A.3); they
  change by regeneration, not by hand.
- **Dated records keep their words** (item 221, ADR12:2706-2712; the plan's trap at
  `docs/design/v3-implementation-plan.md:2161-2162`): `docs/releases/` for past versions,
  `docs/runs/`, `docs/audits/`, `docs/research/` and the ADRs are not rewritten. Only
  `docs/releases/2.6.0.md` is new.

---

## D. Rulings

`docs/adr/0018-the-host-and-releases.md` (155 lines, 2026-12-04) is the gathering record for
this area and is the fastest way in; where it and an ADR12 item differ, the item wins
(`:9-10`). It does not cover items after 333. Items numbered below 36 are cited by the date of
their amendment. "Constraint" is my reading of what the item asks of a packaged install
**(inferred unless it quotes the item)**.

### D.1 Installation, the installer, the profile

| Item | Date | Lines | The ruling | Constraint on a packaged install |
|---|---|---|---|---|
| 6 | 2026-09-24 | 902-906 | "Installation is a formal, repeatable procedure": **one entry point (`scripts/first-run.sh`, resumable and idempotent)**, a runbook (`docs/install.md`) "that lists exactly what it creates and how to remove it", and the units and the wrapper "installed by that procedure, not by hand". | Retiring first-run.sh **amends this item by name**. The replacement must still be one entry point, resumable and idempotent, with a page listing every path made and how to remove it. |
| 5 | 2026-09-24 | 899-901 | A timer-driven `db backup` to a second disk after every session; the heir-kit refresh as the offsite copy. | The package's units keep the daily backup to a directory on another disk. |
| 7 | 2026-09-24 | 907-909 | The quiet-host rule is checked: warn and ask, "never a refusal". | Setup's host checks ask, they do not refuse. |
| 3 | 2026-09-28 | 933-936 | home2's placement: the home on `/srv/archive_meta` (`/var` is 95% full), staging on `/srv/acache/tapectl-staging`, the backup on `/srv/local_backup/tapectl`, "the catalog only, never keys". | `/var/lib/tapectl` cannot be forced: the home, staging and backup directories must stay configurable. |
| 42 | 2026-10-12 | 1377-1380 | An adopt path exists for a rebuilt machine: an existing age keypair is registered instead of a minted one, "with … a `first-run.sh` profile setting that uses it". | Setup keeps `ADOPT_KEYS_FROM`'s function. |
| 50 | 2026-10-12 | 1409-1411 | The escrow public key stays out of git: the profile reads it from a local file or the flag. | An answers file in the package or the repo never holds the key. |
| 53, 55, 66 | 2026-10-13, -15 | 1428-1431, 1434-1436, 1491-1493 | `STAGING_JOBS`, `CONTENDER_PROCESSES` and `VERIFY_INTERVAL_DAYS` are host values first-run.sh writes from the profile. | The host's answers must be carried by whatever replaces the profile. |
| 187 | 2026-10-30 | 2420-2424 | "A host remembers the profile it was installed with": the path is recorded beside `first-run.log`; a run without `--profile` on such a host "refuses and names it"; `--profile none` runs without it; every run's first log line records its arguments, the profile and the commit. | The reason is #502 (2413-2418): a re-run with different answers moved the backup onto the catalog's disk. A re-run of setup must not silently use other answers than the install's, and must log how it was invoked. |
| 188 | 2026-10-30 | 2425-2429 | "`first-run.sh --auto` never mints an escrow identity unless told to": `--mint-escrow` "is consent, so it is read from the command line only, never from a profile". | An unattended install (a postinst, `--yes`, an answers file) never mints. |
| 189 | 2026-10-30 | 2430-2432 | "`--auto` never accepts a step that drops configuration" (regenerating an unloadable `config.toml`). | A package upgrade never regenerates or replaces `config.toml`. |
| 190 | 2026-10-30 | 2433-2437 | Step 12's rehearsal refuses while a poll runs, stops an active `tapectl-drive-poll.timer`, and starts it again "failed or not". | The rehearsal, wherever it lives, keeps this. |
| 191 | 2026-10-30 | 2438-2440 | "Settings in an installed unit live in a drop-in", which a reinstall leaves alone; the installer names any `Environment=` line its render would drop. | Package-owned units in `/usr/lib/systemd/system` with the host's values in drop-ins or an environment file fit this. A package upgrade must not drop a healthcheck URL set by hand. |
| 197 | 2026-11-03 | 2497-2509 | An installed home may live outside `~/.tapectl` (`TAPECTL_HOME_DIR`); `tapectl-op` runs under `env TAPECTL_HOME=…` so it "never depends on the pointer, which tapectl ranks below an existing `~/.tapectl`"; both scripts **refuse a `~/.tapectl` beside the home**. | The resolution order (`--home`, `TAPECTL_HOME`, own `~/.tapectl`, pointer) is live. A system default home must not be shadowed by a `~/.tapectl` in the service account's home. |
| 199 | 2026-11-03/04 | 2525-2532 | tapectl diagnoses a staging directory the service user cannot reach, prints the `setfacl` remedy, "offers no `chown`". | Setup never chowns a data or staging tree to fix access. |
| 200 | 2026-11-03/04 | 2533-2537 | `POST_WARNING_BYTES` is a host profile variable; a run without it "says once what is lost". | Carried as a setup answer. |
| 204 | 2026-11-03/04 | 2554-2559 | "a fresh install configures no collection". | The package and system setup make no collection by default. |
| 206 | 2026-11-03/04 | 2568-2576 | `collection add` prints the exact `setfacl` lines when the service user cannot read a tree; "it runs as the service user and cannot grant them". | ACL grants stay an explicit root step. |
| 211 | 2026-11-03/04 | 2612-2617 | "Shell completions and man pages are installed, for `tapectl-op` too." | The package ships completions and man pages. |
| 218 | 2026-11-03/04 | 2668-2673 | One copy loop: `volume write … --full-confirm`; step 13 writes that way and drops its separate verify. | Any guided first copy uses the one loop. |
| 227 | 2026-11-09 | 2743-2747 | "Friends set up with `tapectl setup`": the wizard is in the binary; "**Whatever needs root it prints as one copy-paste block.**" | Today's `setup` refuses euid 0 (`src/setup.rs:332-339`). A system mode that does root work itself **amends this item**. |
| 228 | 2026-11-09 | 2748-2749 | "**`first-run.sh` stays home2's path**: the service-user layout, `--upgrade` and the copy steps, with its harnesses. The docs send everyone else to `tapectl setup`." | Retiring first-run.sh **reverses this item**. "The copy steps" (step 13) and `--upgrade` need a new home. |
| 229 | 2026-11-09 | 2750-2753 | A friend's default layout is their own account: "No service user, ACLs, `tapectl-op` or `/etc/tapectl/home` pointer; a service user stays an option." | The user mode must survive unchanged beside the system mode. `tests/setup.rs` (32 tests) holds it. |
| 231 | 2026-11-09 | 2757-2759 | The rehearsal and the drive profile are optional for a friend. | Optional in user mode; see D.3 for the production host. |
| 252 | 2026-11-14 | 2914-2915 | "A new install leaves no file out by default" (an empty exclusion list). | No default excludes from a packaged config. |
| 279 (reading) | 2026-11-16 | 3190-3191 | The early refusal of a tar below the floor is said "wherever tapectl or its scripts check a host's tools: `config check`, `setup`, `first-run.sh` and `stage create`". | The package's checks join that list. |
| 320 | 2026-11-26 | 4283-4286 | "`tapectl setup --yes` mints no escrow identity without being told to." | As 188, for the binary. |
| 338 | 2026-12-08 | 4811-4815 | "`setup` and `first-run.sh` step 2 accept any 1.3 or later" age; the Heir Kit carries only the pinned v1.3.2; "`setup`'s age check is a line in its root block, not a stop". | An age that is too old is reported, not fatal, in setup. |
| 347 (Q26), 349 (Q41), 350 (Q46) | 2026-12-13/14/15 | 5183-5185, 5267-5268, 5296-5299 | `tapectl setup` installs a daily catalog backup; a re-run replaces the weekly timer **only when the installed file is byte for byte the one versions 1.9.1 to 2.4.0 wrote**; "A timer edited by hand stays, reported as already done." | A package upgrade must not overwrite a unit file a person edited. |
| 359 | 2026-12-18 | 5571-5572 | `first-run.sh --upgrade` step 6 fails when step 14 installed nothing. | An upgrade never reports units installed when they were not. |
| 360 (Q98), 361 (Q105), 362 | 2026-12-19 | 5587-5588, 5628-5633, 5654-5657 | `install-systemd.sh` refuses `'`, `"` and `%` in `--home`, `--tapectl-home` and `--backup-dir`, and `%` in the binary path, "before anything is rendered"; such a path once "lost its directory while the install reported success". | Any path baked into a unit or a wrapper is validated first, with the reason. |
| 363 (Q109, Q112, F1, F3) | 2026-12-19 | 5680-5682, 5687-5690, 5699-5701 | One shared `scripts/lib/install-values.sh` holds every value refusal, run "before any side effect"; a relative `--backup-dir` is refused; step 5 refuses when the service account's home is missing and makes the tapectl home only when its parent exists, "so an unmounted disk never gets a second home on `/`". | One definition of the refusals, run before anything is made; never create the home on `/` because a disk is not mounted. |
| 364 | 2026-12-21 | 5734-5739 | Step 2 checks `setfattr` and `getfattr` and installs `attr`; "Proven by `bash -n` and the source-text tests only, never on a host." Residuals accepted as filed: the install values "do not check `UNIT_BDIR`, accept a relative `--tapectl`, word an `ionice` refusal as 'sudo refused', and do not guard `/etc/tapectl/home`". | The tool list includes `attr`. The residuals are known defects a rewrite can close. |
| 365 (Q14, Q22), 366 | 2026-12-21 | 5783-5784, 5798, 5826-5827 | `db backup DIR --keep N`; setup renders `--keep 14`; "a setup re-run replaces the old unit's exact bytes". Enter at "mint a new escrow identity" means no; one question after a printed paper note. | The mint question's default is no. |
| 370 (Q3) | 2026-12-23 | 5976-5978, 6014 | Step 13 never defaults to a sealed label (FR-1); step 7 "waits for the word `written`", asked again on a re-run stopped at the question (FR-2); `--locked` in the build line. "`init` and `setup` refuse a home with key files and no catalog." | The guided install waits for `written` after the escrow secret, and remembers an unanswered question across runs. |
| 371 | 2026-12-25 | 6091-6092, 6116-6117 | Built: "`first-run.sh` never walks past an unconfirmed escrow secret". **Q8, for 2.5.1: "`setup` waits for the escrow secret"** and "a test of the static program". | Two pieces of the 2.6.0 design are already ruled as owed work. |

### D.2 The service user, the wrapper, the pointer, the scheduled units

| Item | Date | Lines | The ruling | Constraint |
|---|---|---|---|---|
| 18 | 2026-10-07 | 1271 | `home2.profile` sets `OPS_GROUP=tapectl-ops`. | The ops group is a host answer. |
| 29 | 2026-10-07 | 1313-1322 | Drive health is read by its own timer: "the audit unit keeps `PrivateDevices=true` and never reaches a device"; the poll's service "allows `/dev/sg*` and nothing else and runs daily". | The shipped units keep both properties (held together by `tests/scheduled_drive_poll.rs:150`). |
| 58 | 2026-10-15 | 1449-1452 | Tape commands run at raised priority "by raising it as root and then dropping to the service user": `sudo nice -n -10 ionice -c2 -n0 runuser -u <svc> -- tapectl …`, "using the operator's existing sudo"; the units set `Nice=` and `IOSchedulingClass=` themselves. "**No limits.d grant and no new sudoers line.**" | A package must not add a sudoers rule or a limits.d grant to get priority. (home2's passwordless rule comes from `contrib/hosts/home2-prep.sh:213-221`, a host script, and lets the operator run **as the service user** only.) |
| 62 | 2026-10-15 | 1465-1466 | "The ops-group home pointer (`/etc/tapectl/home`) is ignored when the effective uid is 0", "so root never acts on the service home and leaves root-owned files in it." | **A `sudo tapectl setup` runs as root.** Root-run code must not create root-owned files in the service home. |
| 196 | 2026-11-01 | 2485-2487 | `tapectl-op` raises four more commands: `volume init`, `volume identify`, `catalog rebuild`, `drive eject`. | The list of tape commands (`contrib/systemd/tapectl-op.in:49-68`) is part of the wrapper's contract. |
| 209 | 2026-11-03/04 | 2601-2602 | "A rename in a tape command's group also lands in `tapectl-op`'s list of tape commands and in `check-tapectl-op.sh`." | If the list moves into the binary, the "names" check moves with it. |
| 213 | 2026-11-03/04 | 2628-2635 | `status` names the home and why it was chosen. "Run as root with `/etc/tapectl/home` present, tapectl refuses and names `tapectl-op` instead of opening `/root/.tapectl`." `--home`'s help gives the whole search order. | The refusal text names `tapectl-op` (`src/startup.rs:390`). A system mode run as root needs an explicit exemption, and the text needs a new name if the wrapper goes. |
| 250 | 2026-11-14 | 2908-2912 | "No notification is built in"; "The optional ping the scheduled wrappers already carry is left as it is." | The wrappers' `TAPECTL_HEALTHCHECK_URL` ping stays; nothing new is added. |
| 333 | 2026-12-04 | 4625 | #603: "the tape lock out of `/tmp`" (now `/run/tapectl/tape.lock`, made by `/etc/tmpfiles.d/tapectl.conf`, owned by the **operator**, mode 0700: `contrib/tmpfiles.d/tapectl.conf:1-12`). | A package can ship the tmpfiles rule, but its owner is a host answer, not a constant. |
| 371 (Q6) | 2026-12-25 | 6112-6113 | `TAPECTL_WARNINGS_HEALTHCHECK_URL`, a second check of the weekly audit. | Kept in the audit wrapper. |

### D.3 Upgrade, the rehearsal, the fresh start

| Item | Date | Lines | The ruling | Constraint |
|---|---|---|---|---|
| 7 | 2026-09-23 | 877-880 | "One release-build rehearsal … precedes the first write, because a different binary is a different artifact." | See item 3 below. |
| 3 | 2026-09-30 | 1069-1072 | "A binary change on the production host is a new artifact": the step-12 rehearsal runs again on the rebuilt binary before the first write. "The binary is installed only between sessions, never while a stage, write or confirm runs: a binary that brings a migration runs it on first open". | **`apt upgrade` can replace the binary at any moment.** The package needs a guard (a preinst refusal, or a hold) while a session is live, and the rehearsal marker is per binary hash (`scripts/first-run.sh:2609`). |
| 36-41 | 2026-10-12 | 1356-1376 | Fresh starts mint new keys; only the escrow identity may carry over. | History; superseded for keys by 244 and 336. |
| 146, 183 | 2026-10-24, -27 | 2128-2134, 2357-2366 | The order is the real-drive proof, then the tag, then the install. The proof build "is a static musl debug build that the coordinator copies to home2 with its sha256, never into `PATH` or a production home". | A candidate package is never installed on home2 before the tag. |
| 192 | 2026-10-30 | 2441-2446 | "**The repo owns the in-place upgrade: `first-run.sh --upgrade`**": preflight, a catalog backup **with the old binary**, the old binary kept, build and install, the migrations, step 14, the step-12 rehearsal and the kit, and an offer to tidy. "Each release's notes keep only its own steps." | Retiring first-run.sh **amends this item**. Each listed step needs an owner: with a `.deb`, "a backup with the old binary" has to happen in `preinst`, before the files are replaced **(inferred)**. |
| 193-195 | 2026-10-31, 11-01 | 2453-2484 | The second fresh start; the old home and backups are "moved aside, not deleted"; step 12 of the upgrade (tidy) and step 13 (rollback) are separable. | An upgrade keeps the way back until the new state is proven. |
| 205 | 2026-11-03/04 | 2560-2567 | The reviewed CLI is installed "by `first-run.sh --upgrade` with its rehearsal before copy 1". | The rehearsal is part of an upgrade on the production host. |
| 233 | 2026-11-09 | 2762-2763 | home2 takes a patch release "by `--upgrade`". | As above. |
| 242, 258 | 2026-11-14 | 2863-2868, 2939-2946 | No reverse compatibility; "(c) there is no upgrade from 1.x: the upgrade tool stays and starts from this release"; "(d) the refusals that name old spellings and old config keys … go". | A removed spelling is an ordinary clap error (also item 365 Q23, 5801-5802; `tests/removed_in_2_5.rs`). No compatibility shim is owed for first-run.sh's flags. |
| 244 | 2026-11-14 | 2875-2877 | "A production run is a fresh start": a new catalog, new operator and tenant keys, new unit identities, the escrow identity kept if the paper passes. | home2 moves to a new layout by a fresh start or by a proven migration; 2.5.0's home is days old (see G). |
| 263, 268 | 2026-11-14, -16 | 2960-2962, 3029-3040 | The first production run is the acceptance. `v2.0.0` is tagged first, "installed by the fresh start of item 244, CI builds its static binary, and the Heir Kit carries it"; a fix after a failed drill "is a new release and never a re-pushed tag". | A bad package is replaced by a new version, never re-uploaded. |
| 323 | 2026-11-30 | 4335-4337 | A release lands "by PR after the whole chain, `scripts/upgrade-mhvtl.sh` from `v2.0.0` included (#604). The version moves … last." | The upgrade harness from the previous tag is a leg of every chain since. |
| 329, 330 | 2026-12-02, -03 | 4537-4541, 4551-4556 | #604's legs. "**#543 3b is recorded uncovered**": a rollback that puts the previous release's wrappers back cannot be shown under the harness's throwaway `--home`, "and `v2.1.0`'s installer has no seam to install wrappers anywhere but `/usr/local`". | 2.6.0 changes the wrappers and their paths, which is exactly the uncovered case. The new upgrade needs a seam that lets a harness prove the rollback. |
| 337 | 2026-12-07 | 4770-4781 | "2.2.0 starts afresh": a 2.0/2.1 home is read and every write refused by name; "`first-run.sh --upgrade` from a 2.0 or 2.1 home refuses the same way, before it changes anything"; no migration command is built; `upgrade-mhvtl.sh` returns from 2.2.1. | The new upgrade keeps this refusal (`tests/first_run_pq.rs:166`). |
| 343, 346 | 2026-12-10, -13 | 5022-5024, 5129-5131 | "The whole chain (gate, u26, perf, upgrade) runs once on the combined commit before the tag"; "One release chain, at the end … the upgrade from v2.4.0". | 2.6.0's chain includes an upgrade from `v2.5.0`, which only first-run.sh installed. |
| 371 (Q2, Q4) | 2026-12-25 | 6102-6104, 6109 | The candidate writes and restores one small tape on home2's real drive before the tag. **"Q4: no review round and no feature until the drill's result; the automatic suites go on."** | See D.6. |

### D.4 The version rule, tags, the release binary

| Item | Date | Lines | The ruling | Constraint |
|---|---|---|---|---|
| 1 | 2026-09-24 | 887-890 | Build identity: `--version`, every journal row and the rehearsal marker name the commit the binary was built from; no on-tape byte changes for it. | A packaged binary must be built where `git describe` answers, or its identity reads `unknown` (B.4). |
| 2 | 2026-09-30 | 1059-1068 | The first rule: minor for on-tape byte changes, patch "for any other build installed on a production host"; each release installed on a production host is tagged `vX.Y.Z` on its commit. | Superseded in part by 201. |
| 201 | 2026-11-03/04 | 2538-2542 | "The minor version moves when generated on-tape bytes change, or when a command or flag spelling is removed (item 203); the patch for any other build installed on a production host. **A change to scripts alone is no release**: nothing installed changes, and the run record names the commit the scripts ran from." | See D.6: by this rule packaging and a new setup mode are a patch. |
| 203 | 2026-11-03/04 | 2546-2553 | A renamed spelling is lost at once; **three commands every tape's File 1 prints work for good** (`init --operator … --escrow-public-key …`, `catalog rebuild --from-volume --device … --key …`, `restore unit --unit … --device … --to … --key …`); the kit is regenerated after a rename touches its sheet. | Those three spellings are frozen (`tests/frozen_spellings.rs:1-13`). Setup may not absorb or rename `init`. |
| 221 | 2026-11-04 | 2706-2712 | Dated records keep their words. | C.2. |
| 230 | 2026-11-09 | 2754-2756 | "Each release carries a static binary built by CI from its tag, with `cargo install --locked --git …` documented as the fallback. This is the CTO's standing permission for one release build per tag, by CI; every other build stays debug or check." | A `.deb` made in the same job from the same binary is inside this permission **(inferred)**; a second release build elsewhere is not. |
| 232 | 2026-11-09 | 2760-2761 | "**A new command is patch-level under item 201**", so 1.9.1 carried `tapectl setup`. | Precedent for D.6. |
| 234 | 2026-11-09 | 2764-2766 | The Heir Kit names the release's static binary and its sha256, and copies it in when at hand. | The asset's name and URL are in the binary (`src/crypto/escrow_kit.rs:168-174`). |
| 268 | 2026-11-16 | 3034-3038 | A fix is "a new release and never a re-pushed tag (#546)"; "Tagging publishes a release binary". | B.3: no `--clobber`. |
| 322, 328 | 2026-11-30, 12-01 | 4298-4303, 4505-4512 | The tags are annotated and pushed once; the Release workflow's output is recorded with its sha256 and `--version` line. | The record of a release names each asset's sha256. |
| 324 | 2026-11-30 | 4355-4358 | "A 2.0.1 that no production host installs would be no release under item 201's rule". | A version exists to be installed on a production host. |
| 339 (RV-1) | 2026-12-08 | 4852-4861 | The release asset: the C is built at a baseline x86-64 target; the asset is proven "by opening a catalog on a CPU without AVX"; `key escrow-kit --static-binary` checks a candidate the same way; "Until an asset is shown to run on home2, the handoff does not add `--static-binary` to home2's kit". | Every shipped binary, the one inside a `.deb` included, goes through `prove-static-asset.sh`. home2's CPUs have no AVX. |
| 340 | 2026-12-09 | 4893-4896 | "The release workflow proves the static asset on a CPU without AVX before it attaches it." "The static build goes into home2's kit only once it has opened a catalog on home2." | As above. |
| 361 | 2026-12-19 | 5649-5651 | The tag checklist: `Cargo.toml`, `docs/releases/<version>.md`; "`first-run.sh --upgrade` refuses a tag without notes". | The notes file is a release artifact the upgrade reads. |

### D.5 Tool floors

| Item | Date | Lines | The ruling | Constraint |
|---|---|---|---|---|
| 107 | 2026-10-19 | 1814-1815 | File 1 may link age's release page "for the `age` tool, which Debian 10 does not package". | No `Depends: age` on home2. |
| 184 | 2026-10-27 | 2375-2379 | RESTORE.sh's tests run under Ubuntu 26.04's uutils coreutils as part of the chain. | A script the package ships and runs as another user must also hold under uutils (#617, `tests/script_access_checks.rs`). |
| 273 | 2026-11-16 | 3090-3095, 3111-3113, 3117-3118 | "Do not lower standards to home2 current toolchain." Debian 13 and Ubuntu 24.04/26.04 ship tar 1.35; Debian 11/12 and Ubuntu 22.04 ship 1.34; **Ubuntu 20.04 and home2's Debian 10 ship 1.30**. It "concerns the host that writes"; the heir's readers stay wide. | The package is not bent to fit Debian 10; home2 is brought up. |
| 274 | 2026-11-16 | 3144-3150, 3175-3180 | The writer's floor, GNU tar 1.35 **built with ACL support**, binds every host that writes; "The version is the early refusal. The proof … is tapectl's own check of the stream". A 1.35 built without libacl writes no ACL record at all. | `Depends: tar (>= 1.35)` is not the proof; the binary's probe stays the check. |
| 275 | 2026-11-16 | 3151-3155 | home2's tar is built from the upstream release into `/usr/local`, "and the system's tar is left as it is". | `[tar] binary` must be able to name `/usr/local/bin/tar` (`contrib/hosts/home2.profile:102`); the package may not replace the system tar. |
| 286 | 2026-11-17 | 3347-3349 | tapectl compresses in-process with libraries built into the static binary. | No decompressor is a write-side dependency. |
| 332 | 2026-12-04 | 4598-4609 | Log pages are read with `sg_raw`; `sg_logs` keeps the offline decode. | `sg3-utils` stays a hard dependency. |
| 336 | 2026-12-07 | 4747-4754 | "Stock Ubuntu 26.04 and Debian trixie ship age 1.2.1, which cannot read the post-quantum stanza. Item 273 applies"; the Heir Kit carries pinned upstream static `age` and `age-keygen` with their sha256. | **No current distribution package satisfies `age (>= 1.3)`.** The pinned v1.3.2 (`src/crypto/heir_age.rs`; the same pin in `scripts/first-run.sh:1772-1776`, held equal by a test) has to come from the package, a bundled copy, or a fetch-and-verify step. |
| 338 | 2026-12-08 | 4788-4792 | The 2.2.0 chain's one red leg: step 12 put the floor tar's directory first on `PATH`, which "brought Ubuntu's age 1.2.1 ahead of the 1.3.2 step 2 checked"; the fix runs the rehearsal's `tar`, `age` and `age-keygen` "through links to the ones checked". | Where the tools are found matters as much as their versions; a rehearsal uses the exact ones that were checked. |
| 341 (OPS-3) | 2026-12-09 | 4905-4907 | Every Layout 3 test tool is checked and installed by step 2 (`tests/first_run_step2_tools.rs`). | Step 2's apt list today: `tar mt-st sg3-utils acl attr gzip xz-utils zstd python3 lsscsi` (`scripts/first-run.sh:1737`). `python3` is there for the scripts, `mtx` only for the lifecycle suite (`contrib/hosts/home2-prep.sh:19`). |

### D.6 Rulings that the 2.6.0 design must amend by a new item (my reading; **inferred**)

1. **Item 6 of 2026-09-24, and items 192, 227, 228 and 229** name first-run.sh as the entry
   point, as the upgrade's owner and as home2's path, and say `setup` prints root work and
   never does it. Each needs an amending item; ADR-0018's second and third paragraphs
   (`docs/adr/0018-the-host-and-releases.md:36-56`) restate them and are "not edited" either.
2. **Item 201 makes this a patch release as described.** No on-tape byte names the installer
   (`src/volume/heir/` has no hit for `first-run`, `tapectl-op`, `/usr/local` or
   `/etc/tapectl`), scripts alone are no release, and a new command is patch-level (item
   232). The number 2.6.0 follows only if a command or flag spelling is **removed** in the
   binary, or if the owner rules the number.
3. **Item 371 Q4** ("no review round and no feature until the drill's result", ADR12:6109)
   and **item 319** ("After `v2.0.0`, no new capability is built without a ruling that names
   the unit, the collection or the decision that needs it", ADR12:4275-4278) both stand in
   the ADR. The instruction to build 2.6.0 before the drill is not recorded there; the ADR's
   last item is 371. It needs its own item, as item 333 lifted the freeze for #601 alone.
4. **Item 371 Q8** already places "`setup` waits for the escrow secret" and "a test of the
   static program" in 2.5.1 (ADR12:6116-6117).
5. **Items 62 and 213** make root beside a pointer a refusal, and today's `setup` refuses
   euid 0 and refuses a home the pointer chose (`src/setup.rs:332-350`;
   `tests/setup.rs:905`). A system mode inverts three behaviours that tests hold.

---

## E. The format of `docs/design/v3-implementation-plan.md` (2,966 lines)

**The head (`:1-31`).** A title; one paragraph saying who the plan is for ("implementing
agents that were **not** part of the design sessions", "A worker's job is execution. It is
never redesign.", `:3-6`); a bold **Status** paragraph with a date and whether a go has been
given (`:8-13`); a table of the stages with five columns, `Stage | What | Lands on | Owner |
Worker-ready as written?` (`:18-27`); and one sentence that defines a task entry:

> A task is named `T<stage>.<n>`. Each task states its **owner**, what it **depends** on, the
> **issues and items** it carries out, what to **read**, its **fence** (the files it may
> change), its **steps**, its **traps**, how to **verify** it, and when it is **done**.
> (`:29-31`)

**Six numbered preamble sections, shared by every task:**

1. `## 1. Read these first` (`:35-59`): the reading order for a worker ("This file's sections
   1 to 6, then the task's own entry. Do not read the other tasks."), a table of which texts
   are normative per stage, and the authority order with the instruction to "**stop and
   report the question**" on a conflict.
2. `## 2. Who does what` (`:61-74`): Worker, Coordinator, Operator, CTO, one bullet each.
3. `## 3. Branches and how the suite stays green` (`:76-103`): where each stage lands, the
   worker branch and worktree naming, the rule that `cargo test --no-fail-fast` is green at
   every commit, how a pending test is marked (`#[ignore = "L3-pending T4.<n>: …"]`), and who
   runs the tape chain.
4. `## 4. Rules for every task` (`:105-146`): the hard rules (debug builds only, the build
   lock, what to run before every commit, never touch a device or a pin, never edit the ADRs,
   touch only the fence) and the **report format** a worker returns.
5. `## 5. What must stay true (a breach stops the line)` (`:148-191`): thirteen numbered
   invariants.
6. `## 6. Commands` (`:193-212`): one shell block of the exact commands.

**A stage** is a `## S<n>. Stage <n>: <title>` heading followed by a bold header line, for
example `**Starts when:** … **Lands on:** … **Normative:** …` (`:894-895`, `:1141-1143`), or
`**Starts when:** … **Owner:** …` for a stage with no worker tasks (`:2747-2750`). Under it
come, as needed: a "what this stage is" paragraph; a table of rulings that settle what the
issues left open (`Issue | Ruled | Item`, `:908-916`); a **wave table** that gives each task
the files only it may change in its wave (`Wave | Task | Issues | The files only this task
may change in its wave`, `:923-931`); and what the coordinator does after each wave
(`:937-939`). Stage 0 has a gate table instead (`Task | Gates | Owner`, `:223-231`) and the
rule that its product is a dated note under `docs/research/` (`:233-234`).

**A task** is a `### T<stage>.<n> <title> (#issues)` heading and bold-labelled fields. The
full set, not all present in every task:

| Field | Meaning | Example |
|---|---|---|
| `**Owner:**` | worker, coordinator, operator, or "worker edits; the coordinator proves" | `:1320-1321` |
| `**Depends:**` | tasks that must have landed | `:1321` |
| `**Carries out:**` | the issues and ADR items | `:1321` |
| `**Read:**` | the exact texts and sections to read | `:1322-1323` |
| `**Fence:**` | the files the task may change | `:1325-1327` |
| `**Goal:**` or `**Build:**` | what is to exist at the end, in prose | `:445-449`, `:2151-2157` |
| `**Steps:**` | numbered steps | `:1329-1340` |
| `**Traps:**` | what not to do, and what will mislead | `:1342-1345` |
| `**Decision rule, fixed before the measurement:**` | for a measuring task, what counts as a pass | `:473-478` |
| `**Verify:**` | how to check it (named in the head; many tasks fold it into "Done when") | `:29-31` |
| `**Done when:**` | the acceptance, stated so a reviewer can check it | `:1347-1348` |

Later, shorter tasks collapse to a paragraph with `**Owner:**`, `**Fence:**` and `**Done
when:**` only (T5.4 at `:2619-2629`). Stage 6 and 7 entries are prose and numbered lists
owned by the coordinator, the operator and the CTO (`:2797-2850`).

**The tail.** `## Appendix A. Where every issue, item and rule goes` (`:2853-`): tables that
map every issue and every ruled item to its tasks, with the rule "A task is done only when
the issue's criteria it carries are met" (`:2855-2856`). `## Appendix B. What waits on the
CTO` (`:2949-2966`): a numbered list of every go and every question that stops a task.

**One short task entry, quoted whole** (`:1094-1115`):

```text
### T2.6 The escrow key is parsed, and a release is never replaced (#533, #546)

**Read:** ADR-0005; ADR-0012 item 268 ("never a re-pushed tag"); `.github/workflows/release.yml`.

1. **#533.** An escrow public key is parsed as an age recipient before it is stored
   (`read_or_parse_public_key`, `read_public_key`). The change is in `src/crypto/keys.rs`
   alone, which covers `init --escrow-public-key`, `key import --escrow` and `setup`.
2. **#546.** `release.yml` uploads without `--clobber` and fails when the release already
   has the asset. `docs/development.md` gets the rule: a tag is never pushed twice; a fix is
   a new release.

**Traps:**
- Test fixtures store fake recipients (`age1fake...`) straight into the database. They do
  not pass through the parser and need no change. If a test does pass a fake key through
  the parser, give it a real generated recipient.
- The tests that pass an escrow key through `init`, `setup` or `key import`
  (`tests/setup.rs`, `tests/cli_smoke.rs`, `tests/adopt_key.rs`, `tests/first_run_adopt.rs`)
  were checked on `dc7e7605`: each passes a generated recipient, so none of them breaks.
- Do not run the workflow. Do not create a tag. The change is read, not executed.

**Done when:** a string that starts `age1` and is not a recipient is refused at all three
entries, shown by tests; the workflow change is one reviewed hunk.
```

(T2.6's owner and fence are in its stage's wave table, `:930`. T3.4, `:1318-1348`, is the
fullest example of a `scripts/` task with every field, and is the closest precedent for
2.6.0's work: "worker edits; **the coordinator proves** (a `scripts/` change is proven only
by the whole chain)".)

Habits of the plan worth copying: every inventory names the commit it was taken on
("checked against every cited file on `dc7e7605`", `:919-920`; "Line numbers are leads",
`:1155`); a script task's traps say "Do not run any of these scripts" (`:1343`); a fence
names tests "where they pin a removed text" and asks for each changed pin to be listed
(`:1326-1327`, `:1344-1345`); "Done when" names what the coordinator must run on mhvtl to
prove it (`:1347-1348`, `:2645-2647`).

---

## F. Must not be lost

Each line is a behaviour a test or a ruling guarantees today about installation, upgrade or
the installed host. "T:" is a test, "R:" a ruling.

**Consent and the escrow identity**

1. An unattended run never mints an escrow identity unless a flag on the command line asks;
   the flag is never read from a file. R: items 188, 320. T: `first_run_adopt.rs:325`,
   `setup.rs:498`; a profile that sets `MINT_ESCROW` is refused by name (`first-run.sh:175`).
2. Enter at "mint a new escrow identity" means no, after a paper-ready note. R: item 365 Q22.
3. After the escrow secret is shown, the install waits for the word `written`, and a run
   stopped there is asked again by the next run, whatever step it starts at. R: item 370
   FR-2, item 371. T: `first_run_pq.rs:298`, `:358`, `:596`.
4. An adopted escrow public key prints no secret; a bad or X25519 key is refused before
   anything is made. T: `setup.rs:542`, `:579`; `first_run_pq.rs:522`; `first_run_adopt.rs:283`.
5. The escrow public key never lives in the repository or the tagged tree. R: item 50.
6. A secret key given where a key file belongs is refused and never repeated. R: item 371.
   T: `tests/secret_as_a_path.rs`.
7. Erasing a cartridge is never a default: the rehearsal needs the serial typed or
   `--barcode`; `--erase-label` is a flag only, never a profile value. R: item 51, #469.
   T: `first_run_volume_state.rs:1198`; the script at `first-run.sh:111-114`, `:2605`.
8. An unattended run never accepts a step that drops configuration. R: item 189.
   T: `first_run_adopt.rs:372`.

**The home and the pointer**

9. Resolution order: `--home`, `TAPECTL_HOME`, the account's own `~/.tapectl`, then the
   pointer. T: `home_pointer.rs:85`, `:109`, `:120`.
10. A pointer that names a missing home is a named error, never a fresh home.
    T: `home_pointer.rs:159`.
11. As root beside a pointer, a command that does not name its home is refused and nothing is
    made in `/root`; `host check`, `completions`, `--version`, `--help` are exempt.
    R: items 62, 213. T: `home_pointer.rs:198`, `src/startup.rs` unit test.
12. `status` and `config check` name the home and the rule that chose it; "not initialized"
    offers `init` only without a pointer. R: item 213. T: `home_pointer.rs:251`, `:388`.
13. The installed home may live anywhere (home2: `/srv/archive_meta/tapectl/home`); every
    command, the units and the wrapper get the same home. R: item 197.
    T: `first_run_profile.rs:974`, `:1284`.
14. A `~/.tapectl` beside the installed home is refused. R: item 197.
    T: `scheduled_backup.rs:837`.
15. A relative home, staging or backup path is refused before step 1.
    T: `first_run_profile.rs:1115`, `:1137`; `scheduled_backup.rs:437`.
16. The home is never made under a missing parent, and a missing service-account home is
    refused, so an unmounted disk never gets a second home on `/`. R: item 363 Q112.
    T: `first_run_profile.rs:2008`, `:2029`, `:2075`, `:1365`.
17. A throwaway `--home` never aims or removes the host's pointer and installs no host-wide
    timers. T: `first_run_upgrade_records.rs:82`; `first_run_profile.rs:1284`.
18. `init` and `setup` refuse a home with key files and no catalog. R: item 370.
    T: `home_pointer.rs:524`.
19. `setup` (user mode) refuses a home the pointer chose, and makes nothing there.
    T: `setup.rs:905`.
20. A staging parent the account cannot traverse is named with the `setfacl` remedy; no
    `chown` is offered. R: item 199. T: `first_run_profile.rs:316`.
21. An ops group opens `status` and the logs and nothing else in the home. R: item 18, #393.
    T: `ops_group.rs:49`, `first_run_profile.rs:1776`.

**The host's answers**

22. A host remembers the answers it was installed with, and a later run with none refuses
    and names them; `none` is an explicit choice. R: item 187. T: `first_run_profile.rs:97`,
    `:1915`.
23. An answers file may set only documented names; a typo is refused by name.
    T: `first_run_profile.rs:187`, `:220`.
24. Every run's first log line records its arguments, the answers file and the commit.
    R: item 187.
25. `post_warning_bytes` is set from the host's answer and never replaced; without it the
    run says once what is lost. R: item 200. T: `first_run_profile.rs:442`, `:514`, `:1498`.
26. Staging jobs, the verify interval, the contender list, `[tar] binary`, the ops group and
    the two places are written through `config set`, not by appending text. R: items 53, 55,
    66, 347 (U11). T: `first_run_profile.rs:1439`, `:1028`; `config_edit.rs:943`.
27. A fresh install configures no collection; collections are added with `collection add`.
    R: items 204, 206. T: `first_run_profile.rs:1543`.
28. The drive is registered by its by-id path and its generation comes from the drive's
    INQUIRY product id, never from the loaded cartridge. R: ADR-0010, item 219.
    T: `first_run_drive_generation.rs` (4), `lto_profile.rs:164`.
29. An existing keypair can be adopted for the operator and each tenant; a missing key file
    stops the step before anything is created. R: item 42. T: `first_run_adopt.rs:159`, `:220`.

**Tools**

30. GNU tar ≥ 1.35 with ACL support is checked and never installed or replaced; below the
    floor, setup stops before it makes a home. R: items 274, 275.
    T: `setup.rs:1239`, `:1264`, `:1287`.
31. age and age-keygen ≥ 1.3 are required; when older, the **pinned** v1.3.2 is installed by
    sha256, never the distribution's package. R: items 336, 338. T: `first_run_pq.rs:233`,
    `:269`; `src/setup.rs` `age_1_2_1_is_refused…`; the pin held equal by
    `src/crypto/heir_age.rs:372`.
32. Every tool the test suite needs is checked and installed by the install step.
    R: item 341 OPS-3. T: `first_run_step2_tools.rs:47`, `:92`.
33. Asking whether another user can read, write or execute a path never goes through the
    external `test` under `sudo -u`. R: #617. T: `script_access_checks.rs:85`, `:101`.

**The units, the wrapper, the lock**

34. The audit unit has `PrivateDevices=true`; the poll unit may open `/dev/sg*` only.
    R: item 29 of 2026-10-07. T: `scheduled_drive_poll.rs:150`.
35. The backup runs daily and keeps N; a missing backup directory is refused, not made; a
    failed `db fsck` prunes nothing; exit 75 (busy) is success for the unit and prunes
    nothing. T: `scheduled_backup.rs:99`, `:123`, `:202`, `:226`, `:240`, `:291`.
36. The backup directory is on another disk: a path inside the home is refused, the same
    disk under two filesystems is warned, a re-run without `--backup-dir` never moves the
    installed one. R: item 5 of 2026-09-24, #502. T: `scheduled_backup.rs:437`, `:601`,
    `:721`, `:750`.
37. An existing backup directory that is not the service user's at 0700 is refused, and so
    is one under a missing parent. T: `scheduled_backup.rs:631`, `:686`.
38. A quote, `%`, `&`, backslash, `$`, backtick or `|` in a path or value that is baked into
    a unit or the wrapper is refused before anything is rendered, with the reason. R: items
    360 to 363. T: `scheduled_backup.rs:318`, `:330`, `:401`, `:463`; `first_run_profile.rs:1137`.
39. A reinstall names each `Environment=` line it would drop; a person's settings live in a
    drop-in a reinstall leaves alone. R: item 191. T: `scheduled_backup.rs:783`.
40. A re-run of `setup` replaces a unit only when its bytes are exactly what an earlier
    version wrote; a unit edited by hand stays. R: items 350 Q46, 365 Q14. T: `setup.rs:991`,
    `:1037`, `:1096`, `:1149`.
41. The audit wrapper treats only exit 2 as violations, 70 as the audit's own error, any
    other code as no verdict; the warnings check stays red until the audit is clean.
    R: #408, item 371 Q6. T: `scheduled_audit.rs` (4).
42. The poll wrapper: 0 pings success, 1 fails, 75 sends nothing.
    T: `scheduled_drive_poll.rs:86`, `:109`, `:119`.
43. Tape commands run at raised priority by raising as root and dropping to the service
    user, with no limits.d grant and no new sudoers line; when the raise cannot be had the
    command still runs, at normal priority, and says so. R: items 58, 196.
    T: `check-tapectl-op.sh` (raised, plain, parity, fallback, off), fr414's per-phase sampler.
44. A raised command runs as the same user with the same `HOME`, `USER`, `LOGNAME` and
    supplementary groups as the plain form. T: `check-tapectl-op.sh:19-22`.
45. A volume label that equals a tape subcommand's name does not raise a command.
    T: `check-tapectl-op.sh:14-18`.
46. Every tape subcommand the wrapper names exists in the binary, and the only global
    options that take a value are `--config` and `--home`. R: item 209.
    T: `check-tapectl-op.sh:32-35`.
47. Bash completion and man pages are installed, for the wrapper too. R: item 211.
    T: `install_completions.rs:91`, `:122`.
48. The tape lock is `/run/tapectl/tape.lock`, in a directory that is the operator's, 0700,
    not a link, made at boot by a tmpfiles rule that the install lays down before anything
    takes the lock. R: item 333. T: `script_tape_lock.rs` (13).
49. No notification is built in; the wrappers' optional ping stays. R: item 250.
    T: `scheduled_reporting.rs` (6) holds the command-line contract a reporting tool reads.

**The rehearsal and the first copy**

50. A rehearsal on a test cartridge, with the installed binary, precedes the first
    production write, and again after any binary change; its marker is per binary hash, and
    an unattended run refuses to write without it. R: item 7 of 2026-09-23, item 3 of
    2026-09-30. Script: `first-run.sh:2609`, `:2659-2666`. T: fr414 phase A.
51. The rehearsal refuses a cartridge this catalog knows, and refuses when the catalog
    cannot say. R: item 192. T: `first_run_profile.rs:898`, `:931`; upgrade harness U1.
52. The rehearsal stops an active drive-poll timer and starts it again however the step
    ends; it waits for a running poll and leaves an inactive timer alone. R: item 190.
    T: `first_run_profile.rs:662`, `:686`, `:703`; upgrade harness U1, U2.
53. The rehearsal refuses a drive that is not ready before it asks for the serial.
    T: `first_run_profile.rs:734`, `:777`.
54. The rehearsal uses the exact `tar`, `age` and `age-keygen` the tool check accepted.
    R: item 338.
55. The first copy is written once with `--full-confirm`, and that readback is the tape's
    first full verify. R: item 218. T: `first_run_volume_state.rs:663`; fr414 C, E.
56. A first copy interrupted mid-tape is resumed on re-entry and finished (the resume's full
    confirm, the shelf move, the audit, the kit); a third entry reads nothing.
    R: #414. T: `first_run_volume_state.rs:93`, `:418`, `:829`, `:885`, `:1138`; fr414 B, C, D.
57. `volume init`'s refusals are routed by their exact words: only a sealed volume and a
    volume of another layout go to `cartridge erase`; this catalog's own sealed volume is
    ejected, never erased. R: items 51, 216, 341 OPS-1. T: `first_run_refusal_phrases.rs`
    (9), `first_run_volume_state.rs:1198`; fr414 E0.
58. A sealed label is never offered as the next copy's label. R: item 370 FR-1.
    T: `first_run_volume_state.rs:945`.
59. Every scripted `volume write` and `volume resume` passes `--yes`. R: items 346, 347 Q24.
    T: `scripts_answer_the_host_question.rs:86`.
60. A Heir Kit that fails stops the copy step and names the command that finishes it; the
    kit step refuses a directory it must not chown. T: `first_run_volume_state.rs:1080`;
    `first_run_upgrade_records.rs:320`.
61. Staging after the copy is released by the library's rule, unit by unit. R: items 63, 217.

**Upgrade**

62. The upgrade backs up the catalog with the **old** binary and checks the copy, before
    anything is replaced; a reused backup states its age and is not reused past a bound.
    R: item 192. T: `first_run_upgrade_records.rs:51`; upgrade harness A.
63. The old binary is kept beside the new one; the steps that replace the binary or migrate
    the catalog refuse without the backup record and the kept binary.
    T: `first_run_upgrade_records.rs:29`; upgrade harness A.
64. The upgrade refuses while any tapectl runs, while a unit is active, and while a write
    session is interrupted, before it backs anything up. R: item 3 of 2026-09-30.
    T: `first_run_upgrade_records.rs:402`; script `first-run.sh:1250-1255`, `:1355-1358`.
65. The upgrade refuses a 2.0 or 2.1 home by name, a release before 2.0.0, a downgrade past
    a migration, and a version already installed with no record of an upgrade. R: items 258(c),
    337. T: `first_run_pq.rs:166`, `:205`; `first_run_profile.rs:1263`; upgrade harness R.
66. The upgrade is resumable: a step already done is checked, not done twice.
    T: upgrade harness U2 (`upgrade-mhvtl.sh:39-42`).
67. The upgrade installs only an exact build of the release: an annotated `vX.Y.Z` tag, a
    clean tree, `Cargo.toml` at that version, release notes present; the installed binary's
    `--version` must name the tag. Script: `first-run.sh:1207`, `:1272-1286`.
68. The upgrade re-installs the units and wrapper and fails when that installed nothing.
    R: item 359. T: `first_run_upgrade_records.rs:174`.
69. The upgrade pauses at each newer release's "Upgrading" notes. R: item 192.
70. The upgrade runs the rehearsal on the new binary and regenerates the Heir Kit, whose
    copy of tapectl is checked against the installed one. R: items 192, 205.
    T: `first_run_upgrade_records.rs:196`; upgrade harness U2.
71. The upgrade says what the backup service did when it starts it once (a copy, exit 75,
    or nothing appeared). T: `first_run_upgrade_records.rs:67`; upgrade harness S.
72. The tidy lists what earlier runs left and removes a group only on a typed word; an
    unattended run never removes. T: `first_run_upgrade_records.rs:212`; upgrade harness U3.
73. The rollback is printed, works as printed, and names putting the old release's wrappers
    back. R: items 192, 330. T: `first_run_upgrade_records.rs:130`; upgrade harness U3
    (the wrappers' half is recorded uncovered).
74. An upgrade from the previous release tag is proven on mhvtl in every release chain.
    R: items 323, 343, 346.

**Release**

75. One release build per tag, by CI; the asset is static, names the tag in `--version`, and
    is not built from a dirty tree. R: item 230. `release.yml:59-103`.
76. The asset opens a catalog on a CPU without AVX, with a control that must die.
    R: item 339 RV-1. `ci.yml:176-214`, `release.yml:105-118`.
77. A release is never replaced: no `--clobber`, a tag is pushed once. R: item 268, #546.
78. The asset's name `tapectl-<X.Y.Z>-x86_64-linux-musl` and its `SHA256SUMS` are what the
    Heir Kit's sheet and the quick start name. R: item 234. `src/crypto/escrow_kit.rs:168-174`;
    `docs/quick-start.md:16-29`.
79. The three commands File 1 prints, and the commands the kit's sheet names, parse for
    good. R: item 203. T: `tests/frozen_spellings.rs` (5).
80. What reaches the tape is the package version alone, never the build identity.
    R: item 1 of 2026-09-24. T: `src/build_info.rs:117-127`.
81. The user-mode `tapectl setup` keeps working as it does: no service user, no pointer,
    user timers, a root block that is printed. R: item 229. T: `tests/setup.rs` (32).

---

## G. What I could not determine

- **What is on home2 now.** No ssh. The handoff says the fresh start on v2.5.0 is under way;
  whether a production home already exists there (which decides between a fresh start and a
  migration of paths for 2.6.0) is not in the repository.
- **Whether a 2.6.0 ruling is recorded anywhere.** ADR12 ends at item 371 (2026-12-25). I
  found no item, issue reference or design note for packaging, a `.deb` or a system-mode
  setup in the tree.
- **Throughput of the static musl build against a host-built glibc release.** home2's
  production binary today is built on the host by step 3 (`scripts/first-run.sh:1814-1826`);
  the static asset is tested by `--version` and one `init` in CI, and by the one real-drive
  run of 2026-12-26 (`docs/runs/2026-12-26-2.5.0-real-drive.md:8-12`). The only musl
  measurement I found is hashing speed (`docs/research/2026-10-20-write-shaping.md:398`).
  No allocator or staging comparison is recorded.
- **Exactly which `scheduled_backup.rs` tests go through the installer** (I split them 5 and
  14 by name and header, without reading each body).
- **Whether the CI runner's image has `python3` by default** for `first_run_tty.py` and
  `check-docs.py`; the workflow does not install it and the jobs pass, so it does
  **(inferred)**.
- **The current state of the release chain's driver.** No chain script is in `scripts/`; the
  chain is prose (B.3). If a private driver exists outside the repository, I did not see it.
