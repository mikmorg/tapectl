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
//!
//! `copies_at` is set before the last of the two places is added, that
//! place's own key first: wherever a run stops, a place is still missing, so
//! the next run goes on, and a `copies_at` that names no place but a missing
//! one is a run's that stopped and not the operator's.

use std::collections::BTreeMap;

use super::super::answers::{LocationSpec, Source, DEFAULT_LOCATIONS};
use super::super::service::DirProbe;
use super::super::state::{CatalogFacts, CatalogState, NotTheDocument};
use super::super::values::LocationName;
use super::super::{ServiceSide, SetupError};
use super::{Cx, Step, StepError, StepState};
use crate::setup::Mode;

/// Step 7, `locations`.
pub struct Locations;

/// Why step 7 stopped.
#[derive(Debug, thiserror::Error)]
pub enum LocationsRefusal {
    /// `copies_at` was not set. The last place is added after it, so the next
    /// run still has one to add, and sets it.
    #[error(
        "{key} was not set (the reason is above), so the location {place} was not added yet. \
         Put that right and run this again: it goes on from here"
    )]
    NotArmed {
        /// The key that failed.
        key: String,
        /// The place that waits for it.
        place: String,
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
    /// What is set in `copies_at` before the last of its two places is added.
    arm: Option<Arming>,
}

/// `copies_at`: one copy at each of two places.
#[derive(Debug)]
struct Arming {
    /// The two.
    places: [String; 2],
    /// The one of them that is added last.
    before: String,
    /// The ones whose key is to be set, in order.
    set: Vec<String>,
}

fn copies_at(cx: &Cx) -> BTreeMap<String, i64> {
    let config = cx.state.config.facts();
    config
        .map(|config| config.copies_at.clone())
        .unwrap_or_default()
}

/// The places that are missing of two, whatever they are called. The one a
/// stopped run named in `copies_at` comes first; then the defaults, of which
/// the last is the one away from here, which a host with one place lacks.
fn missing_of_two(cx: &Cx, there: &[String]) -> Vec<LocationSpec> {
    let mut names: Vec<String> = Vec::new();
    if there.len() == 1 {
        names.extend(copies_at(cx).into_keys());
        names.extend(DEFAULT_LOCATIONS.iter().rev().map(|name| name.to_string()));
    } else {
        names.extend(DEFAULT_LOCATIONS.iter().map(|name| name.to_string()));
    }
    names
        .into_iter()
        .filter(|name| !there.contains(name))
        .filter_map(|name| LocationName::new("--location", &name).ok())
        .map(|name| LocationSpec {
            name,
            description: None,
        })
        .take(DEFAULT_LOCATIONS.len().saturating_sub(there.len()))
        .collect()
}

fn missing(cx: &Cx, there: &[String]) -> Vec<LocationSpec> {
    let asked = &cx.answers.locations;
    if asked.source == Source::Default {
        return missing_of_two(cx, there);
    }
    asked
        .value
        .iter()
        .filter(|location| !there.iter().any(|t| t == location.name.as_str()))
        .cloned()
        .collect()
}

/// `add`, in the order it is run, with what is armed on the way.
fn plan(cx: &Cx, there: &[String], mut add: Vec<LocationSpec>) -> Plan {
    let name = |location: &LocationSpec| location.name.to_string();
    let asked = &cx.answers.locations;
    let order: Vec<String> = if asked.source == Source::Default {
        there.iter().cloned().chain(add.iter().map(name)).collect()
    } else {
        asked.value.iter().map(name).collect()
    };
    let [first, second, ..] = &order[..] else {
        return Plan { add, arm: None };
    };
    let places = [first.clone(), second.clone()];
    // The two come before any other: then what is armed is armed on the way
    // to a place that is still missing.
    add.sort_by_key(|location| !places.contains(&name(location)));
    let last = add.iter().map(name).rfind(|name| places.contains(name));
    let Some(before) = last else {
        // Both are the host's own.
        return Plan { add, arm: None };
    };
    let has = copies_at(cx);
    let a_stopped_run_s = has.contains_key(&before)
        && has
            .iter()
            .all(|(name, copies)| places.contains(name) && *copies == 1);
    if !has.is_empty() && !a_stopped_run_s {
        return Plan { add, arm: None };
    }
    let mut set = places.to_vec();
    set.sort_by_key(|name| *name != before);
    set.retain(|name| !has.contains_key(name));
    let arm = (!set.is_empty()).then_some(Arming {
        places,
        before,
        set,
    });
    Plan { add, arm }
}

/// Ask what the places are called that no one has named: a location can be
/// renamed later and not removed. `add` holds the names Enter takes.
fn ask_names(
    cx: &mut Cx,
    there: &[String],
    add: Vec<LocationSpec>,
) -> Result<Vec<LocationSpec>, StepError> {
    let mut places = there.to_vec();
    let mut named = Vec::new();
    for default in add {
        // Unless it is the name that was just given to another.
        let default = if places.iter().any(|place| place == default.name.as_str()) {
            missing_of_two(cx, &places)
                .into_iter()
                .next()
                .unwrap_or(default)
        } else {
            default
        };
        if copies_at(cx).contains_key(default.name.as_str()) {
            // A stopped run's name for it: another now would leave copies_at
            // asking for a copy at a place that is not there.
            cx.say(&format!(
                "  config.toml asks for a copy at {} already, so that is the place added",
                default.name
            ));
            places.push(default.name.to_string());
            named.push(default);
            continue;
        }
        let question = match places.is_empty() {
            true => "The first place cartridges are kept".to_string(),
            false => format!("Another place, away from {}", places.join(" and ")),
        };
        let name = loop {
            let enter = Some(default.name.as_str());
            let Some(text) = cx.ask_text(&question, enter, "--location NAME")? else {
                break default.name.clone();
            };
            let name = LocationName::new("--location", &text)?;
            if !places.iter().any(|place| place == name.as_str()) {
                break name;
            }
            cx.say(&format!("  {name} is there already: name another place"));
        };
        places.push(name.to_string());
        named.push(LocationSpec {
            name,
            description: None,
        });
    }
    Ok(named)
}

/// The names in `copies_at` that are no location: tapectl refuses to work out
/// a unit's policy with one.
fn unknown_places(cx: &Cx, there: &[String]) -> Vec<String> {
    copies_at(cx)
        .into_keys()
        .filter(|name| !there.contains(name))
        .map(|name| {
            format!(
                "config.toml's copies_at names {name}, which is no location here: add it with \
                 `tapectl-op location add {}`, or take it out of copies_at",
                crate::unit::shell_word(&name)
            )
        })
        .collect()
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

/// The line for places whose names `config set` cannot take.
fn by_hand(places: &[String; 2]) -> String {
    format!(
        "to have audit hold every unit to both places, set [defaults] copies_at = \
         {{ {:?} = 1, {:?} = 1 }} in config.toml by hand",
        places[0], places[1]
    )
}

impl Arming {
    /// The keys to set; `None` when `config set` cannot take them all.
    fn keys(&self) -> Option<Vec<String>> {
        self.places.iter().all(|name| is_bare_key(name)).then(|| {
            self.set
                .iter()
                .map(|name| format!("defaults.copies_at.{name}"))
                .collect()
        })
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        let Some(keys) = self.keys() else {
            cx.say(&format!("  note: {}", by_hand(&self.places)));
            return Ok(());
        };
        for key in keys {
            if !cx.host.service(&["config", "set", &key, "1"])?.success() {
                return Err(StepError::refused(LocationsRefusal::NotArmed {
                    key,
                    place: self.before.clone(),
                }));
            }
        }
        cx.say(&format!(
            "  config.toml asks for one copy at {} and one at {}: audit names a unit that lacks \
             either",
            self.places[0], self.places[1]
        ));
        Ok(())
    }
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
        let add = missing(cx, &there);
        if add.is_empty() {
            let mut note = format!("{} there", listed(&there));
            for unknown in unknown_places(cx, &there) {
                note.push_str(&format!("; note: {unknown}"));
            }
            return Ok(StepState::Done(note));
        }
        let plan = plan(cx, &there, add);
        let mut lines = Vec::new();
        for location in &plan.add {
            if let Some(arm) = &plan.arm {
                if arm.before == location.name.as_str() {
                    match arm.keys() {
                        Some(keys) => lines.extend(
                            keys.iter()
                                .map(|key| cx.host.service_line(&["config", "set", key, "1"])),
                        ),
                        None => lines.push(format!("say: {}", by_hand(&arm.places))),
                    }
                }
            }
            lines.push(cx.host.service_line(&add_args(location)));
        }
        Ok(StepState::Todo(lines))
    }

    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        let mut there = names(Some(catalog_now(cx)?));
        let mut add = missing(cx, &there);
        if cx.mode == Mode::Ask && cx.answers.locations.source == Source::Default {
            add = ask_names(cx, &there, add)?;
        }
        let plan = plan(cx, &there, add);
        for location in &plan.add {
            if let Some(arm) = &plan.arm {
                if arm.before == location.name.as_str() {
                    arm.run(cx)?;
                }
            }
            cx.service_ok(&add_args(location))?;
            cx.say(&format!("  added the location {}", location.name));
            there.push(location.name.to_string());
        }
        for unknown in unknown_places(cx, &there) {
            cx.say(&format!("  note: {unknown}"));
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

    fn script_defaults(world: &mut World) {
        world.input = "\n\n".into();
        world.service_ok(&["location", "add", "home"]);
        world.service_ok(&["location", "add", "offsite"]);
        world.service_ok(&["config", "set", "defaults.copies_at.home", "1"]);
        world.service_ok(&["config", "set", "defaults.copies_at.offsite", "1"]);
    }

    const DEFAULTS: [&str; 4] = [
        "location add home",
        "config set defaults.copies_at.offsite 1",
        "config set defaults.copies_at.home 1",
        "location add offsite",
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
            world.input = "\n".into();
            world.service_ok(&["location", "add", adds]);
            let keys = [has, adds].map(|name| format!("defaults.copies_at.{name}"));
            for key in &keys {
                world.service_ok(&["config", "set", key, "1"]);
            }
            world.run(&Locations).unwrap();
            assert_eq!(
                world.commands(),
                [
                    format!("config set {} 1", keys[1]),
                    format!("config set {} 1", keys[0]),
                    format!("location add {adds}"),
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
                "config set defaults.copies_at.offsite 1",
                "config set defaults.copies_at.home2-rack 1",
                "location add offsite",
            ]
        );
        world.locations(&["bank", "home2-rack", "offsite"]);
        world.done(&Locations);
    }

    #[test]
    fn a_copies_at_the_config_names_is_kept() {
        let mut world = World::made();
        world.input = "\n\n".into();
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

    /// Wherever a run stops, the next one ends where one run would have.
    #[test]
    fn a_run_that_stops_anywhere_is_finished_by_the_next() {
        for mode in [Mode::Ask, Mode::Yes] {
            for done in 0..DEFAULTS.len() {
                let mut world = World::made();
                script_defaults(&mut world);
                world.mode = mode;
                if done > 0 {
                    world.locations(&["home"]);
                }
                for place in ["offsite", "home"].iter().take(done.saturating_sub(1)) {
                    world.config().copies_at.insert(place.to_string(), 1);
                }
                world.run(&Locations).unwrap();
                assert_eq!(world.commands(), DEFAULTS[done..], "{mode:?}");
            }
        }
    }

    /// The name a person typed before the run stopped is not replaced by a
    /// default.
    #[test]
    fn the_place_a_stopped_run_was_adding_is_the_one_added() {
        let mut world = World::made();
        world.mode = Mode::Yes;
        world.locations(&["shelf"]);
        world.config().copies_at.insert("vault".into(), 1);
        world.service_ok(&["config", "set", "defaults.copies_at.shelf", "1"]);
        world.service_ok(&["location", "add", "vault"]);
        world.run(&Locations).unwrap();
        assert_eq!(
            world.commands(),
            [
                "config set defaults.copies_at.shelf 1",
                "location add vault"
            ]
        );
    }

    /// A person is not asked for another name either: config.toml would go on
    /// naming a place that is not there, and tapectl refuses such a policy.
    #[test]
    fn a_copies_at_that_names_no_place_is_never_left_unsaid() {
        let mut world = World::made();
        world.locations(&["home"]);
        for place in ["home", "offsite"] {
            world.config().copies_at.insert(place.into(), 1);
        }
        world.input = "vault\n".into();
        world.service_ok(&["location", "add", "offsite"]);
        world.run(&Locations).unwrap();
        assert_eq!(world.commands(), ["location add offsite"]);

        // Another run that names other places leaves it: that is said, now
        // and by every run after.
        let said = "copies_at names offsite, which is no location here: add it with \
                    `tapectl-op location add offsite`";
        world.flags.location = vec!["home".into(), "vault".into()];
        world.service_ok(&["location", "add", "vault"]);
        world.run(&Locations).unwrap();
        assert!(world.said().contains(said), "{}", world.said());
        world.locations(&["home", "vault"]);
        assert!(world.done(&Locations).contains(said));
    }

    #[test]
    fn a_person_is_asked_what_the_places_are_called() {
        let mut world = World::made();
        // The second answer names the first place again.
        world.input = "shelf\nshelf\nvault\n".into();
        world.service_ok(&["location", "add", "shelf"]);
        world.service_ok(&["config", "set", "defaults.copies_at.vault", "1"]);
        world.service_ok(&["config", "set", "defaults.copies_at.shelf", "1"]);
        world.service_ok(&["location", "add", "vault"]);
        world.run(&Locations).unwrap();
        assert_eq!(
            world.commands(),
            [
                "location add shelf",
                "config set defaults.copies_at.vault 1",
                "config set defaults.copies_at.shelf 1",
                "location add vault",
            ]
        );
        assert!(world.said().contains("shelf is there already"));

        // One that is no name is refused before anything is added.
        let mut world = World::made();
        world.input = "a=b\n".into();
        let err = world.run(&Locations).unwrap_err();
        assert!(matches!(err, StepError::Value(_)), "{err}");
        assert!(world.commands().is_empty());
    }

    /// A host with two places of its own and no `copies_at` chose that, as
    /// far as can be told: a third place arms nothing.
    #[test]
    fn a_third_place_arms_nothing() {
        let mut world = World::made();
        world.file(TWO);
        world.locations(&["home2-rack", "offsite"]);
        world.service_ok(&["location", "add", "bank"]);
        world.run(&Locations).unwrap();
        assert_eq!(world.commands(), ["location add bank"]);
    }

    #[test]
    fn a_copies_at_that_fails_leaves_a_place_for_the_next_run_to_add() {
        let mut world = World::made();
        world.host.script_service(
            &["config", "set", "defaults.copies_at.offsite", "1"],
            Output::exited(2, ""),
        );
        script_defaults(&mut world);
        let err = world.run(&Locations).unwrap_err();
        assert!(
            matches!(
                err.refusal(),
                Some(LocationsRefusal::NotArmed { key, place })
                    if key == "defaults.copies_at.offsite" && place == "offsite"
            ),
            "{err}"
        );
        assert_eq!(world.commands(), DEFAULTS[..2]);
        world.locations(&["home"]);
        world.input = "\n".into();
        world.run(&Locations).unwrap();
        assert_eq!(world.commands()[2..], DEFAULTS[1..]);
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
