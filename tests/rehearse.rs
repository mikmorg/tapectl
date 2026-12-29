//! `tapectl rehearse` and real signals (`docs/design/v2.6-install-plan.md`
//! section 8, the guarantees ledger's G16): the drive poll's timer comes back
//! however the rehearsal is ended, and the suite never outlives the process
//! that holds the drive.
//!
//! Each half runs in a process of its own, with the program's real signal
//! handler: this test binary started again on [`the_child`]. `sudo` and
//! `systemctl` are stubs that note how they were called, and the suite is a
//! stub that sleeps. The operator's half cannot be the installed program,
//! since it asks the host for the account `tapectl`, which a host that runs
//! the tests has not got; [`OneMoreAccount`] adds it to the real host.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::libc;
use tapectl::config::TapectlPaths;
use tapectl::error::TapectlError;
use tapectl::rehearse::{operate, Answers, RehearseError, Request, Side, TapeLock, SUITE_FILE};
use tapectl::setup::system::host::{
    Account, FileStat, GroupEntry, Host, HostError, KeptSudo, Output, SudoHost,
};
use tapectl::setup::system::places::SystemPlaces;
use tapectl::setup::system::transcript::Transcript;
use tapectl::setup::system::values::{CheckedPath, Login, Word};
use tapectl::setup::Mode;

#[path = "common/stub.rs"]
mod stub;

const SERIAL: &str = "TESTSERIAL1";
const DEVICE: &str = "/dev/tape/by-id/scsi-TEST-nst";

/// Names the folder the child works in, and its half.
const CHILD: &str = "REHEARSE_TEST_CHILD";
const HALF: &str = "REHEARSE_TEST_HALF";

/// The real host, on which the service user's account exists: this one.
struct OneMoreAccount(SudoHost);

impl Host for OneMoreAccount {
    fn user(&self, name: &str) -> Option<Account> {
        let uid = nix::unistd::geteuid().as_raw();
        (name == "tapectl").then(|| Account {
            name: name.to_string(),
            uid,
            gid: 0,
            home: "/".into(),
            shell: "/bin/false".into(),
        })
    }
    fn non_interactive(&self) -> bool {
        self.0.non_interactive()
    }
    fn places(&self) -> &SystemPlaces {
        self.0.places()
    }
    fn root(&mut self, argv: &[&str], why: &str) -> Result<Output, HostError> {
        self.0.root(argv, why)
    }
    fn root_look(&mut self, argv: &[&str], why: &str) -> Result<Output, HostError> {
        self.0.root_look(argv, why)
    }
    fn root_install(
        &mut self,
        _: &str,
        dest: &Path,
        _: u32,
        _: &str,
        _: &str,
    ) -> Result<(), HostError> {
        panic!("a rehearsal installs nothing: {}", dest.display())
    }
    fn root_install_checked(
        &mut self,
        _: &str,
        dest: &Path,
        _: u32,
        _: &str,
        _: &str,
        _: &[&str],
    ) -> Result<(), HostError> {
        panic!("a rehearsal installs nothing: {}", dest.display())
    }
    fn service(&mut self, args: &[&str]) -> Result<Output, HostError> {
        self.0.service(args)
    }
    fn service_input(&mut self, args: &[&str], input: &str) -> Result<Output, HostError> {
        self.0.service_input(args, input)
    }
    fn service_terminal(&mut self, args: &[&str]) -> Result<i32, HostError> {
        self.0.service_terminal(args)
    }
    fn operator_terminal(
        &mut self,
        args: &[&str],
        new_login: Option<&Login>,
    ) -> Result<i32, HostError> {
        self.0.operator_terminal(args, new_login)
    }
    fn look(&mut self, argv: &[&str]) -> Result<Output, HostError> {
        self.0.look(argv)
    }
    fn stat(&self, path: &Path) -> Result<Option<FileStat>, HostError> {
        self.0.stat(path)
    }
    fn read(&self, path: &Path) -> Option<String> {
        self.0.read(path)
    }
    fn group(&self, name: &str) -> Option<GroupEntry> {
        self.0.group(name)
    }
    fn which(&self, tool: &str) -> Option<PathBuf> {
        self.0.which(tool)
    }
    fn same_filesystem(&self, a: &Path, b: &Path) -> Option<bool> {
        self.0.same_filesystem(a, b)
    }
    fn keep_sudo(&mut self) -> KeptSudo {
        self.0.keep_sudo()
    }
    fn root_at_exit(&self, argv: &[&str]) -> Box<dyn FnOnce() -> bool + Send> {
        self.0.root_at_exit(argv)
    }
}

/// No question is expected: `--yes`.
struct NoAnswers;

impl Answers for NoAnswers {
    fn line(&mut self) -> Result<String, TapectlError> {
        panic!("a question under --yes")
    }
}

/// Not a test of its own: the process the tests below start and signal.
#[test]
fn the_child() {
    let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
        return;
    };
    tapectl::signal::install_handler();
    let ended = if std::env::var(HALF).unwrap() == "operator" {
        let transcript = Transcript::new();
        let mut host = OneMoreAccount(SudoHost::new(
            SystemPlaces::under(&root),
            true,
            std::env::var_os("PATH").unwrap(),
            transcript.clone(),
        ));
        let request = Request {
            mode: Mode::Yes,
            device: CheckedPath::new("--device", DEVICE).unwrap(),
            serial: Some(Word::new("--serial", SERIAL).unwrap()),
            work: None,
            suite: None,
        };
        operate(&mut host, &request, &mut NoAnswers, &transcript)
    } else {
        service_side(&root)
            .run(DEVICE, SERIAL, &root.join("work"), None)
            .map(|outcome| outcome.status)
    };
    std::process::exit(match ended {
        Ok(status) => status,
        Err(RehearseError::Stopped(TapectlError::Interrupted(_))) => 99,
        Err(e) => {
            eprintln!("{e}");
            98
        }
    });
}

fn service_side(root: &Path) -> Side {
    let mut side = Side::of_process(
        &TapectlPaths::new(root.join("home")),
        &SystemPlaces::under(root),
        TapeLock::Own,
    )
    .unwrap();
    side.sg_node = |_| Some(PathBuf::from("/nonexistent/sg"));
    side.suite_dir = root.join("suite");
    side
}

/// A folder standing in for `/`, with the stubs on the `PATH`.
struct World(tempfile::TempDir);

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["etc/tapectl", "usr/bin", "tools", "home", "work", "suite"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let world = World(tmp);
        world.note_calls();
        world
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// `sudo` notes its line and does what the program would: the suite is a
    /// long sleep that ends on a signal. `systemctl` says the timer is
    /// active and the poll is not.
    fn note_calls(&self) {
        let calls = self.at("calls");
        let calls = calls.display();
        let started = self.at("started");
        let started = started.display();
        stub::executable(
            &self.at("usr/bin/tapectl"),
            "#!/bin/sh\necho 'started through the stub sudo alone' >&2\nexit 9\n",
        );
        stub::executable(
            &self.at("tools/sudo"),
            &format!(
                "#!/bin/bash\n\
                 echo \"$*\" >> '{calls}'\n\
                 case \"$*\" in\n\
                 *' rehearse check'*|*--version|*' -v') exit 0 ;;\n\
                 *' rehearse look '*) echo '{{\"is\":\"serial\",\"serial\":\"{SERIAL}\"}}' ;;\n\
                 *' rehearse old '*) echo '[]' ;;\n\
                 *' rehearse run '*)\n\
                 trap 'exit 1' INT TERM HUP\n\
                 echo > '{started}'\n\
                 for _ in $(seq 600); do sleep 0.1; done ;;\n\
                 *) exit 0 ;;\n\
                 esac\n"
            ),
        );
        stub::executable(
            &self.at("tools/systemctl"),
            "#!/bin/sh\n\
             case \"$2\" in *.timer) echo active; exit 0 ;; esac\n\
             echo inactive; exit 3\n",
        );
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.at("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Start [`the_child`] as `half`, in a process group of its own as a
    /// shell starts a job, and wait until the suite's stub runs.
    fn start(&self, half: &str) -> Child {
        let path = format!("{}:/usr/bin:/bin", self.at("tools").display());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "the_child", "--nocapture", "--test-threads=1"])
            .env(CHILD, self.0.path())
            .env(HALF, half)
            .env("PATH", path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let since = Instant::now();
        while !self.at("started").exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!(
                    "the child ended first ({status}); calls: {:?}",
                    self.calls()
                );
            }
            if since.elapsed() > Duration::from_secs(60) {
                let _ = child.kill();
                panic!("the suite was never started; calls: {:?}", self.calls());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }
}

fn send(target: i32, signal: i32) {
    // SAFETY: kill(2) takes two integers. `target` is a process this test
    // started and has not waited for, or its group.
    assert_eq!(unsafe { libc::kill(target, signal) }, 0);
}

/// Wait for `child`; its exit status.
fn end_of(mut child: Child) -> i32 {
    let since = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code().expect("it exits, no signal ends it");
        }
        if since.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("the signal did not end it");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

const STOP: &str = "-n systemctl stop tapectl-drive-poll.timer";
const START: &str = "-n systemctl start tapectl-drive-poll.timer";

#[test]
fn the_timer_comes_back_after_each_signal() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let world = World::new();
        let child = world.start("operator");
        assert_eq!(
            world.calls().last().map(|l| l.contains("rehearse run")),
            Some(true)
        );
        assert!(!world.calls().iter().any(|l| l == START));
        // The whole job, as a terminal signals it.
        send(-(child.id() as i32), signal);
        assert_eq!(end_of(child), 1, "the suite's own status");
        let calls = world.calls();
        let at = |line: &str| calls.iter().position(|l| l == line);
        assert!(at(STOP).is_some() && at(START) > at(STOP), "{calls:?}");
        assert_eq!(calls.last().unwrap(), START, "nothing is asked after it");
    }
}

#[test]
fn the_timer_comes_back_after_a_second_signal() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let world = World::new();
        let child = world.start("operator");
        // To this process alone, so that the suite goes on: it waits for the
        // suite, and the second signal ends it at once.
        let pid = child.id() as i32;
        send(pid, signal);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!world.calls().iter().any(|l| l == START), "still waiting");
        send(pid, signal);
        assert_eq!(end_of(child), tapectl::signal::EXIT_SIGNALLED_TWICE);
        assert_eq!(world.calls().last().unwrap(), START);
        // The stub suite, which had no signal, is of the same group.
        // SAFETY: as in `send`; it may have ended by itself.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}

/// The service user's half, its suite a stub that notes its process.
fn world_of_the_service(suite: &str) -> World {
    let world = World::new();
    drop(tapectl::db::open(&world.at("home/tapectl.db")).unwrap());
    for (tool, version) in [("tar", "tar (GNU tar) 1.35"), ("age", "v1.3.2")] {
        stub::executable(
            &world.at("tools").join(tool),
            &format!("#!/bin/sh\n[ \"$1\" != --version ] || echo '{version}'\n"),
        );
    }
    for tool in [
        "mt",
        "sg_raw",
        "sg_inq",
        "sg_logs",
        "sg_modes",
        "sg_wr_mode",
        "lsscsi",
        "mtx",
        "python3",
        "flock",
        "sha256sum",
        "awk",
    ] {
        stub::executable(&world.at("tools").join(tool), "#!/bin/sh\nexit 0\n");
    }
    stub::executable(
        &world.at("tools/sg_read_attr"),
        &format!("#!/bin/sh\necho '  Medium serial number: {SERIAL}'\n"),
    );
    let started = world.at("started");
    std::fs::write(
        world.at("suite").join(SUITE_FILE),
        format!(
            "{suite}\necho $$ > '{0}.new'; mv '{0}.new' '{0}'\nwhile :; do sleep 0.1; done\n",
            started.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(world.at("work"), std::fs::Permissions::from_mode(0o700)).unwrap();
    world
}

fn is_gone(group: i32) -> bool {
    // SAFETY: signal 0 only asks whether the group is there.
    unsafe { libc::kill(-group, 0) != 0 }
}

#[test]
fn a_signal_ends_the_suite_before_the_drive_is_let_go() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let world = world_of_the_service("");
        let child = world.start("service");
        let group: i32 = std::fs::read_to_string(world.at("started"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_ne!(group, child.id() as i32);
        send(child.id() as i32, signal);
        assert_eq!(end_of(child), 128 + libc::SIGTERM);
        assert!(is_gone(group));
        assert!(!world.at("home/rehearsals").exists(), "no record");
        assert_eq!(
            std::fs::read_dir(world.at("work")).unwrap().count(),
            1,
            "kept"
        );
    }
}

#[test]
fn a_second_signal_kills_a_suite_that_will_not_stop() {
    let world = world_of_the_service("trap '' TERM INT HUP");
    let child = world.start("service");
    let group: i32 = std::fs::read_to_string(world.at("started"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pid = child.id() as i32;
    send(pid, libc::SIGINT);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!is_gone(group), "the drive is still held for it");
    send(pid, libc::SIGINT);
    // The second signal's own status, or the killed suite's when the waiting
    // thread saw its end first.
    let status = end_of(child);
    assert!(
        [tapectl::signal::EXIT_SIGNALLED_TWICE, 128 + libc::SIGKILL].contains(&status),
        "{status}"
    );
    assert!(is_gone(group));
    assert!(!world.at("home/rehearsals").exists());
    assert_eq!(
        std::fs::read_dir(world.at("work")).unwrap().count(),
        1,
        "its folder is kept"
    );
}

// ── Which archive a cartridge is checked against ─────────────────────────

/// Run the real program in `world` as an account whose home is `<root>/me`;
/// its exit status and what it said on stderr.
fn tapectl(world: &World, args: &[&str]) -> (Option<i32>, String) {
    tapectl_with(world, args, &[])
}

/// [`tapectl`] with the variables `env` as well.
fn tapectl_with(world: &World, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
    std::fs::create_dir_all(world.at("me")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(args)
        .env_clear()
        .env("HOME", world.at("me"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", world.at("tools").display()),
        )
        .env("TAPECTL_SYSTEM_ROOT", world.0.path())
        .env("TAPECTL_SYSTEM_CONFIG", world.at("etc/tapectl/config.toml"))
        .env("TAPECTL_HOME_POINTER", world.at("etc/tapectl/home"))
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const UNATTENDED: [&str; 6] = ["rehearse", "--yes", "--device", DEVICE, "--serial", SERIAL];

/// The one mistake that would erase a production tape: an account with an
/// archive of its own, on a host with the system one, checked against its own
/// catalog, which knows none of the host's cartridges.
#[test]
fn a_home_of_ones_own_never_stands_for_the_system_archive() {
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: as root the command refuses first");
        return;
    }
    let world = World::new();
    // A state folder of another account's, as on a real host: this one's own
    // would make it the service user, which is refused before this, and so
    // would root's, which leaves it to who owns the config (this account).
    // A test cannot give a folder away, so it borrows one a Debian has.
    let Some(state) = ["/var/lib/apt/lists/partial", "/var/cache/man"]
        .into_iter()
        .find(|dir| {
            std::fs::metadata(dir)
                .is_ok_and(|m| m.uid() != 0 && m.uid() != nix::unistd::geteuid().as_raw())
        })
    else {
        eprintln!("skipped: no folder here belongs to an account other than root and this one");
        return;
    };
    std::fs::write(
        world.at("etc/tapectl/config.toml"),
        format!("[paths]\nstate = \"{state}\"\n"),
    )
    .unwrap();
    std::fs::create_dir_all(world.at("me/.tapectl")).unwrap();
    drop(tapectl::db::open(&world.at("me/.tapectl/tapectl.db")).unwrap());

    // The service user's side is asked for, and this host has none.
    let (status, said) = tapectl(&world, &UNATTENDED);
    assert_eq!(status, Some(2), "{said}");
    assert!(
        said.contains("run `tapectl setup --system` first"),
        "{said}"
    );

    // Naming one's own is refused.
    let own = world.at("me/.tapectl").display().to_string();
    let mut named = vec!["--home", own.as_str()];
    named.extend(UNATTENDED);
    let (status, said) = tapectl(&world, &named);
    assert_eq!(status, Some(2), "{said}");
    assert!(said.contains("--home names another"), "{said}");

    // A config folder this account may not look into is a system archive.
    let closed = world.at("etc/tapectl");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (status, said) = tapectl(&world, &UNATTENDED);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(status, Some(2), "{said}");
    assert!(
        said.contains("run `tapectl setup --system` first"),
        "{said}"
    );

    assert!(world.calls().is_empty(), "sudo was never run");
}

/// The same mistake on a host an older install set up, whose service home is
/// named by the pointer alone: whatever names the archive of this account, the
/// host's own cartridges are in another.
#[test]
fn a_home_of_ones_own_never_stands_for_an_older_service_home() {
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: as root the command refuses first");
        return;
    }
    let world = World::new();
    let service_home = world.at("home").display().to_string();
    std::fs::write(world.at("etc/tapectl/home"), format!("{service_home}\n")).unwrap();
    let elsewhere = world.at("elsewhere").display().to_string();
    std::fs::create_dir(&elsewhere).unwrap();
    let config = format!("{elsewhere}/config.toml");
    std::fs::write(&config, "").unwrap();

    let refused = |how: &str, flags: &[&str], env: &[(&str, &str)]| {
        let args: Vec<&str> = flags.iter().chain(&UNATTENDED).copied().collect();
        let (status, said) = tapectl_with(&world, &args, env);
        assert_eq!(status, Some(2), "{how}: {said}");
        assert!(
            said.contains("the service home an older install set up"),
            "{how}: {said}"
        );
    };
    refused("the pointer", &[], &[]);
    refused("--home", &["--home", &elsewhere], &[]);
    refused("--config", &["--config", &config], &[]);
    refused("TAPECTL_HOME", &[], &[("TAPECTL_HOME", &elsewhere)]);
    refused(
        "a pointer switched off by hand",
        &["--home", &elsewhere],
        &[("TAPECTL_HOME_POINTER", "/nonexistent/home")],
    );
    std::fs::create_dir_all(world.at("me/.tapectl")).unwrap();
    drop(tapectl::db::open(&world.at("me/.tapectl/tapectl.db")).unwrap());
    refused("an own ~/.tapectl", &[], &[]);

    // A pointer that cannot be told, its folder being closed, is refused too.
    let closed = world.at("etc/tapectl");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (status, said) = tapectl(&world, &UNATTENDED);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(status, Some(2), "{said}");
    assert!(!said.contains("the rehearsal suite is not in"), "{said}");
    assert!(world.calls().is_empty(), "sudo was never run");
}

#[test]
fn what_the_command_line_lacks_is_refused_by_name() {
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: as root the command refuses first");
        return;
    }
    let world = World::new();
    for (args, says) in [
        (
            &["rehearse", "--yes", "--device", DEVICE][..],
            "pass --serial SERIAL",
        ),
        (&["rehearse", "--device", DEVICE], "not a terminal"),
        (
            &["--json", "rehearse", "--dry-run", "--device", DEVICE],
            "no --json form",
        ),
        (
            &["rehearse", "--yes", "--device", "nst0", "--serial", SERIAL],
            "absolute path",
        ),
        // A home of one's own, with no catalog in it: the suite comes first.
        (&UNATTENDED, "the rehearsal suite is not in"),
    ] {
        let (status, said) = tapectl(&world, args);
        assert_eq!(status, Some(2), "{args:?}: {said}");
        assert!(said.contains(says), "{args:?}: {said}");
    }
    assert!(world.calls().is_empty());
    assert!(!world.at("me/.tapectl").exists() && !world.at("me/.cache").exists());
}
