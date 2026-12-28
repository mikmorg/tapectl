//! Step 7 of 13, `locations`: locations.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: the places (default `home`, `offsite`), and `defaults.copies_at`
//! > armed when this run added them and config names none
//! >
//! > Done when: two exist
//! >
//! > Was: 10
//!
//! Places a flag or the answers file names are each to exist. When no one
//! names any, two are wanted: a host with two of its own gets none of the
//! defaults. With `copies_at` set, `audit` names a unit with no copy at either
//! place (ADR-0012 item 365); a config that names one keeps it.

use super::super::answers::{LocationSpec, Source, DEFAULT_LOCATIONS};
use super::super::service::DirProbe;
use super::super::state::{CatalogFacts, CatalogState, NotTheDocument};
use super::super::{ServiceSide, SetupError};
use super::{Cx, Step, StepError, StepState};

/// Step 7, `locations`.
pub struct Locations;

/// Why step 7 stopped.
#[derive(Debug, thiserror::Error)]
pub enum LocationsRefusal {
    /// The places are there and `copies_at` is not: a later run, which adds
    /// no place, does not set it.
    #[error(
        "the locations are there, but {what} was not set (the reason is above). Once that is \
         put right, set it yourself, since the next run of setup does not: {}",
        commands.join("; ")
    )]
    NotArmed {
        /// The key that failed.
        what: String,
        /// What is left to run.
        commands: Vec<String>,
    },
}

/// Why a step that needs the archive's catalog cannot go on.
#[derive(Debug, thiserror::Error)]
pub enum CatalogRefusal {
    /// There is none.
    #[error(
        "this host's archive has no catalog yet: run `tapectl setup --system` again; its keys \
         step makes it"
    )]
    NotMade,

    /// There is one and it cannot be read.
    #[error(
        "the catalog cannot be read ({why}), so what it holds is not known and nothing is added \
         to it: `tapectl-op db fsck` says more"
    )]
    Unreadable {
        /// Why.
        why: String,
    },

    /// A newer tapectl made it.
    #[error(
        "the catalog is a newer tapectl's (schema {schema}; this one knows {latest}): install \
         that version again, and run setup with it"
    )]
    Newer {
        /// The catalog's schema.
        schema: i64,
        /// This program's.
        latest: i64,
    },
}

/// What the catalog holds. `None`: there is none yet, or no one could be
/// asked (a dry run of a host the first steps were not run on). One that
/// cannot be read is a refusal, never "it holds nothing".
pub(super) fn catalog<'c>(cx: &'c Cx) -> Result<Option<&'c CatalogFacts>, StepError> {
    match &cx.state.catalog {
        CatalogState::Unreadable { why } => Err(StepError::refused(CatalogRefusal::Unreadable {
            why: why.clone(),
        })),
        CatalogState::Newer { schema, latest } => Err(StepError::refused(CatalogRefusal::Newer {
            schema: *schema,
            latest: *latest,
        })),
        _ => Ok(cx.state.archive.as_ref()),
    }
}

/// [`catalog`], for a step that runs: it must be there.
pub(super) fn catalog_now<'c>(cx: &'c Cx) -> Result<&'c CatalogFacts, StepError> {
    catalog(cx)?.ok_or_else(|| StepError::refused(CatalogRefusal::NotMade))
}

/// What the service user can do at `path` (`setup-service probe-dir`). For a
/// path that is a file the answer is [`DirProbe::NotAFolder`] naming it: it is
/// there, and every folder above it lets the service user through.
pub(super) fn probe_dir(cx: &mut Cx, path: &str) -> Result<DirProbe, StepError> {
    let out = cx.service_ok(&["setup-service", "probe-dir", path])?;
    serde_json::from_str(&out)
        .map_err(|e| StepError::from(SetupError::from(NotTheDocument::from(e))))
}

/// What the step would do.
#[derive(Debug, Default)]
struct Plan {
    /// The places to add, in order.
    add: Vec<LocationSpec>,
    /// The two places to arm, when both will be there and none is armed.
    arm: Option<[String; 2]>,
}

fn plan(cx: &Cx, there: &[String]) -> Plan {
    let asked = &cx.answers.locations;
    let is_there = |name: &str| there.iter().any(|t| t == name);
    let mut add: Vec<LocationSpec> = asked
        .value
        .iter()
        .filter(|location| !is_there(location.name.as_str()))
        .cloned()
        .collect();
    let mut order: Vec<String> = asked
        .value
        .iter()
        .map(|location| location.name.to_string())
        .collect();
    if asked.source == Source::Default {
        // Two are wanted, whatever they are called: the last of the defaults
        // is the one away from here, which a host with one place lacks.
        let short = DEFAULT_LOCATIONS.len().saturating_sub(there.len());
        let spare = add.len().saturating_sub(short);
        add.drain(..spare);
        order = there.to_vec();
        order.extend(add.iter().map(|location| location.name.to_string()));
    }
    let armed = cx
        .state
        .config
        .facts()
        .is_some_and(|config| !config.copies_at.is_empty());
    let arm = match &order[..] {
        [first, second, ..] if !add.is_empty() && !armed => Some([first.clone(), second.clone()]),
        _ => None,
    };
    Plan { add, arm }
}

fn add_args(location: &LocationSpec) -> Vec<&str> {
    let mut args = vec!["location", "add", location.name.as_str()];
    if let Some(description) = &location.description {
        args.extend(["--description", description.as_str()]);
    }
    args
}

/// Whether `config set` takes `name` as a key without quoting it.
fn is_bare_key(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn arm_keys(places: &[String; 2]) -> [String; 2] {
    [0, 1].map(|i| format!("defaults.copies_at.{}", places[i]))
}

/// The line for places whose names `config set` cannot take.
fn by_hand(places: &[String; 2]) -> String {
    format!(
        "to have audit hold every unit to both places, set [defaults] copies_at = \
         {{ {:?} = 1, {:?} = 1 }} in config.toml by hand",
        places[0], places[1]
    )
}

/// `copies_at`: one copy at each place.
fn arm(cx: &mut Cx, places: &[String; 2]) -> Result<(), StepError> {
    if !places.iter().all(|name| is_bare_key(name)) {
        cx.say(&format!("  note: {}", by_hand(places)));
        return Ok(());
    }
    let keys = arm_keys(places);
    for (i, key) in keys.iter().enumerate() {
        if !cx.host.service(&["config", "set", key, "1"])?.success() {
            return Err(StepError::refused(LocationsRefusal::NotArmed {
                what: key.clone(),
                commands: keys[i..]
                    .iter()
                    .map(|key| format!("`tapectl-op config set {key} 1`"))
                    .collect(),
            }));
        }
    }
    cx.say(&format!(
        "  config.toml asks for one copy at {} and one at {}: audit names a unit that lacks \
         either",
        places[0], places[1]
    ));
    Ok(())
}

impl Step for Locations {
    fn name(&self) -> &'static str {
        "locations"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        if cx.service_side != ServiceSide::Ready {
            let names: Vec<&str> = cx
                .answers
                .locations
                .value
                .iter()
                .map(|location| location.name.as_str())
                .collect();
            return Ok(StepState::Todo(vec![format!(
                "add the locations that are missing ({}); which are there is not known until \
                 step 1 has run",
                names.join(", ")
            )]));
        }
        let there = names(catalog(cx)?);
        let plan = plan(cx, &there);
        if plan.add.is_empty() {
            return Ok(StepState::Done(format!("{} there", listed(&there))));
        }
        let mut lines: Vec<String> = plan
            .add
            .iter()
            .map(|location| cx.host.service_line(&add_args(location)))
            .collect();
        if let Some(places) = &plan.arm {
            if places.iter().all(|name| is_bare_key(name)) {
                for key in arm_keys(places) {
                    lines.push(cx.host.service_line(&["config", "set", &key, "1"]));
                }
            } else {
                lines.push(format!("say: {}", by_hand(places)));
            }
        }
        Ok(StepState::Todo(lines))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        let mut there = names(Some(catalog_now(cx)?));
        let mut plan = plan(cx, &there);
        if let Some(places) = &plan.arm {
            // The two that are armed first: a stop after them leaves nothing
            // that the next run would not see.
            plan.add
                .sort_by_key(|location| !places.iter().any(|p| p == location.name.as_str()));
        }
        for location in &plan.add {
            cx.service_ok(&add_args(location))?;
            cx.say(&format!("  added the location {}", location.name));
            there.push(location.name.to_string());
            if let Some(places) = plan
                .arm
                .take_if(|two| two.iter().all(|p| there.contains(p)))
            {
                arm(cx, &places)?;
            }
        }
        Ok(())
    }
}

fn names(catalog: Option<&CatalogFacts>) -> Vec<String> {
    catalog
        .map(|facts| facts.locations.iter().map(|l| l.name.clone()).collect())
        .unwrap_or_default()
}

fn listed(names: &[String]) -> String {
    let verb = if names.len() == 1 { "is" } else { "are" };
    format!("{} {verb}", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::super::super::host::Output;
    use super::super::host_values::testing::World;
    use super::*;
    use crate::setup::Mode;

    fn script_defaults(world: &mut World) {
        world.service_ok(&["location", "add", "home"]);
        world.service_ok(&["location", "add", "offsite"]);
        world.service_ok(&["config", "set", "defaults.copies_at.home", "1"]);
        world.service_ok(&["config", "set", "defaults.copies_at.offsite", "1"]);
    }

    const DEFAULTS: [&str; 4] = [
        "location add home",
        "location add offsite",
        "config set defaults.copies_at.home 1",
        "config set defaults.copies_at.offsite 1",
    ];

    #[test]
    fn a_fresh_archive_gets_both_places_and_a_copy_asked_for_at_each() {
        for mode in [Mode::Ask, Mode::Yes] {
            let mut world = World::made();
            world.mode = mode;
            script_defaults(&mut world);
            world.run(&Locations).unwrap();
            assert_eq!(world.commands(), DEFAULTS);
        }
    }

    #[test]
    fn a_dry_run_says_the_same_commands_and_runs_none() {
        let mut world = World::made();
        world.mode = Mode::DryRun;
        let lines = world.todo(&Locations);
        assert_eq!(world.short(&lines), DEFAULTS);
        assert!(world.commands().is_empty());

        // Before step 5 has made the catalog, the same.
        world.state.archive = None;
        world.state.catalog = CatalogState::Absent;
        let lines = world.todo(&Locations);
        assert_eq!(world.short(&lines), DEFAULTS);
    }

    #[test]
    fn a_dry_run_that_could_not_ask_never_says_none_are_there() {
        let mut world = World::not_ready();
        let lines = world.todo(&Locations);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("not known until step 1 has run"),
            "{lines:?}"
        );
        assert!(world.commands().is_empty());
    }

    #[test]
    fn two_places_of_the_host_s_own_are_enough_when_no_one_names_any() {
        let mut world = World::made();
        world.locations(&["home2-rack", "bank"]);
        assert_eq!(world.done(&Locations), "home2-rack, bank are there");
        assert!(world.commands().is_empty());
    }

    #[test]
    fn a_host_with_one_place_gets_one_more() {
        for (has, adds) in [
            ("rack", "offsite"),
            ("home", "offsite"),
            ("offsite", "home"),
        ] {
            let mut world = World::made();
            world.locations(&[has]);
            world.service_ok(&["location", "add", adds]);
            let keys = [has, adds].map(|name| format!("defaults.copies_at.{name}"));
            for key in &keys {
                world.service_ok(&["config", "set", key, "1"]);
            }
            world.run(&Locations).unwrap();
            assert_eq!(
                world.commands(),
                [
                    format!("location add {adds}"),
                    format!("config set {} 1", keys[0]),
                    format!("config set {} 1", keys[1]),
                ]
            );
        }
    }

    const TWO: &str =
        "[[location]]\nname = \"home2-rack\"\ndescription = \"the shelf beside it\"\n\
                       [[location]]\nname = \"offsite\"\n[[location]]\nname = \"bank\"\n";

    #[test]
    fn named_places_are_added_with_their_descriptions_and_the_first_two_are_armed() {
        let mut world = World::made();
        world.file(TWO);
        // One is there from a run that stopped: only the others are added.
        world.locations(&["bank"]);
        world.service_ok(&[
            "location",
            "add",
            "home2-rack",
            "--description",
            "the shelf beside it",
        ]);
        world.service_ok(&["location", "add", "offsite"]);
        world.service_ok(&["config", "set", "defaults.copies_at.home2-rack", "1"]);
        world.service_ok(&["config", "set", "defaults.copies_at.offsite", "1"]);
        world.run(&Locations).unwrap();
        assert_eq!(
            world.commands(),
            [
                "location add home2-rack --description 'the shelf beside it'",
                "location add offsite",
                "config set defaults.copies_at.home2-rack 1",
                "config set defaults.copies_at.offsite 1",
            ]
        );
        world.locations(&["bank", "home2-rack", "offsite"]);
        world.done(&Locations);
    }

    #[test]
    fn a_copies_at_the_config_names_is_kept() {
        let mut world = World::made();
        world.config().copies_at.insert("bank".into(), 2);
        world.service_ok(&["location", "add", "home"]);
        world.service_ok(&["location", "add", "offsite"]);
        world.run(&Locations).unwrap();
        assert_eq!(
            world.commands(),
            ["location add home", "location add offsite"]
        );
    }

    #[test]
    fn a_name_config_set_cannot_take_is_left_to_the_person() {
        let mut world = World::made();
        world.flags.location = vec!["my shelf".into(), "bank".into()];
        world.service_ok(&["location", "add", "my shelf"]);
        world.service_ok(&["location", "add", "bank"]);
        world.run(&Locations).unwrap();
        assert_eq!(
            world.commands(),
            ["location add 'my shelf'", "location add bank"]
        );
        assert!(world
            .said()
            .contains("copies_at = { \"my shelf\" = 1, \"bank\" = 1 }"));
    }

    #[test]
    fn a_copies_at_that_fails_names_what_is_left_to_run() {
        let mut world = World::made();
        world.service_ok(&["location", "add", "home"]);
        world.service_ok(&["location", "add", "offsite"]);
        world.service_ok(&["config", "set", "defaults.copies_at.home", "1"]);
        world.host.script_service(
            &["config", "set", "defaults.copies_at.offsite", "1"],
            Output::exited(2, ""),
        );
        let err = world.run(&Locations).unwrap_err();
        let Some(LocationsRefusal::NotArmed { what, commands }) = err.refusal() else {
            panic!("{err}");
        };
        assert_eq!(what, "defaults.copies_at.offsite");
        assert_eq!(
            commands,
            &["`tapectl-op config set defaults.copies_at.offsite 1`"]
        );
    }

    #[test]
    fn a_catalog_that_cannot_be_read_is_never_one_with_no_place() {
        let mut world = World::made();
        world.state.archive = None;
        world.state.catalog = CatalogState::Unreadable { why: "bad".into() };
        let err = world.state_of(&Locations).unwrap_err();
        assert!(matches!(
            err.refusal(),
            Some(CatalogRefusal::Unreadable { .. })
        ));
        world.state.catalog = CatalogState::Newer {
            schema: 99,
            latest: 40,
        };
        let err = world.state_of(&Locations).unwrap_err();
        assert!(matches!(
            err.refusal(),
            Some(CatalogRefusal::Newer { schema: 99, .. })
        ));
        world.state.catalog = CatalogState::Absent;
        let err = world.run(&Locations).unwrap_err();
        assert!(matches!(err.refusal(), Some(CatalogRefusal::NotMade)));
        assert!(world.commands().is_empty());
    }
}
