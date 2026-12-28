//! Step 2 of 13, `tools`: tools.
//!
//! **Side: the operator's process.** Its row of the table in
//! `docs/design/v2.6-install-plan.md` 5.2 ("Was" is the step of
//! `first-run.sh`, or of `home2-prep.sh`, it replaces):
//!
//! > Does: the tar floor and the ACL proof (4.3); `age` at the pin in
//! > `/usr/lib/tapectl`; `sg_raw`, `sg_read_attr`, `mt`, `setfacl` on the
//! > service user's PATH
//! >
//! > Done when: all pass (always checked)
//! >
//! > Was: 2
//!
//! [`TOOLS`] is the program's one table of the tools a host needs and the
//! packages they come in (the guarantees ledger's G26). The step names what
//! is missing and installs nothing. `mtx` and `python3` are the rehearsal's
//! alone and only recommended by the package: without them the step says so
//! and passes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::places::SERVICE_USER;
use super::super::service::{AclFacts, TarProbe};
use super::super::state::NotTheDocument;
use super::super::values::{ArgumentPath, ValueError, Word};
use super::super::{ServiceSide, SetupError};
use super::{Cx, Step, StepError, StepState};
use crate::crypto::heir_age::HEIR_AGE;
use crate::setup::Mode;

/// Who needs a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// Staging: the GNU tar, judged by its floor and not by its name being
    /// on `PATH`, since config may name another.
    Writer,
    /// tapectl, or a tape's RESTORE.sh: setup stops without it.
    Always,
    /// The rehearsal alone.
    Rehearsal,
}

/// A tool a host needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tool {
    /// The program's name.
    pub name: &'static str,
    /// Its Debian and Ubuntu package.
    pub package: &'static str,
    /// Who needs it.
    pub need: Need,
}

const fn tool(name: &'static str, package: &'static str, need: Need) -> Tool {
    Tool {
        name,
        package,
        need,
    }
}

/// Every tool a host needs, each with its package.
pub const TOOLS: [Tool; 18] = [
    tool("tar", "tar", Need::Writer),
    tool("gzip", "gzip", Need::Always),
    tool("xz", "xz-utils", Need::Always),
    tool("zstd", "zstd", Need::Always),
    tool("mt", "mt-st", Need::Always),
    tool("sg_raw", "sg3-utils", Need::Always),
    tool("sg_read_attr", "sg3-utils", Need::Always),
    tool("sg_logs", "sg3-utils", Need::Always),
    tool("sg_inq", "sg3-utils", Need::Always),
    tool("sg_modes", "sg3-utils", Need::Always),
    tool("sg_wr_mode", "sg3-utils", Need::Always),
    tool("setfacl", "acl", Need::Always),
    tool("getfacl", "acl", Need::Always),
    tool("setfattr", "attr", Need::Always),
    tool("getfattr", "attr", Need::Always),
    tool("lsscsi", "lsscsi", Need::Always),
    tool("mtx", "mtx", Need::Rehearsal),
    tool("python3", "python3", Need::Rehearsal),
];

/// The tools of `need` that are not in `found`
/// ([`super::super::state::ArchiveState::tools`]).
pub fn missing_tools(found: &BTreeMap<String, PathBuf>, need: Need) -> Vec<Tool> {
    TOOLS
        .into_iter()
        .filter(|tool| tool.need == need && !found.contains_key(tool.name))
        .collect()
}

/// `tools` with their packages, and the command that installs them on Debian
/// and Ubuntu.
pub fn name_with_packages(tools: &[Tool]) -> String {
    let named: Vec<String> = tools
        .iter()
        .map(|tool| format!("{} (package {})", tool.name, tool.package))
        .collect();
    let mut packages: Vec<&str> = Vec::new();
    for tool in tools {
        if !packages.contains(&tool.package) {
            packages.push(tool.package);
        }
    }
    format!(
        "{}: `sudo apt-get install {}`",
        named.join(", "),
        packages.join(" ")
    )
}

/// Step 2, `tools`.
pub struct Tools;

/// One thing step 2 cannot go on with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolFault {
    /// The writer's tar is missing, cannot be run, or is below the floor.
    #[error(
        "{why}. `bash {}` builds GNU tar 1.35 with ACL support as /usr/local/bin/tar and leaves \
         the host's own tar alone; then run setup again with `--tar /usr/local/bin/tar`, which \
         it records as `[tar] binary`",
        script.display()
    )]
    Tar {
        /// What was found.
        why: String,
        /// The package's build script.
        script: PathBuf,
    },

    /// The package's `age` or `age-keygen` is missing or is not the pinned
    /// one.
    #[error(
        "{} {}. Install the tapectl package again, which carries it",
        path.display(),
        if *there {
            format!("is not the age {} the package carries", HEIR_AGE.tag)
        } else {
            "is not there, or cannot be read".to_string()
        }
    )]
    Age {
        /// The file.
        path: PathBuf,
        /// Whether it could be read.
        there: bool,
    },

    /// Tools the service user does not find.
    #[error("the {SERVICE_USER} user does not find {}", name_with_packages(tools))]
    Missing {
        /// Every one of them.
        tools: Vec<Tool>,
    },
}

/// Why step 2 stops: everything that is wrong, at once.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", faults.iter().map(|f| f.to_string()).collect::<Vec<_>>().join(". Also: "))]
pub struct ToolsRefusal {
    /// The faults, in the order they were looked for.
    pub faults: Vec<ToolFault>,
}

/// What step 2 found.
struct Checked {
    faults: Vec<ToolFault>,
    /// What passed, in a few words each.
    passed: Vec<String>,
    /// What only the rehearsal needs and is missing: said, and no fault.
    for_the_rehearsal: Option<String>,
}

/// Hold the package's `age` pair to the program's pin, by sha256 (4.3). No
/// sudo: the folder is everyone's to read.
fn check_age(cx: &mut Cx, checked: &mut Checked) -> Result<(), StepError> {
    let pair = [
        (cx.places.age(), HEIR_AGE.age_sha256),
        (cx.places.age_keygen(), HEIR_AGE.keygen_sha256),
    ];
    let names: Vec<String> = pair.iter().map(|(p, _)| p.display().to_string()).collect();
    // It exits 1 when one is missing and still gives the other's line.
    let out = cx.host.look(&["sha256sum", &names[0], &names[1]])?;
    let mut good = true;
    for ((path, pin), name) in pair.into_iter().zip(&names) {
        let sum = out.stdout.lines().find_map(|line| {
            let (sum, file) = line.split_once(' ')?;
            (file.trim_start_matches([' ', '*']) == name).then_some(sum)
        });
        if sum != Some(pin) {
            good = false;
            checked.faults.push(ToolFault::Age {
                path,
                there: sum.is_some(),
            });
        }
    }
    if good {
        checked.passed.push(format!("age {}", HEIR_AGE.tag));
    }
    Ok(())
}

/// The tar this host will write with: the one this run was given, else
/// config's, else the first on the service user's `PATH`.
fn the_tar(cx: &Cx) -> Result<String, ValueError> {
    if let Some(tar) = &cx.answers.tar {
        return Ok(tar.value.to_string());
    }
    let Some(config) = cx.state.config.facts() else {
        return Ok("tar".to_string());
    };
    let named = &config.tar_binary;
    let flag = "`[tar] binary` in config.toml";
    if named.contains('/') {
        ArgumentPath::new(flag, named).map(|path| path.to_string())
    } else {
        Word::new(flag, named).map(|word| word.to_string())
    }
}

/// Hold the tar to the writer's floor, as the account that stages.
fn check_tar(cx: &mut Cx, checked: &mut Checked) -> Result<(), StepError> {
    let tar = the_tar(cx)?;
    let printed = cx.service_ok(&["setup-service", "probe-tar", &tar])?;
    let probe: TarProbe = serde_json::from_str(&printed)
        .map_err(|e| SetupError::NotTheDocument(NotTheDocument::from(e)))?;
    let why = match probe {
        TarProbe::Missing => format!("the {SERVICE_USER} user does not find the tar `{tar}`"),
        TarProbe::CannotRun { why } => {
            format!("the {SERVICE_USER} user cannot run the tar `{tar}` ({why})")
        }
        TarProbe::Found(facts) => match facts.refusal {
            Some(why) => why,
            None => {
                let version = facts.version.unwrap_or_default();
                let acl = match facts.acl {
                    // Staging checks each stream itself, so this is no refusal.
                    AclFacts::Unknown { why } => {
                        format!("; its ACL support could not be tried here: {why}")
                    }
                    _ => " with ACL support".to_string(),
                };
                let path = facts.path.display();
                checked
                    .passed
                    .push(format!("GNU tar {version} ({path}){acl}"));
                return Ok(());
            }
        },
    };
    checked.faults.push(ToolFault::Tar {
        why,
        script: build_script(&cx.places.doc_dir()),
    });
    Ok(())
}

fn build_script(doc_dir: &Path) -> PathBuf {
    doc_dir.join("build-gnu-tar.sh")
}

fn check(cx: &mut Cx) -> Result<Checked, StepError> {
    let mut checked = Checked {
        faults: Vec::new(),
        passed: Vec::new(),
        for_the_rehearsal: None,
    };
    if cx.service_side == ServiceSide::Ready {
        check_tar(cx, &mut checked)?;
    }
    check_age(cx, &mut checked)?;
    if cx.service_side == ServiceSide::Ready {
        let missing = missing_tools(&cx.state.tools, Need::Always);
        if missing.is_empty() {
            checked.passed.push("every tool it needs".to_string());
        } else {
            checked.faults.push(ToolFault::Missing { tools: missing });
        }
        let missing = missing_tools(&cx.state.tools, Need::Rehearsal);
        if !missing.is_empty() {
            checked.for_the_rehearsal = Some(format!(
                "the rehearsal needs what the {SERVICE_USER} user does not find: {}",
                name_with_packages(&missing)
            ));
        }
    }
    Ok(checked)
}

impl Step for Tools {
    fn name(&self) -> &'static str {
        "tools"
    }

    fn state(&self, cx: &mut Cx) -> Result<StepState, StepError> {
        let checked = check(cx)?;
        let mut lines: Vec<String> = checked
            .faults
            .iter()
            .map(|fault| format!("stop here: {fault}"))
            .collect();
        if !lines.is_empty() {
            lines.extend(checked.for_the_rehearsal.clone());
        }
        if cx.mode == Mode::DryRun && cx.service_side != ServiceSide::Ready {
            lines.push(format!(
                "check the tar against the writer's floor, and the tools on the {SERVICE_USER} \
                 user's PATH: what is there is not known until step 1 has run"
            ));
        }
        Ok(if lines.is_empty() {
            let mut note = checked.passed.join(", ");
            if let Some(missing) = checked.for_the_rehearsal {
                note.push_str(&format!("; {missing}"));
            }
            StepState::Done(note)
        } else {
            StepState::Todo(lines)
        })
    }

    /// There is nothing to do but to refuse: setup installs no tool.
    fn run(&self, cx: &mut Cx) -> Result<(), StepError> {
        let checked = check(cx)?;
        if checked.faults.is_empty() {
            return Ok(());
        }
        if let Some(missing) = &checked.for_the_rehearsal {
            cx.say(&format!("  {missing}"));
        }
        Err(StepError::refused(ToolsRefusal {
            faults: checked.faults,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::answers::{OnHost, Resolved, SystemFlags};
    use super::super::super::host::{Account, FakeHost, FileStat, Output};
    use super::super::super::places::SystemPlaces;
    use super::super::super::service::TarFacts;
    use super::super::super::state::{ArchiveState, ConfigFacts, ConfigState, SERVICE_TOOLS};
    use super::super::super::transcript::Transcript;
    use super::super::super::{drive, STATE_ARGS};
    use super::*;
    use crate::setup::{Ask, Facts};
    use std::collections::BTreeSet;

    const SUMS: [&str; 3] = [
        "sha256sum",
        "/usr/lib/tapectl/age",
        "/usr/lib/tapectl/age-keygen",
    ];
    const SUMS_LINE: &str = "sha256sum /usr/lib/tapectl/age /usr/lib/tapectl/age-keygen";

    struct World {
        host: FakeHost,
        state: ArchiveState,
        flags: SystemFlags,
        mode: Mode,
        said: Transcript,
    }

    fn sums(age: &str, keygen: &str) -> Output {
        Output::ok(format!(
            "{age}  /usr/lib/tapectl/age\n{keygen}  /usr/lib/tapectl/age-keygen\n"
        ))
    }

    fn found(version: &str, acl: AclFacts, refusal: Option<&str>) -> TarProbe {
        TarProbe::Found(TarFacts {
            path: "/usr/bin/tar".into(),
            first_line: format!("tar (GNU tar) {version}"),
            version: Some(version.into()),
            meets_floor: refusal.is_none(),
            acl,
            refusal: refusal.map(String::from),
        })
    }

    impl World {
        /// A host with every tool, its `age` pair as `age` says.
        fn new(age: Output) -> World {
            let said = Transcript::new();
            let mut host = FakeHost::new(SystemPlaces::host());
            host.set_transcript(said.clone());
            host.with_user(Account {
                name: SERVICE_USER.into(),
                uid: 990,
                gid: 990,
                home: "/".into(),
                shell: "/bin/sh".into(),
            });
            host.with_file("/usr/bin/tapectl", "");
            host.with_stat("/etc/tapectl", FileStat::dir(990, 989, 0o2750));
            host.script_look(&SUMS, age);
            let state = ArchiveState {
                tools: SERVICE_TOOLS
                    .iter()
                    .map(|tool| (tool.to_string(), PathBuf::from("/usr/bin").join(tool)))
                    .collect(),
                ..ArchiveState::default()
            };
            World {
                host,
                state,
                flags: SystemFlags::default(),
                mode: Mode::Yes,
                said,
            }
        }

        fn good() -> World {
            World::new(sums(HEIR_AGE.age_sha256, HEIR_AGE.keygen_sha256))
        }

        fn tar(&mut self, named: &str, probe: &TarProbe) {
            self.host.script_service(
                &["setup-service", "probe-tar", named],
                Output::ok(probe.to_json()),
            );
        }

        fn with<T>(&mut self, body: impl FnOnce(&mut Cx) -> T) -> T {
            self.host
                .script_service(&STATE_ARGS, Output::ok(self.state.to_json()));
            let places = SystemPlaces::host();
            let on_host = OnHost::read(&self.state, None);
            let answers = Resolved::resolve(&self.flags, None, &on_host, &places, "op").unwrap();
            let facts = Facts {
                user: "op".into(),
                euid: 1000,
                user_home: "/home/op".into(),
                groups: vec![],
                path_var: "".into(),
                unit_dir: "/nonexistent".into(),
                by_id_dir: "/nonexistent".into(),
                tapectl_exe: "/usr/bin/tapectl".into(),
                stdin_is_terminal: true,
                linger: false,
            };
            let service_side = super::super::super::service_side(&self.host).unwrap();
            let ready = service_side == ServiceSide::Ready;
            body(&mut Cx {
                mode: self.mode,
                answers,
                host: &mut self.host,
                ask: Ask {
                    mode: self.mode,
                    input: &mut "".as_bytes(),
                },
                places,
                facts: &facts,
                state: if ready {
                    self.state.clone()
                } else {
                    ArchiveState::default()
                },
                service_side,
                transcript: self.said.clone(),
                version: "2.6.0".into(),
            })
        }

        fn state(&mut self) -> StepState {
            self.with(|cx| Tools.state(cx)).unwrap()
        }

        fn faults(&mut self) -> Vec<ToolFault> {
            assert!(matches!(self.state(), StepState::Todo(_)));
            let err = self.with(|cx| Tools.run(cx)).unwrap_err();
            err.refusal::<ToolsRefusal>()
                .expect("a refusal")
                .faults
                .clone()
        }
    }

    const PROBE: &str = "sudo -u tapectl -H /usr/bin/tapectl --config /etc/tapectl/config.toml \
                         setup-service probe-tar";

    #[test]
    fn a_host_with_everything_passes_and_is_only_looked_at() {
        for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
            let mut world = World::good();
            world.mode = mode;
            world.tar("tar", &found("1.35", AclFacts::Yes, None));
            world
                .with(|cx| drive(&[Box::new(Tools)], cx, None))
                .unwrap();
            assert_eq!(
                world.host.lines(),
                [format!("{PROBE} tar"), SUMS_LINE.into()]
            );
            assert!(world.said.text().contains(
                "already done: GNU tar 1.35 (/usr/bin/tar) with ACL support, age v1.3.2, every \
                 tool it needs\n"
            ));
        }
    }

    #[test]
    fn the_tar_is_the_answers_then_configs_then_the_first_on_path() {
        let good = found("1.35", AclFacts::Yes, None);
        let mut world = World::good();
        world.state.config = ConfigState::Loaded(Box::new(ConfigFacts {
            tar_binary: "/opt/my tar/tar".into(),
            ..ConfigFacts::default()
        }));
        world.tar("/opt/my tar/tar", &good);
        assert!(matches!(world.state(), StepState::Done(_)));
        world.flags.tar = Some("/usr/local/bin/tar".into());
        world.tar("/usr/local/bin/tar", &good);
        assert!(matches!(world.state(), StepState::Done(_)));
        // What config names is held to its type before it is an argument.
        world.flags.tar = None;
        world.state.config = ConfigState::Loaded(Box::new(ConfigFacts {
            tar_binary: "--checkpoint-action=x".into(),
            ..ConfigFacts::default()
        }));
        assert!(matches!(
            world.with(|cx| Tools.state(cx)),
            Err(StepError::Value(ValueError::LeadingDash { .. }))
        ));
    }

    /// The guarantees ledger's row 30.
    #[test]
    fn a_tar_that_fails_either_proof_stops_and_names_the_way_out() {
        let below = "GNU tar 1.30 at /bin/tar is below the writer's floor";
        let no_acl = "GNU tar 1.35 at /usr/bin/tar does not store an ACL by number";
        for (probe, why) in [
            (found("1.30", AclFacts::Yes, Some(below)), below),
            (
                found("1.35", AclFacts::No { why: "x".into() }, Some(no_acl)),
                no_acl,
            ),
            (
                TarProbe::Missing,
                "the tapectl user does not find the tar `tar`",
            ),
            (
                TarProbe::CannotRun {
                    why: "denied".into(),
                },
                "the tapectl user cannot run the tar `tar` (denied)",
            ),
        ] {
            let mut world = World::good();
            world.tar("tar", &probe);
            let faults = world.faults();
            assert_eq!(
                faults,
                [ToolFault::Tar {
                    why: why.into(),
                    script: "/usr/share/doc/tapectl/build-gnu-tar.sh".into()
                }]
            );
            let said = faults[0].to_string();
            for way_out in [
                "/usr/share/doc/tapectl/build-gnu-tar.sh",
                "--tar /usr/local/bin/tar",
                "[tar] binary",
            ] {
                assert!(said.contains(way_out), "{said}");
            }
            assert!(!world.host.lines().iter().any(|l| l.contains("install")));
        }
    }

    #[test]
    fn an_acl_that_could_not_be_tried_is_said_and_passes() {
        let mut world = World::good();
        let why = "the filesystem refused an ACL".to_string();
        world.tar("tar", &found("1.35", AclFacts::Unknown { why }, None));
        let StepState::Done(note) = world.state() else {
            panic!("not done");
        };
        assert!(
            note.contains("could not be tried here: the filesystem refused an ACL"),
            "{note}"
        );
    }

    /// The guarantees ledger's row 31.
    #[test]
    fn an_age_that_is_missing_or_not_the_pinned_one_stops() {
        let age = |path: &str, there| ToolFault::Age {
            path: path.into(),
            there,
        };
        let mut world = World::new(sums(&"0".repeat(64), HEIR_AGE.keygen_sha256));
        world.tar("tar", &found("1.35", AclFacts::Yes, None));
        assert_eq!(world.faults(), [age("/usr/lib/tapectl/age", true)]);

        let only_age = format!("{}  /usr/lib/tapectl/age\n", HEIR_AGE.age_sha256);
        let mut world = World::new(Output::exited(1, only_age));
        world.tar("tar", &found("1.35", AclFacts::Yes, None));
        assert_eq!(world.faults(), [age("/usr/lib/tapectl/age-keygen", false)]);
    }

    #[test]
    fn every_fault_is_named_at_once_with_its_package() {
        let mut world = World::new(Output::exited(1, ""));
        world.tar("tar", &TarProbe::Missing);
        for tool in ["mt", "sg_raw", "sg_logs", "mtx"] {
            world.state.tools.remove(tool);
        }
        let faults = world.faults();
        assert_eq!(faults.len(), 4);
        // What only the rehearsal needs is named beside them.
        assert!(world.said.text().contains("`sudo apt-get install mtx`"));
        assert_eq!(
            faults[3].to_string(),
            "the tapectl user does not find mt (package mt-st), sg_raw (package sg3-utils), \
             sg_logs (package sg3-utils): `sudo apt-get install mt-st sg3-utils`"
        );
    }

    #[test]
    fn what_only_the_rehearsal_needs_is_named_and_stops_nothing() {
        let mut world = World::good();
        world.tar("tar", &found("1.35", AclFacts::Yes, None));
        world.state.tools.remove("mtx");
        world.state.tools.remove("python3");
        // The writer's tar is judged by the probe, not by its name.
        world.state.tools.remove("tar");
        let StepState::Done(note) = world.state() else {
            panic!("not done");
        };
        assert!(
            note.ends_with(
                "; the rehearsal needs what the tapectl user does not find: mtx (package mtx), python3 (package \
                 python3): `sudo apt-get install mtx python3`"
            ),
            "{note}"
        );
    }

    #[test]
    fn a_dry_run_before_step_1_says_what_is_not_known() {
        let mut world = World::good();
        world.mode = Mode::DryRun;
        world
            .host
            .with_stat("/etc/tapectl", FileStat::dir(0, 0, 0o755));
        let StepState::Todo(lines) = world.state() else {
            panic!("done");
        };
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].ends_with("is not known until step 1 has run"),
            "{lines:?}"
        );
        // Nothing was asked of the service user.
        assert_eq!(world.host.lines(), [SUMS_LINE]);
    }

    #[test]
    fn the_table_is_what_the_service_user_looks_for() {
        let table: BTreeSet<&str> = TOOLS.iter().map(|tool| tool.name).collect();
        assert_eq!(table.len(), TOOLS.len());
        assert_eq!(table, SERVICE_TOOLS.into_iter().collect());
    }

    /// The guarantees ledger's G26 (b): the package brings every tool of the
    /// table, and one setup stops without is a `Depends`.
    #[test]
    fn the_packages_control_file_names_every_package_of_the_table() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/debian/control.in");
        let control = std::fs::read_to_string(file).unwrap();
        let field = |name: &str| -> BTreeSet<&str> {
            let line = control.lines().find_map(|l| l.strip_prefix(name)).unwrap();
            line.split([',', '|']).map(str::trim).collect()
        };
        let depends = field("Depends: ");
        let recommends = field("Recommends: ");
        for tool in TOOLS {
            let named = match tool.need {
                Need::Writer | Need::Always => &depends,
                Need::Rehearsal => &recommends,
            };
            assert!(named.contains(tool.package), "{tool:?}");
        }
    }
}
