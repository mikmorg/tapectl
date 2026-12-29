//! `tapectl config` command bodies (issue #112).
//!
//! Moved out of `main.rs` for the same reason as [`crate::cli::db`]:
//! integration tests import `tapectl::` and cannot reach the binary, so
//! anything inlined in `main.rs` is untestable from there.
//!
//! `config set`/`add`/`remove` (issue #143) rewrite config.toml by design,
//! through [`crate::config_edit`], which checks the edited file before it
//! is written. Everything else here only reads.
//!
//! Every `config check` scan below (shadowing, decorative keys,
//! unknown `[defaults]` keys, unsupported compression, and the
//! tar/staging/tape depth checks) is ADVISORY — it advises, never rewrites
//! operator-owned files, and never touches the exit code. That contract is load-bearing
//! (ADR-0004 and the #50/#92 "surface, do not delete" precedent); preserve
//! it.
//!
//! `Check`'s own exit code is a SEPARATE thing from that contract (issue
//! #173): it mirrors `Config::load`'s verdict exactly — 0 when the config
//! loads, [`crate::error::EXIT_ERROR`] with the full problem list otherwise
//! — because "does this config load at all" is not a policy opinion the way
//! the scans above are, it is the same fact every other command's startup
//! already treats as fatal. `Check` is the one command allowed to survive
//! that fact long enough to report it in full; see
//! [`crate::policy::lenient_config`] for how.
//!
//! The one addition (issue #479): a config that LOADS but breaks the slice
//! cap (`slice_size` too large for `post_warning_bytes`) is reported as an
//! `error:` line and also exits non-zero, though every other command loads
//! and runs it. The check lives here, in `config check`'s own report path,
//! and in `config set` and `stage create`, never in `Config::load`: a
//! staging setting must not block a restore.

use rusqlite::Connection;

use crate::cli::{ConfigCommands, Globals};
use crate::config::TapectlPaths;
use crate::error::{Result, EXIT_ERROR, EXIT_SUCCESS};

pub fn run(
    conn: &Connection,
    paths: &TapectlPaths,
    command: &ConfigCommands,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output, ..
    } = globals;
    match command {
        ConfigCommands::Show => {
            let toml_str = std::fs::read_to_string(&paths.config_file)?;
            if json_output {
                let val: toml::Value = toml_str
                    .parse()
                    .unwrap_or(toml::Value::String(toml_str.clone()));
                crate::render::print_json(&serde_json::json!(val));
            } else {
                print!("{toml_str}");
            }
            Ok(EXIT_SUCCESS)
        }
        ConfigCommands::Check => run_check(conn, paths, None, json_output),
        ConfigCommands::Get { key } => {
            run_get(paths, key, json_output)?;
            Ok(EXIT_SUCCESS)
        }
        ConfigCommands::Set { .. } | ConfigCommands::Add { .. } | ConfigCommands::Remove { .. } => {
            // `main.rs` dispatches these to `run_edit` before the strict
            // load (#143); reaching here means a caller skipped that.
            run_edit(paths, command, globals)?;
            Ok(EXIT_SUCCESS)
        }
    }
}

/// `config set` / `add` / `remove` (issue #143): plan the edit with
/// [`crate::config_edit::plan`] — which refuses, naming every problem and
/// writing nothing, an edit whose result would not load — then replace the
/// file atomically. `--dry-run` plans (and so refuses) exactly as the real
/// run does, and writes nothing.
pub fn run_edit(paths: &TapectlPaths, command: &ConfigCommands, globals: Globals) -> Result<()> {
    use crate::config_edit::Edit;
    let edit = match command {
        ConfigCommands::Set { key, value } => Edit::Set {
            key: key.clone(),
            value: value.clone(),
        },
        ConfigCommands::Add { key, values } => Edit::Add {
            key: key.clone(),
            values: values.clone(),
        },
        ConfigCommands::Remove { key, values } => Edit::Remove {
            key: key.clone(),
            values: values.clone(),
        },
        ConfigCommands::Show | ConfigCommands::Check | ConfigCommands::Get { .. } => {
            unreachable!("run_edit is only called for set/add/remove")
        }
    };
    let file = &paths.config_file;
    let original = std::fs::read_to_string(file)?;
    let planned = crate::config_edit::plan(&original, file, &edit)?;
    apply_planned(file, &original, &planned, globals)
}

/// `config get KEY` (ADR-0012 item 214): the value in force and where it
/// comes from, through [`crate::config_edit::get`]. Reads only.
fn run_get(paths: &TapectlPaths, key: &str, json_output: bool) -> Result<()> {
    let original = std::fs::read_to_string(&paths.config_file)?;
    let effective = crate::config::Config::load(&paths.config_file)?.settle_on(paths);
    let got = crate::config_edit::get(&original, &effective, key)?;
    if json_output {
        crate::render::print_json(&serde_json::json!({
            "key": got.key,
            "value": got.value,
            "source": got.source.word(),
        }));
    } else {
        println!("{}", describe_got(&got, &paths.config_file));
    }
    Ok(())
}

/// `config get`'s line: the key and its value as config.toml writes it,
/// then where it comes from, as a TOML comment (`defaults.slice_size =
/// "1G"  # default`), so the line can be pasted into the file.
pub(crate) fn describe_got(got: &crate::config_edit::Got, file: &std::path::Path) -> String {
    use crate::config_edit::Source;
    let source = match &got.source {
        Source::File => format!("set in {}", file.display()),
        Source::Default => "default".to_string(),
        Source::Derived(how) => format!("derived {how}"),
    };
    match &got.value {
        Some(v) => format!(
            "{} = {}  # {source}",
            got.key,
            crate::config_edit::toml_text_of(v)
        ),
        None => format!("{} is not set  # {source}", got.key),
    }
}

/// Write (unless `dry_run`) and report a planned edit.
fn apply_planned(
    file: &std::path::Path,
    original: &str,
    planned: &crate::config_edit::Planned,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    for w in &planned.warnings {
        eprintln!("{w}");
    }
    if planned.changed && !dry_run {
        crate::config_edit::replace_file(file, original, &planned.new_text)?;
    }
    if json_output {
        let mut obj = planned.json.clone();
        obj["file"] = serde_json::json!(file.display().to_string());
        obj["changed"] = serde_json::json!(planned.changed);
        if dry_run {
            obj["dry_run"] = serde_json::json!(true);
        }
        if !planned.remaining_problems.is_empty() {
            obj["remaining_problems"] = serde_json::json!(planned.remaining_problems);
        }
        crate::render::print_json(&obj);
    } else if !planned.changed {
        println!(
            "no change: {} already says so ({})",
            file.display(),
            planned.summary
        );
    } else if dry_run {
        println!(
            "would {} in {} (DRY RUN — no changes made)",
            planned.summary,
            file.display()
        );
    } else {
        println!("{} in {}", planned.summary, file.display());
    }
    if !planned.remaining_problems.is_empty() {
        eprintln!(
            "warning: {} still does not load — `tapectl config check` lists it all:",
            file.display()
        );
        for p in &planned.remaining_problems {
            eprintln!("  - {p}");
        }
    }
    Ok(())
}

/// `config check` as `main` runs it: the home it checks is named, with the
/// rule that chose it (ADR-0012 item 213).
pub fn check(
    conn: &Connection,
    startup: &crate::startup::Startup,
    json_output: bool,
) -> Result<i32> {
    run_check(conn, &startup.paths, Some(startup), json_output)
}

/// `config check`'s body, split out of [`run`] only for readability —
/// `Check` is by far the larger of the two arms.
///
/// Issue #173: this used to call `Config::load(...)?` up front, which meant
/// a config that could not strictly load never reached any of the code
/// below at all — `main.rs`'s own common dispatch path already loads the
/// config strictly before any subcommand runs, so the one command whose job
/// is diagnosing a broken config never saw one. `main.rs` now special-cases
/// `Commands::Config { command: ConfigCommands::Check }` to dispatch here
/// BEFORE that strict load (see its own comment; `config show` is left on
/// the normal path), and this function gets its own view of the config via
/// [`crate::policy::lenient_config::check`] instead of the strict loader.
///
/// `home`, when given, is the resolution that chose `paths`; the human form
/// names it after the verdict (item 213).
fn run_check(
    conn: &Connection,
    paths: &TapectlPaths,
    home: Option<&crate::startup::Startup>,
    json_output: bool,
) -> Result<i32> {
    // A catalog where a layout at fault only guesses at the archive is not
    // this archive's to ask, and `conn` is not on it.
    let has_catalog = paths.db_file.exists() && home.is_none_or(|h| h.require_layout().is_ok());
    let toml_str = std::fs::read_to_string(&paths.config_file)?;
    let mut report = crate::policy::lenient_config::check(&toml_str, &paths.config_file);
    // A best-effort `Config`, present whenever the lenient parse could
    // build one at all (always, when `report.valid`; sometimes, when it
    // isn't — e.g. an unknown key stripped cleanly but a bad `compression`
    // value remains). Every advisory scan below that needs a `Config`
    // simply has nothing to run against when this is `None`; `report.problems`
    // already says why.
    //
    // Issue #431: a backend without `device_sg` is shown with the node the
    // kernel derives for it. A config that loads has been through that
    // already; the lenient parse of one that does not never was, so it is
    // done here (idempotent) and the checks below read the same thing every
    // other command would.
    let mut best_effort = report.best_effort.take().map(|cfg| cfg.settle_on(paths));
    if let Some(cfg) = best_effort.as_mut() {
        cfg.fill_derived_sg_nodes();
    }
    let loaded = best_effort.as_ref();
    // Review 15 SC3-2: the catalog's archive sets are held to the slice cap
    // as the file's tables are; `stage create` resolves the row.
    if let (Some(cfg), true) = (loaded, has_catalog) {
        report
            .slice_cap_problems
            .extend(row_slice_cap_problems(conn, cfg)?);
    }
    let sg_derived = loaded
        .map(|cfg| derived_sg_nodes(&toml_str, cfg))
        .unwrap_or_default();

    // Advisory scan for pre-existing dotfiles that still shadow an
    // archive_set's policy fields (Recast of v4.0 §2.2,
    // docs/design-errata.md, issue #92). Needs only the database, not a
    // loaded Config, so it always runs.
    let shadowing_hits = if has_catalog {
        crate::policy::shadowing::scan(conn)
    } else {
        Vec::new()
    };

    // Dotfiles that cannot be READ (issue #211's residual). Since #211 an
    // unrecognised `[policy]` key is a hard `PolicyUnresolvable` for `audit`,
    // `stage create` and `unit info` — so `config check`, the command run
    // precisely to find bad configuration, must not be the one place that
    // stays silent about it. Advisory: reported, never an exit-code change.
    let unreadable_dotfiles = if has_catalog {
        crate::policy::shadowing::scan_unreadable(conn)
    } else {
        Vec::new()
    };

    // Unknown-key advisory (issue #129), scoped to `[defaults]`. Reads the
    // raw text directly, so it too always runs regardless of whether the
    // rest of the file loads. Issue #173: with every section now denying
    // unknown fields (#171), this can only ever fire on a config that ALSO
    // fails to strictly load — at which point `report.problems` already
    // names the same key via its own "unknown key: …" entries. This scan is
    // no longer reachable on a config that loads cleanly; kept for its
    // `[defaults]`-scoped wording.
    let unknown_key_hits = crate::policy::unknown_keys::scan(&toml_str);

    // Decorative-key advisory (issue #62, #92/#50 precedent; populated by
    // issue #347). Reads the `archive_sets` table too.
    let decorative_hits = match loaded {
        Some(cfg) if has_catalog => crate::policy::decorative::scan(cfg, conn),
        Some(cfg) => crate::policy::decorative::scan(cfg, &rusqlite::Connection::open_in_memory()?),
        None => Vec::new(),
    };

    // Advisory scan (issue #97): an archive_sets row whose compression is
    // not one of the algorithms tapectl carries.
    let unsupported_compression_hits = match loaded {
        Some(_) if has_catalog => crate::policy::compression_capability::scan(conn),
        _ => Vec::new(),
    };

    // Depth checks (issue #62): does the config actually work, not just
    // parse? Warnings only — never touch the exit code, never open a tape
    // device.
    // The writer's floor (ADR-0012 item 274), probed as `stage create`
    // probes it: its one file with an ACL is made in the home's work
    // directory when there is a home, else in the system's.
    let tar_check = match loaded {
        Some(cfg) => {
            // No work folder where the layout is at fault: the home is then
            // a guess (the config's own folder), and nothing is made in it.
            let settled = home.is_none_or(|h| h.layout_fault.is_none());
            let scratch = if settled && paths.home.is_dir() {
                Some(crate::staging::home_work_dir(paths, ".tar-probe-")?)
            } else {
                None
            };
            let dir = scratch
                .as_ref()
                .map(|d| d.path().to_path_buf())
                .unwrap_or_else(std::env::temp_dir);
            Some(crate::policy::depth_check::check_tar(&cfg.tar.binary, &dir))
        }
        None => None,
    };
    let staging_check =
        loaded.map(|cfg| crate::policy::depth_check::check_staging(&cfg.staging.directory));
    // Issue #140: the third staging check — is it big enough for one
    // cartridge?
    let staging_space_check = loaded.map(crate::policy::depth_check::check_staging_space);
    let tape_device_checks = loaded
        .map(crate::policy::depth_check::scan_tape_devices)
        .unwrap_or_default();

    // ADR-0010: `capacity_override` exists for virtual drives (mhvtl) and
    // test harnesses only.
    let capacity_override_hits: Vec<&str> = loaded
        .map(|cfg| {
            cfg.backends
                .lto
                .iter()
                .filter(|b| b.capacity_override.is_some())
                .map(|b| b.name.as_str())
                .collect()
        })
        .unwrap_or_default();

    // ADR-0012, 2026-09-24 amendment, item 7: the quiet-host limits in
    // force — whether the file has a `[host_check]` table, and what the
    // check will actually use. Display only; validation is `report`'s.
    let host_check = loaded.map(|cfg| (cfg.host_check.is_some(), cfg.host_check()));

    // Issue #393: what an `[ops] group` lets another account see, and what
    // is not yet set up for it. Advisory, like the scans above.
    let ops_lines = describe_ops(paths, loaded.and_then(|cfg| cfg.ops.as_ref()));

    // Issue #453: `[defaults] verify_interval_days` as the config in force
    // has it: the file's value, else the code default of 365 (ADR-0012 item
    // 75); `null` only when the config did not parse well enough to say.
    // `config show` prints the file, which names the key only when it was set
    // or written by `init`; this is the one place `--json` states the value in
    // force outright, and the human report's last line states it too.
    // ADR-0012 item 214: what a config that loads still lacks, reported at
    // exit 0 — a missing drive, a drive without its measured post-warning
    // room, a collection that cannot run.
    let notes = loaded
        .map(|cfg| check_notes(has_catalog.then_some(conn), cfg))
        .unwrap_or_default();

    // #571 / ADR-0012 item 298: the memory a restore of what this config
    // stages would hold, against what the host has now (read once, here).
    let memory_warnings = loaded
        .map(|cfg| restore_memory_warnings(cfg, crate::staging::jobs::mem_available()))
        .unwrap_or_default();

    let verify_interval_days = loaded.map(|cfg| cfg.defaults.verify_interval_days);
    let defaults_json = loaded.map(|cfg| {
        serde_json::json!({
            "verify_interval_days": cfg.defaults.verify_interval_days,
        })
    });

    if json_output {
        print_json(
            &report,
            &shadowing_hits,
            &unreadable_dotfiles,
            &decorative_hits,
            &unknown_key_hits,
            tar_check.as_ref(),
            staging_check.as_ref(),
            staging_space_check.as_ref(),
            &tape_device_checks,
            &sg_derived,
            &unsupported_compression_hits,
            &capacity_override_hits,
            host_check.as_ref(),
            &ops_lines,
            defaults_json,
            &notes,
            &memory_warnings,
            home,
        );
    } else {
        print_human(
            &report,
            &shadowing_hits,
            &unreadable_dotfiles,
            &decorative_hits,
            &unknown_key_hits,
            tar_check.as_ref(),
            staging_check.as_ref(),
            staging_space_check.as_ref(),
            &tape_device_checks,
            &sg_derived,
            &unsupported_compression_hits,
            &capacity_override_hits,
            host_check.as_ref(),
            &ops_lines,
            verify_interval_days,
            &notes,
            &memory_warnings,
            home,
        );
    }

    // 2.6.0: a file that loads and places the archive in a folder that is
    // not there. Every command but this one refuses it.
    let settled = home.is_none_or(|h| h.layout_fault.is_none());
    Ok(
        if report.valid && report.slice_cap_problems.is_empty() && settled {
            EXIT_SUCCESS
        } else {
            EXIT_ERROR
        },
    )
}

/// Issue #431: the backends of `cfg` whose `device_sg` the file does not set
/// but which now carry one — `(backend name, derived node)` — so `config
/// check` can say it was derived rather than configured. `toml_str` is the
/// file as written (a loaded `Config` cannot tell the two apart); a file
/// that does not parse as TOML names none.
fn derived_sg_nodes(toml_str: &str, cfg: &crate::config::Config) -> Vec<(String, String)> {
    let Ok(table) = toml_str.parse::<toml::Table>() else {
        return Vec::new();
    };
    let written: std::collections::HashSet<String> = table
        .get("backends")
        .and_then(|b| b.get("lto"))
        .and_then(|l| l.as_array())
        .map(|entries| {
            entries
                .iter()
                .filter(|e| e.get("device_sg").is_some())
                .filter_map(|e| e.get("name")?.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    cfg.backends
        .lto
        .iter()
        .filter(|b| !b.device_sg.is_empty() && !written.contains(&b.name))
        .map(|b| (b.name.clone(), b.device_sg.clone()))
        .collect()
}

/// `config check --json`'s `unreadable_dotfiles`: the rows the human report
/// prints as warnings (review12 A2, ADR-0012 item 361).
fn unreadable_dotfiles_json(
    hits: &[crate::policy::shadowing::UnreadableDotfile],
) -> Vec<serde_json::Value> {
    hits.iter()
        .map(|h| {
            serde_json::json!({
                "unit": h.unit_name,
                "dotfile_path": h.dotfile_path.display().to_string(),
                "reason": h.reason,
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn print_json(
    report: &crate::policy::lenient_config::LenientReport,
    shadowing_hits: &[crate::policy::shadowing::ShadowingDotfile],
    unreadable_dotfiles: &[crate::policy::shadowing::UnreadableDotfile],
    decorative_hits: &[crate::policy::decorative::DecorativeHit],
    unknown_key_hits: &[crate::policy::unknown_keys::UnknownKeyHit],
    tar_check: Option<&crate::policy::depth_check::TarToolCheck>,
    staging_check: Option<&crate::policy::depth_check::StagingCheck>,
    staging_space_check: Option<&crate::policy::depth_check::StagingSpaceCheck>,
    tape_device_checks: &[crate::policy::depth_check::TapeDeviceCheck],
    sg_derived: &[(String, String)],
    unsupported_compression_hits: &[crate::policy::compression_capability::UnsupportedCompressionHit],
    capacity_override_hits: &[&str],
    host_check: Option<&(bool, crate::config::HostCheckConfig)>,
    ops_lines: &[String],
    defaults_json: Option<serde_json::Value>,
    notes: &[String],
    memory_warnings: &[String],
    home: Option<&crate::startup::Startup>,
) {
    let shadowing_json: Vec<_> = shadowing_hits
        .iter()
        .map(|h| {
            serde_json::json!({
                "unit": h.unit_name,
                "dotfile_path": h.dotfile_path.display().to_string(),
                "checksum_mode_set": h.checksum_mode_set,
                "compression_set": h.compression_set,
            })
        })
        .collect();
    let unknown_key_json: Vec<_> = unknown_key_hits
        .iter()
        .map(|h| {
            serde_json::json!({
                "key": h.key,
                "note": crate::policy::unknown_keys::describe(h),
            })
        })
        .collect();
    let decorative_json: Vec<_> = decorative_hits
        .iter()
        .map(|h| {
            serde_json::json!({
                "key": h.key,
                "note": crate::policy::decorative::describe(h),
            })
        })
        .collect();
    let tar_json = match tar_check {
        None => serde_json::Value::Null,
        Some(crate::policy::depth_check::TarToolCheck::Missing { path }) => {
            serde_json::json!({"status": "missing", "path": path})
        }
        Some(crate::policy::depth_check::TarToolCheck::Unreadable { path, detail }) => {
            serde_json::json!({"status": "unreadable", "path": path, "detail": detail})
        }
        Some(crate::policy::depth_check::TarToolCheck::Refused {
            path,
            first_line,
            refusal,
        }) => {
            serde_json::json!({"status": "refused", "path": path, "version": first_line,
                               "refusal": refusal})
        }
        Some(crate::policy::depth_check::TarToolCheck::Ok {
            path,
            first_line,
            acl,
        }) => {
            serde_json::json!({"status": "ok", "path": path, "version": first_line, "acl": acl})
        }
    };
    let staging_json = match staging_check {
        None => serde_json::Value::Null,
        Some(crate::policy::depth_check::StagingCheck::Missing { path }) => {
            serde_json::json!({"status": "missing", "path": path})
        }
        Some(crate::policy::depth_check::StagingCheck::NotWritable { path, detail }) => {
            serde_json::json!({"status": "not_writable", "path": path, "detail": detail})
        }
        Some(crate::policy::depth_check::StagingCheck::Writable { path }) => {
            serde_json::json!({"status": "writable", "path": path})
        }
    };
    let staging_space_json = match staging_space_check {
        None | Some(crate::policy::depth_check::StagingSpaceCheck::Unknown) => {
            serde_json::Value::Null
        }
        Some(crate::policy::depth_check::StagingSpaceCheck::Sufficient {
            path,
            free_bytes,
            tape_bytes,
        }) => serde_json::json!({
            "status": "sufficient", "path": path,
            "free_bytes": free_bytes, "tape_bytes": tape_bytes,
        }),
        Some(crate::policy::depth_check::StagingSpaceCheck::Tight {
            path,
            free_bytes,
            tape_bytes,
            generation,
        }) => serde_json::json!({
            "status": "tight", "path": path,
            "free_bytes": free_bytes, "tape_bytes": tape_bytes,
            "generation": generation,
        }),
    };
    let tape_devices_json: Vec<_> = tape_device_checks
        .iter()
        .map(|c| {
            serde_json::json!({
                "drive": c.backend_name,
                "device_tape": c.device_tape,
                "device_tape_exists": c.device_tape_exists,
                "device_sg": c.device_sg,
                "device_sg_derived": sg_derived.iter().any(|(name, _)| *name == c.backend_name),
                "device_sg_exists": c.device_sg_exists,
                "device_sg_pairing_problem": c.pairing_problem,
            })
        })
        .collect();
    let unsupported_compression_json: Vec<_> = unsupported_compression_hits
        .iter()
        .map(|h| {
            serde_json::json!({
                "archive_set": h.archive_set_name,
                "compression": h.compression,
                "note": crate::policy::compression_capability::describe(h),
            })
        })
        .collect();
    crate::render::print_json(&serde_json::json!({
        "valid": report.valid,
        "problems": report.problems,
        "slice_cap_problems": report.slice_cap_problems,
        "shadowing_dotfiles": shadowing_json,
        "unreadable_dotfiles": unreadable_dotfiles_json(unreadable_dotfiles),
        "decorative_keys": decorative_json,
        "unknown_keys": unknown_key_json,
        "tar": tar_json,
        "staging": staging_json,
        "staging_space": staging_space_json,
        "tape_devices": tape_devices_json,
        "unsupported_compression": unsupported_compression_json,
        "capacity_override_backends": capacity_override_hits,
        "host_check": host_check.map(|(present, hc)| serde_json::json!({
            "table_present": present,
            "effective": hc,
            "warnings": crate::host_check::long_process_name_warnings(hc),
        })),
        "ops": ops_lines,
        "defaults": defaults_json,
        "notes": notes,
        "restore_memory": memory_warnings,
        "home": home.map(|h| h.paths.home.display().to_string()),
        "home_source": home.map(|h| h.source.key()),
        "layout": home.map(layout_json),
    }));
}

#[allow(clippy::too_many_arguments)]
fn print_human(
    report: &crate::policy::lenient_config::LenientReport,
    shadowing_hits: &[crate::policy::shadowing::ShadowingDotfile],
    unreadable_dotfiles: &[crate::policy::shadowing::UnreadableDotfile],
    decorative_hits: &[crate::policy::decorative::DecorativeHit],
    unknown_key_hits: &[crate::policy::unknown_keys::UnknownKeyHit],
    tar_check: Option<&crate::policy::depth_check::TarToolCheck>,
    staging_check: Option<&crate::policy::depth_check::StagingCheck>,
    staging_space_check: Option<&crate::policy::depth_check::StagingSpaceCheck>,
    tape_device_checks: &[crate::policy::depth_check::TapeDeviceCheck],
    sg_derived: &[(String, String)],
    unsupported_compression_hits: &[crate::policy::compression_capability::UnsupportedCompressionHit],
    capacity_override_hits: &[&str],
    host_check: Option<&(bool, crate::config::HostCheckConfig)>,
    ops_lines: &[String],
    verify_interval_days: Option<i64>,
    notes: &[String],
    memory_warnings: &[String],
    home: Option<&crate::startup::Startup>,
) {
    if report.valid {
        println!("config: valid");
    } else {
        println!("config: INVALID");
        for problem in &report.problems {
            println!("  - {problem}");
        }
    }
    // Item 213: the home this checked, and why that one. After the verdict,
    // which scripts and tests read as the first line, and its problems.
    if let Some(home) = home {
        println!("{}", home.home_line());
        for line in layout_lines(home) {
            println!("{line}");
        }
    }
    // Issue #479: the file loads, so every other command runs, but a slice
    // size the measured post-warning room cannot hold is an error `config
    // check` reports and exits non-zero on.
    for problem in &report.slice_cap_problems {
        println!("error: {problem}");
    }
    for hit in shadowing_hits {
        let mut fields = Vec::new();
        if hit.checksum_mode_set {
            fields.push("checksum_mode");
        }
        if hit.compression_set {
            fields.push("compression");
        }
        println!(
            "warning: unit '{}' dotfile sets [policy] {} — this overrides its archive set ({})",
            hit.unit_name,
            fields.join(", "),
            hit.dotfile_path.display()
        );
    }
    if !shadowing_hits.is_empty() {
        println!(
            "  hint: remove the shadowing keys from each dotfile's [policy] table to defer to the archive set"
        );
    }
    for hit in unreadable_dotfiles {
        println!(
            "warning: unit '{}' dotfile cannot be read, so every command that resolves \
             policy for this unit will refuse: {} ({})",
            hit.unit_name,
            hit.reason,
            hit.dotfile_path.display()
        );
    }
    if !unreadable_dotfiles.is_empty() {
        println!(
            "  hint: an unrecognised key under [policy] is refused by name; \
             an ABSENT key is always fine and defers to the archive set or defaults"
        );
    }
    match tar_check {
        Some(check) => println!("{}", crate::policy::depth_check::describe_tar(check)),
        None => println!("note: tar could not be checked — the config did not parse well enough"),
    }
    match staging_check {
        Some(check) => println!("{}", crate::policy::depth_check::describe_staging(check)),
        None => {
            println!("note: staging could not be checked — the config did not parse well enough")
        }
    }
    if let Some(check) = staging_space_check {
        if let Some(line) = crate::policy::depth_check::describe_staging_space(check) {
            println!("{line}");
        }
    }
    for check in tape_device_checks {
        println!("{}", describe_device_check(check));
        if let Some((_, node)) = sg_derived
            .iter()
            .find(|(name, _)| *name == check.backend_name)
        {
            println!(
                "  drive \"{}\": device_sg is not set; derived {node} from device_tape \
                 (the kernel's binding, read from sysfs)",
                check.backend_name
            );
        }
    }
    for hit in unknown_key_hits {
        println!("{}", crate::policy::unknown_keys::describe(hit));
    }
    for hit in decorative_hits {
        println!("{}", crate::policy::decorative::describe(hit));
    }
    for hit in unsupported_compression_hits {
        println!("{}", crate::policy::compression_capability::describe(hit));
    }
    for name in capacity_override_hits {
        println!(
            "warning: drive \"{name}\" sets capacity_override — intended \
             for virtual drives (mhvtl) only; a real drive's capacity should \
             come from the loaded cartridge's detected generation (ADR-0010)."
        );
    }
    if let Some((present, hc)) = host_check {
        println!("{}", describe_host_check(*present, hc));
        for line in crate::host_check::long_process_name_warnings(hc) {
            println!("{line}");
        }
    }
    for line in ops_lines {
        println!("{line}");
    }
    for note in notes {
        println!("note: {note}");
    }
    for line in memory_warnings {
        println!("{line}");
    }
    if let Some(days) = verify_interval_days {
        println!(
            "defaults: verify_interval_days = {days} (`audit` warns when a unit has gone \
             longer without a passing full `volume verify`; an archive set that names its \
             own interval overrides this for its units)"
        );
    }
}

/// The restore-memory warning for a config that loads (#571, ADR-0012 item
/// 298), as lines: the largest figure among `[defaults]` and each archive
/// set's effective level (a set's own `slice_size` and `compression`, else
/// the defaults'), compressed levels doubled by
/// [`crate::volume::restore::restore_memory_figure`], against `available`
/// (`MemAvailable`, read once by the caller; `None` when the host does not
/// say). Empty when it fits. Advisory: the exit code never moves.
pub(crate) fn restore_memory_warnings(
    cfg: &crate::config::Config,
    available: Option<u64>,
) -> Vec<String> {
    use crate::volume::restore::{restore_memory_figure, restore_memory_warning};
    let compressed = |name: &str| matches!(crate::staging::pack::packing(name, None), Ok(Some(_)));
    let mut levels = vec![(
        "[defaults]".to_string(),
        cfg.defaults.slice_size.clone(),
        cfg.defaults.compression.clone(),
    )];
    for set in &cfg.archive_sets {
        levels.push((
            format!("archive set \"{}\"", set.name),
            set.slice_size
                .clone()
                .unwrap_or_else(|| cfg.defaults.slice_size.clone()),
            set.compression
                .clone()
                .unwrap_or_else(|| cfg.defaults.compression.clone()),
        ));
    }
    let worst = levels
        .into_iter()
        .filter_map(|(at, size, compression)| {
            let bytes = u64::try_from(crate::staging::parse_size_to_bytes(&size).ok()?).ok()?;
            let compressed = compressed(&compression);
            Some((
                restore_memory_figure(bytes, compressed),
                at,
                size,
                bytes,
                compressed,
            ))
        })
        .max_by_key(|(figure, ..)| *figure);
    let Some((_, at, size, bytes, compressed)) = worst else {
        return Vec::new();
    };
    restore_memory_warning(bytes, compressed, available)
        .map(|line| format!("{line} (the largest: {at} slice_size = {size})"))
        .into_iter()
        .collect()
}

/// The slice cap ([`crate::config::Config::slice_cap_problems`]) over the
/// catalog's archive set rows, which `stage create` resolves (review 15
/// SC3-2, item 100): a set made by `archive-set create --slice-size` is
/// held to the cap as a `[[archive_sets]]` table is.
pub(crate) fn row_slice_cap_problems(
    conn: &Connection,
    cfg: &crate::config::Config,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name, slice_size, compression FROM archive_sets
         WHERE slice_size IS NOT NULL ORDER BY name",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut problems = Vec::new();
    for (name, slice_size, compression) in rows {
        // Review 15 delta w2-config-3: a set whose config.toml table names a
        // `slice_size` over the cap is reported by that table's own line, and
        // the next `archive-set sync` writes the table's value over the row;
        // the row is not reported again, with advice the sync would undo. A
        // table within the cap reports nothing, so its row still is (Q-364;
        // r24-delta delta-fixes-1).
        if cfg
            .archive_sets
            .iter()
            .any(|t| t.name == name && table_breaches_the_cap(cfg, t))
        {
            continue;
        }
        let Ok(bytes) = u64::try_from(slice_size) else {
            continue;
        };
        if bytes == 0 {
            continue;
        }
        // As `stage create` resolves it: the set's own algorithm, else the
        // default's; one that packs is held to the packed bound (#588).
        let algorithm = compression.unwrap_or_else(|| cfg.defaults.compression.clone());
        let packed = matches!(algorithm.as_str(), "gzip" | "xz" | "zstd").then_some(algorithm);
        if let Some(msg) = cfg.slice_cap_problem_for(
            &format!("archive set \"{name}\" (the catalog's row).slice_size"),
            bytes,
            packed.as_deref(),
        ) {
            problems.push(format!(
                "{msg}; then `tapectl archive-set edit {name} --slice-size <size>`"
            ));
        }
    }
    Ok(problems)
}

/// Whether `table`'s own `slice_size` is over the slice cap, so that
/// [`crate::config::Config::slice_cap_problems`] reports it: judged as that
/// function judges it, with the table's algorithm, else the default's.
fn table_breaches_the_cap(
    cfg: &crate::config::Config,
    table: &crate::config::ArchiveSetConfig,
) -> bool {
    let Some(bytes) = table
        .slice_size
        .as_deref()
        .and_then(|s| crate::staging::parse_size_to_bytes(s).ok())
        .filter(|b| *b > 0)
    else {
        return false;
    };
    let algorithm = table
        .compression
        .as_deref()
        .unwrap_or(&cfg.defaults.compression);
    let packed = matches!(algorithm, "gzip" | "xz" | "zstd").then_some(algorithm);
    cfg.slice_cap_problem_for("", bytes as u64, packed)
        .is_some()
}

/// `config check`'s notes on a config that loads (ADR-0012 item 214): each
/// is something it lacks that a later command will meet, and none touches
/// the exit code. No drive (every write refuses); a drive without its
/// measured `post_warning_bytes` (what that costs, and what measures it);
/// a collection whose root, tenant or archive set is not there
/// ([`crate::collection::collection_problems`], which needs the catalog:
/// `conn` is `None` without one, and the collections go unchecked).
pub(crate) fn check_notes(conn: Option<&Connection>, cfg: &crate::config::Config) -> Vec<String> {
    let mut notes = Vec::new();
    if cfg.backends.lto.is_empty() {
        notes.push(
            "no drive is configured, so every write refuses: add it with `tapectl drive add \
             --name lto6 --device-tape /dev/tape/by-id/<drive>-nst`"
                .to_string(),
        );
    }
    for b in cfg
        .backends
        .lto
        .iter()
        .filter(|b| b.post_warning_bytes.is_none())
    {
        notes.push(format!(
            "drive \"{name}\" has no post_warning_bytes, so a write's plan stops at the fill \
             ceiling ({ceiling}% of the cartridge) instead of using the room past the drive's \
             early warning (ADR-0012 item 113), and no slice cap keeps a slice and the seal \
             inside that room (item 100). scripts/lto-profile.sh measures it \
             (docs/lto-profiling.md); then `tapectl config set \
             'backends.lto[{name}].post_warning_bytes' <measured>`",
            name = b.name,
            ceiling = (b.fill_ceiling * 100.0).round(),
        ));
    }
    // Review 15 B6-5, X3-7: a pattern that leaves out nothing.
    notes.extend(cfg.dead_pattern_notes());
    // Review 15 SC3-4: a level and an algorithm that meet only at stage
    // time, one inherited from another layer, judged as `stage create`
    // judges the pair. A table whose row exists is judged by the row, which
    // is the policy in force.
    let rows = conn.map(archive_set_rows).unwrap_or_default();
    for as_cfg in &cfg.archive_sets {
        if as_cfg.compression.is_some() && as_cfg.compression_level.is_some() {
            continue; // judged at load
        }
        if rows.iter().any(|(name, ..)| *name == as_cfg.name) {
            continue;
        }
        notes.extend(inherited_level_note(
            cfg,
            &format!("archive set \"{}\" (config.toml)", as_cfg.name),
            as_cfg.compression.as_deref(),
            as_cfg.compression_level,
        ));
    }
    for (name, compression, level) in &rows {
        notes.extend(inherited_level_note(
            cfg,
            &format!("archive set \"{name}\" (the catalog's row)"),
            compression.as_deref(),
            *level,
        ));
    }
    if let Some(conn) = conn {
        // Review 15 SC3-1: config.toml's table is not the policy in force
        // until `archive-set sync`.
        for as_cfg in &cfg.archive_sets {
            match crate::cli::archive_set::table_drift(conn, as_cfg) {
                Ok(Some(note)) => notes.push(note),
                Ok(None) => {}
                Err(e) => notes.push(format!(
                    "archive set \"{}\" could not be checked against the catalog: {e}",
                    as_cfg.name
                )),
            }
        }
        for lib in &cfg.collections {
            match crate::collection::collection_problems(conn, lib) {
                Ok(problems) => notes.extend(
                    problems
                        .into_iter()
                        .map(|p| format!("collection \"{}\" cannot run: {p}", lib.name)),
                ),
                Err(e) => notes.push(format!(
                    "collection \"{}\" could not be checked against the catalog: {e}",
                    lib.name
                )),
            }
        }
    }
    notes
}

/// The catalog's archive sets as `(name, compression, compression_level)`;
/// empty when they cannot be read (the other checks say why).
fn archive_set_rows(conn: &Connection) -> Vec<(String, Option<String>, Option<i64>)> {
    conn.prepare("SELECT name, compression, compression_level FROM archive_sets ORDER BY name")
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
        .unwrap_or_default()
}

/// The note for a set whose level and algorithm, after `[defaults]` fills
/// what the set leaves out, are not a pair `stage create` packs with; `None`
/// when the set leaves both to `[defaults]` (judged at load) or they agree.
fn inherited_level_note(
    cfg: &crate::config::Config,
    what: &str,
    compression: Option<&str>,
    level: Option<i64>,
) -> Option<String> {
    if compression.is_none() && level.is_none() {
        return None;
    }
    let algorithm = compression.unwrap_or(&cfg.defaults.compression);
    // Item 365 (Q18): a set that names its algorithm takes its own level or
    // that algorithm's default, never `[defaults]`'s level.
    let level = if compression.is_some() {
        level
    } else {
        level.or(cfg.defaults.compression_level)
    };
    let problem = crate::config::level_problem(algorithm, level)?;
    Some(format!(
        "{what}: {problem} (one of the two is [defaults]'s); `stage create` refuses a unit of \
         this set until the set names its own level or algorithm"
    ))
}

/// The folders of an archive's layout, each with what it holds and its mode
/// (`None`: not there, or not to be seen by this account).
fn layout_folders(paths: &TapectlPaths) -> Vec<(&'static str, std::path::PathBuf, Option<u32>)> {
    use std::os::unix::fs::PermissionsExt;
    let folders = if paths.is_split() {
        vec![
            ("config", crate::config::folder_of(&paths.config_file)),
            ("state", paths.home.clone()),
            ("logs", paths.logs_dir.clone()),
        ]
    } else {
        vec![("home", paths.home.clone())]
    };
    folders
        .into_iter()
        .map(|(what, dir)| {
            let mode = std::fs::metadata(&dir)
                .ok()
                .map(|m| m.permissions().mode() & 0o7777);
            (what, dir, mode)
        })
        .collect()
}

/// Whether the config says nothing sure of where its archive is: the paths
/// at hand are then a guess, and no layout is reported.
fn layout_is_unknown(startup: &crate::startup::Startup) -> bool {
    use crate::config::LayoutRefusal::{StateMissing, StateNotAFolder};
    startup.require_layout().is_err()
        && !matches!(
            startup.layout_fault,
            Some(StateMissing { .. } | StateNotAFolder { .. })
        )
}

/// `config check`'s lines on where the archive is (2.6.0): one folder, or
/// the folders of the config, the state and the logs, each with its mode;
/// then a state folder that is not there. What is wrong with the file itself
/// is in the verdict's own list.
pub(crate) fn layout_lines(startup: &crate::startup::Startup) -> Vec<String> {
    use crate::config::LayoutRefusal;
    if layout_is_unknown(startup) {
        return vec!["layout: unknown until the config is mended".to_string()];
    }
    let mode = |mode: Option<u32>| match mode {
        Some(mode) => format!("mode {mode:04o}"),
        None => "not there, or closed to this account".to_string(),
    };
    let folders = layout_folders(&startup.paths);
    let mut lines = if startup.paths.is_split() {
        let mut lines = vec!["layout: split by [paths]".to_string()];
        lines.extend(
            folders
                .iter()
                .map(|(what, dir, m)| format!("  {what}: {} ({})", dir.display(), mode(*m))),
        );
        lines
    } else {
        vec![format!("layout: one folder ({})", mode(folders[0].2))]
    };
    if let Some(
        fault @ (LayoutRefusal::StateMissing { .. } | LayoutRefusal::StateNotAFolder { .. }),
    ) = &startup.layout_fault
    {
        lines.push(format!("error: {fault}"));
    }
    lines
}

/// [`layout_lines`] for `--json`: `kind` (`single`, `split`, or `null` when
/// it is not known), each folder's path and mode, and `problem`, why the layout could not be settled.
fn layout_json(startup: &crate::startup::Startup) -> serde_json::Value {
    let kind = match startup.paths.is_split() {
        _ if layout_is_unknown(startup) => None,
        true => Some("split"),
        false => Some("single"),
    };
    let mut doc = serde_json::json!({
        "kind": kind,
        "problem": startup.layout_fault.as_ref().map(|f| f.to_string()),
    });
    if kind.is_none() {
        return doc;
    }
    for (what, dir, mode) in layout_folders(&startup.paths) {
        doc[what] = serde_json::json!({
            "path": dir.display().to_string(),
            "mode": mode.map(|m| format!("{m:04o}")),
        });
    }
    doc
}

/// Whether a member of `gid` has `bits` (as the group's `rwx`) on `path`, by
/// its own mode: as the group it belongs to, else as anyone.
fn group_may(path: &std::path::Path, gid: nix::unistd::Gid, bits: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::metadata(path).is_ok_and(|m| {
        let mode = m.permissions().mode();
        let given = if m.gid() == gid.as_raw() {
            mode >> 3
        } else {
            mode
        };
        given & bits == bits
    })
}

/// `config check`'s lines on the `[ops] group` (issue #393): what the group
/// can see, and every way the home is not yet as that needs. Advisory: an
/// ops group that is not set up only hides the logs from it, so nothing
/// here changes the exit code. Pure but for reading the filesystem and this
/// process's groups.
pub(crate) fn describe_ops(
    paths: &TapectlPaths,
    ops: Option<&crate::config::OpsConfig>,
) -> Vec<String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // No table: the private default, nothing to report.
    let Some(ops) = ops else {
        return Vec::new();
    };
    let name = ops.group.as_str();
    let Some(group) = nix::unistd::Group::from_name(name).ok().flatten() else {
        return vec![format!(
            "warning: ops: [ops] group \"{name}\" does not exist — create it (groupadd \
             {name}) and add the service user and the operator's account to it"
        )];
    };
    let split = paths.is_split();
    let mut lines = vec![if split {
        format!(
            "ops: group \"{name}\" may read the session logs in {} (`tapectl status`), and \
             nothing in the state folder {}",
            paths.logs_dir.display(),
            paths.home.display()
        )
    } else {
        format!(
            "ops: group \"{name}\" may read the session logs (`tapectl --home {} status`), \
         and nothing else in the home",
            paths.home.display()
        )
    }];
    let gid = group.gid;
    let member = nix::unistd::getegid() == gid
        || nix::unistd::getgroups()
            .map(|g| g.contains(&gid))
            .unwrap_or(false);
    if !member {
        lines.push(format!(
            "warning: ops: this user is not a member of \"{name}\", so it cannot give {} \
             that group — usermod -aG {name} <service user>, then log in again",
            if split {
                "the logs folder"
            } else {
                "the home and logs/"
            }
        ));
    }
    // A split layout's state folder is closed to everyone, so only the logs
    // folder is the group's to have; and a member finds it by the config.
    let wanted: &[(&std::path::PathBuf, u32)] = if !split {
        &[(&paths.home, 0o710), (&paths.logs_dir, 0o2750)]
    } else if paths.logs_in_state_folder() {
        lines.push(format!(
            "warning: ops: the logs folder {} is in the state folder, which is closed to \
             everyone, so \"{name}\" cannot read the session logs: name a folder outside it \
             with `[paths] logs`",
            paths.logs_dir.display()
        ));
        &[]
    } else {
        &[(&paths.logs_dir, 0o2750)]
    };
    if split {
        let folder = crate::config::folder_of(&paths.config_file);
        if !(group_may(&folder, gid, 0o1) && group_may(&paths.config_file, gid, 0o4)) {
            lines.push(format!(
                "warning: ops: \"{name}\" cannot read {}, where a member's `tapectl status` \
                 learns where the logs are: chgrp {name} the file and its folder, then chmod \
                 0640 the file and 2750 the folder",
                paths.config_file.display()
            ));
        }
    }
    for &(dir, want) in wanted {
        match std::fs::metadata(dir) {
            Ok(m) => {
                let mode = m.permissions().mode() & 0o7777;
                if m.gid() != gid.as_raw() || mode != want {
                    lines.push(format!(
                        "warning: ops: {} is mode {mode:04o}, group {}; wants {want:04o}, group \
                         \"{name}\" (set on the next tapectl command run as the service user)",
                        dir.display(),
                        m.gid()
                    ));
                }
            }
            Err(e) => lines.push(format!("warning: ops: {}: {e}", dir.display())),
        }
    }
    // Logs written before the group was set stay 0600: name how many.
    if let Ok(entries) = std::fs::read_dir(&paths.logs_dir) {
        let private = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".log"))
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.gid() != gid.as_raw() || m.permissions().mode() & 0o040 == 0)
            .count();
        if private > 0 {
            lines.push(format!(
                "ops: {} not readable by \"{name}\" (written before the group was set); \
                 `tapectl status` names them unreadable",
                if private == 1 {
                    "1 older session log is".to_string()
                } else {
                    format!("{private} older session logs are")
                }
            ));
        }
    }
    lines
}

/// `config check`'s line for one backend's device nodes: the library's
/// ([`crate::policy::depth_check::describe_tape_device`]), except for a drive
/// that is simply not attached (issue #447).
///
/// A backend with no `device_sg` whose tape node is not there cannot have
/// had one derived — [`crate::tape::drive_identity::sg_pairing_problem`]
/// says so, and rightly refuses a write through it — but that is the normal
/// state of a drive that is unplugged, and `describe_tape_device` words any
/// pairing problem as "warning: … volume write refuses this backend", which
/// is a sentence about a MISCONFIGURED drive. It is a note here, as it was
/// before 1.1.0 made the empty `device_sg` a pairing problem. The exit code
/// and the `--json` report (which still carries the problem) are unchanged;
/// with the node present and `device_sg` still underivable it stays the
/// warning it is.
pub(crate) fn describe_device_check(check: &crate::policy::depth_check::TapeDeviceCheck) -> String {
    match &check.pairing_problem {
        Some(problem) if check.device_sg.is_empty() && !check.device_tape_exists => {
            format!("note: {problem} — normal if the drive isn't attached")
        }
        _ => crate::policy::depth_check::describe_tape_device(check),
    }
}

/// `config check`'s one line on the quiet-host limits in force (ADR-0012,
/// 2026-09-24 amendment, item 7) — where they come from, then each value,
/// so the operator can see what `volume write`'s pre-flight will ask about
/// without reading the source for the defaults.
pub(crate) fn describe_host_check(present: bool, hc: &crate::config::HostCheckConfig) -> String {
    let list = |v: &[String]| {
        if v.is_empty() {
            "none".to_string()
        } else {
            v.join(", ")
        }
    };
    format!(
        "host check ({}): units {}; processes {}; max load {:.2}/CPU; min available {} MiB; \
         max memory pressure {:.2}%; max I/O pressure {:.2}% — `tapectl host check` runs it",
        if present {
            "[host_check]"
        } else {
            "defaults, no [host_check] table"
        },
        list(&hc.contender_units),
        list(&hc.contender_processes),
        hc.max_load_per_cpu,
        hc.min_available_mb,
        hc.max_memory_pressure_pct,
        hc.max_io_pressure_pct,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HostCheckConfig;

    /// review12 A2: the JSON report carries the unreadable-dotfile warnings the
    /// human report prints: one row per unreadable dotfile, `[]` when none.
    #[cfg(unix)]
    #[test]
    fn config_check_json_carries_the_unreadable_dotfiles() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::TempDir::new().unwrap();
        let good = root.path().join("good");
        let bad = root.path().join("bad");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&bad).unwrap();
        let bad_file = bad.join(".tapectl-unit.toml");
        std::fs::write(&bad_file, "[policy]\n").unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE units (name TEXT, current_path TEXT);")
            .unwrap();
        let add = |name: &str, p: &std::path::Path| {
            conn.execute(
                "INSERT INTO units (name, current_path) VALUES (?1, ?2)",
                rusqlite::params![name, p.to_str().unwrap()],
            )
            .unwrap();
        };
        add("good", &good);

        // Positive control: nothing unreadable gives an empty array.
        let none = unreadable_dotfiles_json(&crate::policy::shadowing::scan_unreadable(&conn));
        assert!(none.is_empty(), "{none:?}");

        std::fs::set_permissions(&bad_file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&bad_file).is_ok() {
            return; // root reads anything: nothing to prove here
        }
        add("bad", &bad);
        let rows = unreadable_dotfiles_json(&crate::policy::shadowing::scan_unreadable(&conn));
        std::fs::set_permissions(&bad_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["unit"], "bad");
        assert_eq!(
            rows[0]["dotfile_path"],
            bad_file.display().to_string().as_str()
        );
        assert!(!rows[0]["reason"].as_str().unwrap().is_empty());
    }

    /// A catalog holding one archive set row, for the checks `config check`
    /// runs over the rows.
    fn catalog_with_set(name: &str, columns: &str, values: &str) -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            &format!("INSERT INTO archive_sets (name{columns}) VALUES ('{name}'{values})"),
            [],
        )
        .unwrap();
        conn
    }

    fn set_table(text: &str) -> crate::config::ArchiveSetConfig {
        toml::from_str(text).unwrap()
    }

    /// Review 15 B6-5/X3-7: a pattern that can never match (a plain one
    /// with a `/`, a directory one whose name holds one) is named, with the
    /// spelling that works; a pattern that matches is not.
    #[test]
    fn config_check_notes_an_exclude_pattern_that_can_never_match() {
        let mut cfg = crate::config::Config::default();
        cfg.defaults.global_excludes = vec![
            "Downloads/*.iso".into(),
            "*.tmp".into(),
            "build/cache/".into(),
            ".cache/".into(),
        ];
        let notes = check_notes(None, &cfg);
        let dead: Vec<&String> = notes
            .iter()
            .filter(|n| n.contains("can never match"))
            .collect();
        assert_eq!(dead.len(), 2, "{notes:?}");
        assert!(dead[0].contains("\"Downloads/*.iso\""), "{dead:?}");
        assert!(dead[0].contains("defaults.global_excludes"), "{dead:?}");
        assert!(dead[1].contains("\"build/cache/\""), "{dead:?}");
        assert!(!notes.iter().any(|n| n.contains("\"*.tmp\"")), "{notes:?}");
    }

    /// Review 15 SC3-4: a level inherited from another layer is judged
    /// against the algorithm it ends up with, as `stage create` judges it,
    /// in the file's tables and in the catalog's rows. Since ADR-0012 item
    /// 365 (Q18) a set that names its own algorithm and no level packs at
    /// that algorithm's default, so only a level a set names under
    /// `[defaults]`' algorithm can still disagree.
    #[test]
    fn config_check_notes_a_level_another_layer_set_for_another_algorithm() {
        let mut cfg = crate::config::Config::default();
        cfg.defaults.compression = "gzip".into();
        cfg.defaults.compression_level = None;
        cfg.archive_sets
            .push(set_table("name = \"high\"\ncompression_level = 15"));
        cfg.archive_sets
            .push(set_table("name = \"low\"\ncompression_level = 5"));
        let conn = catalog_with_set("rowset", ", compression_level", ", 12");
        let notes = check_notes(Some(&conn), &cfg);
        let high = notes
            .iter()
            .find(|n| n.contains("\"high\"") && n.contains("compression_level"))
            .unwrap_or_else(|| panic!("{notes:?}"));
        assert!(high.contains("outside gzip's levels"), "{high}");
        assert!(high.contains("stage create"), "{high}");
        let row = notes
            .iter()
            .find(|n| n.contains("\"rowset\"") && n.contains("compression_level"))
            .unwrap_or_else(|| panic!("{notes:?}"));
        assert!(row.contains("outside gzip's levels"), "{row}");
        assert!(
            !notes
                .iter()
                .any(|n| n.contains("\"low\"") && n.contains("compression_level")),
            "gzip at 5 packs: {notes:?}"
        );
    }

    /// ADR-0012 item 365 (Q18): `[defaults]` zstd 19 under a set that names
    /// gzip alone (a table or a row) is gzip at its default, which packs:
    /// nothing to note.
    #[test]
    fn config_check_does_not_note_an_algorithm_named_without_a_level() {
        let mut cfg = crate::config::Config::default();
        cfg.defaults.compression = "zstd".into();
        cfg.defaults.compression_level = Some(19);
        cfg.archive_sets
            .push(set_table("name = \"fast\"\ncompression = \"gzip\""));
        let conn = catalog_with_set("rowset", ", compression", ", 'xz'");
        let notes = check_notes(Some(&conn), &cfg);
        assert!(
            !notes.iter().any(|n| n.contains("compression_level")),
            "{notes:?}"
        );
    }

    /// Review 15 SC3-2: a set made by `archive-set create --slice-size 64G`
    /// under a drive whose room is 99008M breaks the slice cap as a
    /// `[[archive_sets]]` table would; a row within it does not.
    #[test]
    fn config_check_holds_the_catalogs_archive_sets_to_the_slice_cap() {
        let cfg: crate::config::Config = toml::from_str(
            "[[backends.lto]]\nname = \"lto6\"\ndevice_tape = \"/dev/nst0\"\n\
             generation = \"LTO-6\"\npost_warning_bytes = \"99008M\"\n",
        )
        .unwrap();
        let conn = catalog_with_set("media", ", slice_size", &format!(", {}", 64u64 << 30));
        conn.execute(
            "INSERT INTO archive_sets (name, slice_size) VALUES ('small', ?1)",
            [1i64 << 30],
        )
        .unwrap();
        let problems = row_slice_cap_problems(&conn, &cfg).unwrap();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("archive set \"media\""),
            "{problems:?}"
        );
        assert!(problems[0].contains("Set slice_size ="), "{problems:?}");
    }

    /// Review 15 delta w2-config-3: a set whose `[[archive_sets]]` table
    /// names `slice_size` is held to the cap by the table's own line
    /// (`Config::slice_cap_problems`), and the next `archive-set sync`
    /// writes the table's value over the row: its row is not reported a
    /// second time, with advice the sync would undo. A row whose table
    /// names no `slice_size`, or that has no table, still is.
    #[test]
    fn a_row_whose_table_names_slice_size_is_left_to_the_tables_line() {
        let mut cfg: crate::config::Config = toml::from_str(
            "[[backends.lto]]\nname = \"lto6\"\ndevice_tape = \"/dev/nst0\"\n\
             generation = \"LTO-6\"\npost_warning_bytes = \"99008M\"\n",
        )
        .unwrap();
        cfg.archive_sets
            .push(set_table("name = \"media\"\nslice_size = \"64G\""));
        cfg.archive_sets
            .push(set_table("name = \"bare\"\nmin_copies = 2"));
        let conn = catalog_with_set("media", ", slice_size", &format!(", {}", 64u64 << 30));
        for name in ["bare", "loose"] {
            conn.execute(
                "INSERT INTO archive_sets (name, slice_size) VALUES (?1, ?2)",
                rusqlite::params![name, 64i64 << 30],
            )
            .unwrap();
        }
        let table = cfg.slice_cap_problems(std::path::Path::new("config.toml"));
        assert_eq!(table.len(), 1, "the table's own line: {table:?}");
        let problems = row_slice_cap_problems(&conn, &cfg).unwrap();
        assert!(
            !problems.iter().any(|p| p.contains("\"media\"")),
            "reported once, by the table: {problems:?}"
        );
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("\"bare\""), "{problems:?}");
        assert!(problems[1].contains("\"loose\""), "{problems:?}");
    }

    /// Q-364 (ADR-0012 item 365; r24-delta delta-fixes-1): the row is left
    /// to the table's line only when that line reports a breach. A table
    /// whose `slice_size` is within the cap reports nothing, so a row over
    /// the cap under it (a `config set` not yet synced, an `archive-set
    /// edit` past the table) is still reported, and `config check` exits 2.
    #[test]
    fn a_row_over_the_cap_under_a_table_within_it_is_reported() {
        let mut cfg: crate::config::Config = toml::from_str(
            "[[backends.lto]]\nname = \"lto6\"\ndevice_tape = \"/dev/nst0\"\n\
             generation = \"LTO-6\"\npost_warning_bytes = \"99008M\"\n",
        )
        .unwrap();
        cfg.archive_sets
            .push(set_table("name = \"media\"\nslice_size = \"1G\""));
        let conn = catalog_with_set("media", ", slice_size", &format!(", {}", 64u64 << 30));
        let table = cfg.slice_cap_problems(std::path::Path::new("config.toml"));
        assert!(table.is_empty(), "premise: the table is within: {table:?}");
        let problems = row_slice_cap_problems(&conn, &cfg).unwrap();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("\"media\" (the catalog's row)"),
            "{problems:?}"
        );
    }

    /// Review 15 SC3-1 (c): a `[[archive_sets]]` table whose keys differ from
    /// the row in force, or that has no row, is named with `archive-set
    /// sync`; one that agrees is not.
    #[test]
    fn config_check_notes_an_archive_set_table_the_catalog_does_not_hold() {
        let mut cfg = crate::config::Config::default();
        cfg.archive_sets
            .push(set_table("name = \"critical\"\nmin_copies = 2"));
        cfg.archive_sets
            .push(set_table("name = \"agreed\"\nmin_copies = 3"));
        cfg.archive_sets
            .push(set_table("name = \"new\"\nmin_copies = 2"));
        let conn = catalog_with_set("critical", ", min_copies", ", 3");
        conn.execute(
            "INSERT INTO archive_sets (name, min_copies) VALUES ('agreed', 3)",
            [],
        )
        .unwrap();
        let notes = check_notes(Some(&conn), &cfg);
        let critical = notes
            .iter()
            .find(|n| n.contains("\"critical\""))
            .unwrap_or_else(|| panic!("{notes:?}"));
        assert!(critical.contains("min_copies"), "{critical}");
        assert!(critical.contains("tapectl archive-set sync"), "{critical}");
        let new = notes
            .iter()
            .find(|n| n.contains("\"new\""))
            .unwrap_or_else(|| panic!("{notes:?}"));
        assert!(new.contains("tapectl archive-set sync"), "{new}");
        assert!(!notes.iter().any(|n| n.contains("\"agreed\"")), "{notes:?}");
    }

    /// #571: the restore-memory warning takes the largest figure among
    /// `[defaults]` and the archive sets (a set's own `slice_size` and
    /// `compression`, else the defaults'), doubled where compressed, and
    /// compares it with the memory passed in. Nothing here reads the host.
    #[test]
    fn config_check_names_the_level_with_the_largest_restore_memory_figure() {
        const G: u64 = 1 << 30;
        let mut cfg = crate::config::Config::default();
        cfg.defaults.slice_size = "1G".into();
        cfg.defaults.compression = "none".into();
        assert!(
            restore_memory_warnings(&cfg, Some(G)).is_empty(),
            "1G fits 1G"
        );
        assert!(
            restore_memory_warnings(&cfg, None).is_empty(),
            "no reading, no warning"
        );
        let w = restore_memory_warnings(&cfg, Some(G - 1));
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("[defaults] slice_size = 1G"), "{w:?}");

        let set = |name: &str, slice: Option<&str>, compression: Option<&str>| {
            let mut a: crate::config::ArchiveSetConfig =
                toml::from_str(&format!("name = \"{name}\"")).unwrap();
            a.slice_size = slice.map(String::from);
            a.compression = compression.map(String::from);
            a
        };
        // A set that only turns compression on doubles the defaults' size.
        cfg.archive_sets.push(set("squeezed", None, Some("zstd")));
        assert!(restore_memory_warnings(&cfg, Some(2 * G)).is_empty());
        let w = restore_memory_warnings(&cfg, Some(2 * G - 1));
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains("archive set \"squeezed\" slice_size = 1G"),
            "{w:?}"
        );
        assert!(w[0].contains("holds up to 2.0 GiB"), "{w:?}");
        // A bigger uncompressed set is not doubled, and 1.5G < 2G.
        cfg.archive_sets
            .push(set("big", Some("1.5G"), Some("none")));
        let w = restore_memory_warnings(&cfg, Some(2 * G - 1));
        assert!(w[0].contains("squeezed"), "the largest figure wins: {w:?}");
        cfg.archive_sets.push(set("huge", Some("3G"), None));
        let w = restore_memory_warnings(&cfg, Some(2 * G));
        assert!(
            w[0].contains("archive set \"huge\" slice_size = 3G"),
            "{w:?}"
        );
        // A size that does not parse is for `config check`'s own problems.
        let mut bad = crate::config::Config::default();
        bad.defaults.slice_size = "huge".into();
        assert!(restore_memory_warnings(&bad, Some(0)).is_empty());
    }

    /// Issue #431: `config check` says which backends' `device_sg` it
    /// derived — those the file does not set, and only those that now carry a
    /// node. Derivation is faked by a sysfs tree under a temp dir.
    #[test]
    fn config_check_names_the_backends_whose_device_sg_was_derived() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dev = |node: &str| tmp.path().join(node).display().to_string();
        // Tape nodes that exist (plain files stand in; nothing opens them),
        // except the third, which is not attached.
        for node in ["nst-fake-7", "nst-fake-8"] {
            std::fs::File::create(tmp.path().join(node)).unwrap();
        }
        let toml_str = format!(
            "[[backends.lto]]\nname = \"derived\"\ndevice_tape = \"{}\"\ngeneration = \"LTO-6\"\n\n\
             [[backends.lto]]\nname = \"written\"\ndevice_tape = \"{}\"\n\
             device_sg = \"/dev/sg-written\"\ngeneration = \"LTO-6\"\n\n\
             [[backends.lto]]\nname = \"underivable\"\ndevice_tape = \"{}\"\ngeneration = \"LTO-6\"\n",
            dev("nst-fake-7"),
            dev("nst-fake-8"),
            dev("nst-fake-9"),
        );
        let toml_str = toml_str.as_str();
        let mut cfg: crate::config::Config = toml::from_str(toml_str).unwrap();
        let sysfs = tmp.path().join("sys");
        for (node, sg) in [
            ("nst-fake-7", "sg13"),
            ("nst-fake-8", "sg14"),
            ("nst-fake-9", "sg15"),
        ] {
            let dir = sysfs.join(node).join("device").join("scsi_generic");
            std::fs::create_dir_all(dir.join(sg)).unwrap();
        }
        cfg.fill_derived_sg_nodes_under(&sysfs);

        assert_eq!(
            derived_sg_nodes(toml_str, &cfg),
            vec![("derived".to_string(), "/dev/sg13".to_string())],
            "only the backend the file leaves without device_sg, and that got one"
        );
        // A file that is not TOML names none rather than guessing.
        assert!(derived_sg_nodes("not [toml", &cfg).is_empty());
    }

    /// Issue #447: a drive that is simply not attached (no tape node, so no
    /// `device_sg` could be derived) is a note, not "warning: … volume write
    /// refuses this backend". Through the production scan, not a hand-built
    /// check; the node-present, still-underivable case is the control that
    /// keeps its warning, and a proven wrong pairing is untouched.
    #[test]
    fn config_check_calls_a_detached_drive_a_note_and_a_broken_one_a_warning() {
        let tmp = tempfile::TempDir::new().unwrap();
        let present = tmp.path().join("nst-present");
        std::fs::File::create(&present).unwrap();
        let config_for = |tape: &str| {
            toml::from_str::<crate::config::Config>(&format!(
                "[[backends.lto]]\nname = \"drive\"\ndevice_tape = \"{tape}\"\n\
                 generation = \"LTO-6\"\n"
            ))
            .unwrap()
        };
        let line_for = |cfg: &crate::config::Config| {
            let checks = crate::policy::depth_check::scan_tape_devices(cfg);
            assert_eq!(checks.len(), 1);
            assert!(
                checks[0].pairing_problem.is_some(),
                "the scan still reports the problem (the JSON and the write refusal keep it)"
            );
            describe_device_check(&checks[0])
        };

        let detached = line_for(&config_for(
            tmp.path().join("nst-not-attached").to_str().unwrap(),
        ));
        assert!(detached.starts_with("note: "), "{detached}");
        assert!(detached.contains("isn't attached"), "{detached}");
        assert!(
            detached.contains("device_sg is not set"),
            "it still says what is missing: {detached}"
        );
        assert!(!detached.contains("warning"), "{detached}");
        assert!(!detached.contains("volume write refuses"), "{detached}");

        // The node is there and the kernel cannot name its sg node: that is
        // a problem the operator has to fix, and it stays a warning.
        let broken = line_for(&config_for(present.to_str().unwrap()));
        assert!(broken.starts_with("warning: "), "{broken}");
        assert!(
            broken.contains("volume write refuses this drive"),
            "{broken}"
        );
    }

    #[test]
    fn config_check_names_the_host_check_limits_and_where_they_come_from() {
        let line = describe_host_check(false, &HostCheckConfig::default());
        assert!(line.contains("defaults, no [host_check] table"), "{line}");
        assert!(line.contains("units none"), "{line}");
        assert!(
            line.contains("cargo, rustc, docker, Runner.Worker"),
            "{line}"
        );
        assert!(line.contains("min available 2048 MiB"), "{line}");

        let hc = HostCheckConfig {
            contender_units: vec!["homorg-db-suite.timer".into()],
            ..HostCheckConfig::default()
        };
        let line = describe_host_check(true, &hc);
        assert!(line.starts_with("host check ([host_check])"), "{line}");
        assert!(line.contains("units homorg-db-suite.timer"), "{line}");
    }
}
