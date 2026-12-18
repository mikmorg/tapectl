//! Advisory scan for keys present in `config.toml` that no struct declares.
//!
//! Distinct from [`crate::policy::decorative`], which surfaces keys that ARE
//! parsed but have no reader yet. These are never parsed at all. Since issue
//! #171 an unknown key is a hard load error, so `config check` already reports
//! it as a problem; what this scan adds is `[defaults]`-scoped wording. A key
//! 1.x renamed (`min_copies_for_tape_only`, …) has no hint of its own since
//! 2.0 (ADR-0012 item 258(d)): it is an unknown key like any other.
//!
//! Advisory only, like every other scan here: it never changes `config check`'s
//! exit code (ADR-0004's spirit — reporting, not blocking).
//!
//! This reads the raw TOML text rather than a `Config`, because by the time
//! serde is done the evidence is gone.

/// One key found in the file that no struct field claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownKeyHit {
    /// Dotted path as the user would write it, e.g.
    /// `defaults.min_copies_for_tape_only`.
    pub key: String,
}

/// Fields `DefaultsConfig` actually declares.
///
/// Kept as a literal list, and pinned by a test that fails if `DefaultsConfig`
/// gains or loses a field — otherwise a new setting would be reported as
/// "unknown" the day it is added, which is worse than not scanning at all.
/// (That pin is exactly what caught `hash`'s removal, issue #172: it had no
/// reader at all and is gone from `DefaultsConfig`, not merely unlisted here.)
const DEFAULTS_FIELDS: &[&str] = &[
    "slice_size",
    "compression",
    "compression_level",
    "checksum_mode",
    "encrypt",
    "preserve_xattrs",
    "preserve_acls",
    "dirty_on_metadata_change",
    "global_excludes",
    "large_file_warn_threshold",
    "min_copies",
    "min_locations",
    "warehouse_copies",
    "verify_interval_days",
    "copies_at",
    "drill_interval_days",
];

/// Every unknown key in the `[defaults]` table of `toml_text`.
///
/// Scoped to `[defaults]` on purpose. A whole-file unknown-key scan would need
/// the full schema of every table and would false-positive on the commented
/// example `init` writes and on any table this list does not track; `[defaults]`
/// is where the confusable knobs live.
pub fn scan(toml_text: &str) -> Vec<UnknownKeyHit> {
    let mut out = Vec::new();
    let mut in_defaults = false;

    for line in toml_text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            // Any new table header ends [defaults]. Matching the header exactly
            // keeps `[defaults.something]` from being treated as the same table.
            in_defaults = trimmed == "[defaults]";
            continue;
        }
        if !in_defaults {
            continue;
        }
        let Some((key, _)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"');
        if !key.is_empty() && !DEFAULTS_FIELDS.contains(&key) {
            out.push(UnknownKeyHit {
                key: format!("defaults.{key}"),
            });
        }
    }
    out
}

/// The advisory line for one hit. Pure, so `config check`'s text and `--json`
/// arms cannot drift apart.
pub fn describe(hit: &UnknownKeyHit) -> String {
    // NOT "silently ignored" — that was true before #171 made unknown keys a
    // hard load error. Saying it now contradicts the refusal printed inches
    // above this line in the same `config check` output, and would send an
    // operator looking for a subtle behaviour change when the config simply
    // will not load.
    format!(
        "[defaults].{} is not a recognised setting — the config will not load while \
         it is present; check the spelling, or remove it.",
        hit.key.trim_start_matches("defaults."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The old tape-only names (renamed by #348 in 1.x) are unknown keys now:
    /// reported like any other, with no rename hint, and the new names are
    /// real fields that report nothing.
    #[test]
    fn the_old_tape_only_names_are_reported_as_unknown_keys() {
        let hits = scan(
            "[defaults]\nmin_copies_for_tape_only = 2\nmin_locations_for_tape_only = 2\n\
             slice_size = \"10G\"\n",
        );
        assert_eq!(
            hits,
            vec![
                UnknownKeyHit {
                    key: "defaults.min_copies_for_tape_only".into()
                },
                UnknownKeyHit {
                    key: "defaults.min_locations_for_tape_only".into()
                },
            ]
        );
        for hit in &hits {
            let msg = describe(hit);
            assert!(msg.contains("is not a recognised setting"), "{msg}");
            assert!(!msg.contains("renamed"), "{msg}");
        }
        assert!(scan("[defaults]\nmin_copies = 2\nmin_locations = 2\n").is_empty());
    }

    #[test]
    fn every_real_defaults_field_is_accepted() {
        let body: String = DEFAULTS_FIELDS
            .iter()
            .map(|f| format!("{f} = 0\n"))
            .collect();
        assert!(scan(&format!("[defaults]\n{body}")).is_empty());
    }

    /// `min_copies` is legitimate on an archive set, and the commented example
    /// `init` writes must not be mistaken for live configuration.
    #[test]
    fn keys_outside_defaults_and_commented_lines_are_ignored() {
        let text = "\
[[archive_sets]]
name = \"critical\"
min_copies = 3

[defaults]
slice_size = \"10G\"
# min_copies = 9

[packing]
min_copies = 5
";
        assert!(scan(text).is_empty(), "{:?}", scan(text));
    }

    /// `[defaults] verify_interval_days` (issue #453) is pinned here with a
    /// non-default value, written and scanned.
    #[test]
    fn a_serialized_config_with_the_optional_defaults_set_reports_nothing() {
        let mut cfg = crate::config::Config::default();
        cfg.defaults.verify_interval_days = 365;
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("verify_interval_days = 365"), "{text}");
        assert!(
            scan(&text).is_empty(),
            "DEFAULTS_FIELDS lacks an optional [defaults] key: {:?}",
            scan(&text)
        );
    }

    /// #493: `[defaults] copies_at` is a real key in both its spellings. The
    /// inline table is scanned as a `copies_at` key; the `[defaults.copies_at]`
    /// table (how a serialized config writes it) ends `[defaults]`, so its
    /// location names are never mistaken for `[defaults]` keys.
    #[test]
    fn defaults_copies_at_is_known_inline_and_as_a_table() {
        let inline = "[defaults]\ncopies_at = { home = 1, offsite = 1 }\n";
        assert!(scan(inline).is_empty(), "{:?}", scan(inline));
        let mut cfg = crate::config::Config::default();
        cfg.defaults.copies_at.insert("home".into(), 1);
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("[defaults.copies_at]"), "{text}");
        assert!(scan(&text).is_empty(), "{:?}", scan(&text));
    }

    /// A serialized real config must be clean, or `config check` would warn
    /// about the file it just wrote. This is the guard that keeps
    /// DEFAULTS_FIELDS honest when DefaultsConfig gains a field.
    #[test]
    fn a_freshly_serialized_default_config_reports_nothing() {
        let text = toml::to_string_pretty(&crate::config::Config::default()).unwrap();
        assert!(
            scan(&text).is_empty(),
            "DEFAULTS_FIELDS is out of sync with DefaultsConfig: {:?}",
            scan(&text)
        );
    }

    /// The names `DefaultsConfig` declares, as its own `deny_unknown_fields`
    /// error lists them (`unknown field `x`, expected one of `a`, `b``).
    /// Read from the deserializer and not from a serialised value: TOML
    /// omits a `None`, so a serialised value never shows an Option field a
    /// hand-filled helper forgot to set (review round 9 A3).
    fn serialized_defaults_keys() -> std::collections::BTreeSet<String> {
        let err = toml::from_str::<crate::config::DefaultsConfig>("zz_not_a_key = 1")
            .expect_err("an unknown key is refused");
        let message = err.message();
        let listed = message
            .split_once("expected ")
            .expect("the error lists the known fields")
            .1;
        let names: std::collections::BTreeSet<String> = listed
            .split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect();
        assert!(
            names.contains("slice_size") && names.len() > 2,
            "positive control: the list was read: {message}"
        );
        names
    }

    /// DEFAULTS_FIELDS is exactly the struct's fields. Positive control: the
    /// comparison sees a list that lacks one (the 2.0 omission of
    /// `compression_level` and `drill_interval_days`).
    #[test]
    fn defaults_fields_matches_the_real_struct() {
        let real = serialized_defaults_keys();
        let listed: std::collections::BTreeSet<String> =
            DEFAULTS_FIELDS.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            listed, real,
            "DEFAULTS_FIELDS is out of sync with DefaultsConfig"
        );
        assert!(real.contains("compression_level") && real.contains("drill_interval_days"));
        let mut short = listed.clone();
        short.remove("drill_interval_days");
        assert_ne!(short, real, "the comparison cannot see a missing field");
    }

    /// `config check` must not call a loadable config unloadable.
    #[test]
    fn the_optional_defaults_keys_are_known() {
        assert!(scan("[defaults]\ncompression_level = 3\ndrill_interval_days = 30\n").is_empty());
    }
}
