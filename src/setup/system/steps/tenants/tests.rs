use std::path::PathBuf;

use super::super::super::host::Output;
use super::super::super::service::DirFacts;
use super::super::host_values::testing::{World, SERVICE_UID};
use super::*;

const ROOT: &str = "/srv/my photos";
const PHOTOS: &str = "[[tenant]]\nname = \"family\"\ndescription = \"family photos\"\n\
                      [[collection]]\nname = \"photos\"\nroot = \"/srv/my photos\"\n\
                      tenant = \"family\"\n";

const ADD_FAMILY: &str = "tenant add family --description 'family photos'";
const TRAVERSE: &str = "root setfacl -m u:tapectl:x /srv";
const READ: &str = "root setfacl -R -m u:tapectl:rX '/srv/my photos'";
const READ_NEW: &str = "root setfacl -R -d -m u:tapectl:rX '/srv/my photos'";
const WRITE_UNITS: &str = "root find '/srv/my photos' -mindepth 1 -maxdepth 1 -type d -exec \
                           setfacl -m u:tapectl:rwX '{}' +";
const ADD_PHOTOS: &str = "collection add photos '/srv/my photos' --tenant family --unit-depth 1";
const ALL: [&str; 8] = [
    ADD_FAMILY,
    TRAVERSE,
    READ,
    READ_NEW,
    WRITE_UNITS,
    ADD_PHOTOS,
    "collection sync --dry-run",
    "collection sync",
];

fn facts(readable: bool) -> DirFacts {
    DirFacts {
        uid: 0,
        gid: 0,
        mode: 0o755,
        readable,
    }
}

fn readable() -> DirProbe {
    DirProbe::ReadOnly(facts(true))
}

fn closed_at(ancestor: &str) -> DirProbe {
    DirProbe::NotTraversable {
        ancestor: ancestor.into(),
    }
}

/// `probe-dir path` answers with each of `answers` in turn.
fn probe(world: &mut World, path: &str, answers: &[DirProbe]) {
    for answer in answers {
        world.host.script_service(
            &["setup-service", "probe-dir", path],
            Output::ok(answer.to_json()),
        );
    }
}

fn file_there(path: &str) -> DirProbe {
    DirProbe::NotAFolder { what: path.into() }
}

fn kinds(world: &mut World, parts: &[&str], modes: &str) {
    let mut argv = vec!["stat", "-c", "%f", "--"];
    argv.extend(parts);
    world.host.script_root_look(&argv, Output::ok(modes));
}

fn units(world: &mut World, root: &str, depth: &str, found: &str) {
    world.host.script_root_look(
        &[
            "find",
            root,
            "-mindepth",
            depth,
            "-maxdepth",
            depth,
            "-type",
            "d",
            "-print0",
        ],
        Output::ok(found),
    );
}

/// The tree of [`PHOTOS`], as the looks find it: `/srv` keeps the service
/// user out, and there are two unit folders.
fn tree(world: &mut World) {
    kinds(world, &["/srv", ROOT], "41e8\n41ed\n");
    world.host.script_root_look(
        &["getfacl", "-cp", "--", "/srv"],
        Output::ok("user::rwx\ngroup::r-x\nother::---\n\n"),
    );
    units(
        world,
        ROOT,
        "1",
        "/srv/my photos/2025\0/srv/my photos/2024 summer\0",
    );
}

fn script_changes(world: &mut World) {
    world.service_ok(&["tenant", "add", "family", "--description", "family photos"]);
    world.root_ok(&["setfacl", "-m", "u:tapectl:x", "/srv"]);
    world.root_ok(&["setfacl", "-R", "-m", "u:tapectl:rX", ROOT]);
    world.root_ok(&["setfacl", "-R", "-d", "-m", "u:tapectl:rX", ROOT]);
    world.root_ok(&[
        "find",
        ROOT,
        "-mindepth",
        "1",
        "-maxdepth",
        "1",
        "-type",
        "d",
        "-exec",
        "setfacl",
        "-m",
        "u:tapectl:rwX",
        "{}",
        "+",
    ]);
    world.service_ok(&[
        "collection",
        "add",
        "photos",
        ROOT,
        "--tenant",
        "family",
        "--unit-depth",
        "1",
    ]);
    world
        .host
        .script_service(&SYNC_DRY, Output::ok("would register 2 units\n"));
    world
        .host
        .script_service(&SYNC, Output::ok("registered 2 units\n"));
}

fn fresh() -> World {
    fresh_but(|_| ())
}

/// A fresh host where the calls `first` scripts answer its way: the first
/// answer scripted is the first one given.
fn fresh_but(first: impl FnOnce(&mut World)) -> World {
    let mut world = World::made();
    first(&mut world);
    world.file(PHOTOS);
    tree(&mut world);
    probe(&mut world, ROOT, &[closed_at("/srv"), readable()]);
    script_changes(&mut world);
    world
}

fn configured_photos(world: &mut World) {
    world.catalog().tenants.push("family".into());
    world.config().collections = vec![CollectionFacts {
        name: "photos".into(),
        root: ROOT.into(),
        tenant: "family".into(),
        unit_depth: 1,
        no_dotfiles: false,
    }];
}

fn refused(world: &mut World) -> TenantsRefusal {
    let err = world.run(&Tenants).unwrap_err();
    assert!(world.changes().is_empty(), "{:?}", world.changes());
    match err {
        StepError::Refused(e) => *e.downcast::<TenantsRefusal>().unwrap(),
        other => panic!("{other}"),
    }
}

#[test]
fn a_fresh_archive_gets_the_tenant_the_rights_the_collection_and_the_sync() {
    for (mode, input) in [(Mode::Ask, "y\ny\n"), (Mode::Yes, "")] {
        let mut world = fresh();
        world.mode = mode;
        world.input = input.into();
        world.run(&Tenants).unwrap();
        assert_eq!(world.changes(), ALL);
        world.every_command_parses();
        let said = world.said();
        // The lines and the unit folders come before the one question.
        let asked = match mode {
            Mode::Ask => said.find("Give the service user these rights?").unwrap(),
            _ => said.find("added the collection").unwrap(),
        };
        for shown in [
            " setfacl -m u:tapectl:x /srv\n",
            " setfacl -R -d -m u:tapectl:rX '/srv/my photos'\n",
            "    /srv/my photos/2024 summer\n",
            "    /srv/my photos/2025\n",
        ] {
            assert!(said.find(shown).is_some_and(|at| at < asked), "{said}");
        }
        assert!(said.contains("would register 2 units"), "{said}");
        assert!(said.contains("registered 2 units"), "{said}");
    }
}

#[test]
fn a_dry_run_says_all_of_it_and_changes_nothing() {
    let mut world = fresh();
    world.mode = Mode::DryRun;
    let lines = world.todo(&Tenants);
    let expected: Vec<String> = [
        ADD_FAMILY,
        "collection photos: read on /srv/my photos, and write on 2 unit folders for the unit \
         file:",
        "  /srv/my photos/2024 summer",
        "  /srv/my photos/2025",
        "sudo setfacl -m u:tapectl:x /srv",
        "sudo setfacl -R -m u:tapectl:rX '/srv/my photos'",
        "sudo setfacl -R -d -m u:tapectl:rX '/srv/my photos'",
        "sudo find '/srv/my photos' -mindepth 1 -maxdepth 1 -type d -exec setfacl -m \
         u:tapectl:rwX '{}' +",
        ADD_PHOTOS,
        "collection sync --dry-run",
    ]
    .map(String::from)
    .to_vec();
    let short = world.short(&lines);
    assert_eq!(short[..short.len() - 1], expected);
    assert!(short[short.len() - 1].starts_with("ask, then "));
    assert!(world.changes().is_empty());
}

#[test]
fn a_dry_run_that_could_not_ask_says_what_is_not_known() {
    let mut world = World::not_ready();
    world.file(PHOTOS);
    let lines = world.todo(&Tenants);
    assert!(lines[0].contains("not known until step 1 has run"));
    assert!(
        lines[1].contains("family") && lines[2].contains(ROOT),
        "{lines:?}"
    );
    assert!(world.commands().is_empty());
}

#[test]
fn a_finished_host_is_left_as_it_is() {
    for mode in [Mode::Ask, Mode::Yes, Mode::DryRun] {
        let mut world = World::made();
        world.mode = mode;
        world.file(PHOTOS);
        configured_photos(&mut world);
        probe(&mut world, ROOT, &[readable()]);
        assert_eq!(
            world.done(&Tenants),
            "tenants op, family; collections photos"
        );
        assert!(world.changes().is_empty());
    }
}

#[test]
fn with_nothing_named_there_is_nothing_to_do() {
    let mut world = World::made();
    assert_eq!(
        world.done(&Tenants),
        "tenants op; no collection is asked for"
    );
    assert!(world.commands().is_empty());
}

#[test]
fn a_run_that_stopped_after_the_tenant_goes_on_with_the_collection() {
    let mut world = fresh();
    world.catalog().tenants.push("family".into());
    world.run(&Tenants).unwrap();
    assert_eq!(world.changes(), ALL[1..]);
}

#[test]
fn a_no_to_the_rights_leaves_the_collection_out_and_says_so() {
    let mut world = fresh();
    world.input = "n\n".into();
    world.run(&Tenants).unwrap();
    assert_eq!(world.changes(), [ADD_FAMILY]);
    assert!(world.said().contains("The collection photos was not added"));
}

#[test]
fn a_no_to_the_sync_names_the_command_that_does_it() {
    let mut world = fresh();
    world.input = "y\nn\n".into();
    world.run(&Tenants).unwrap();
    assert_eq!(world.changes(), ALL[..7]);
    assert!(world.said().contains("`tapectl-op collection sync`"));
}

#[test]
fn a_sync_s_warnings_stop_nothing_and_its_errors_do() {
    for (status, stops) in [(1, false), (2, true)] {
        let mut world = fresh_but(|world| {
            world
                .host
                .script_service(&SYNC_DRY, Output::exited(status, "a line\n"));
        });
        let result = world.run(&Tenants);
        assert_eq!(result.is_err(), stops);
        if let Err(e) = result {
            assert!(matches!(
                e.refusal(),
                Some(TenantsRefusal::SyncFailed { status: 2, .. })
            ));
        }
    }
}

/// A sync goes over every collection: one whose disk is away makes it exit
/// 2, and that was a note before this run began.
#[test]
fn a_new_collection_is_not_stopped_by_another_s_missing_disk() {
    let mut world = fresh_but(|world| {
        for args in [&SYNC_DRY[..], &SYNC[..]] {
            world
                .host
                .script_service(args, Output::exited(2, "a line\n"));
        }
    });
    world.config().collections = vec![CollectionFacts {
        name: "films".into(),
        root: "/mnt/films".into(),
        tenant: "op".into(),
        unit_depth: 1,
        no_dotfiles: false,
    }];
    let away = DirProbe::Missing {
        first_missing: "/mnt/films".into(),
    };
    probe(&mut world, "/mnt/films", &[away]);
    world.run(&Tenants).unwrap();
    assert_eq!(world.changes(), ALL);
    assert!(world
        .said()
        .contains("while the folder of films is not there"));
}

/// A slash at the end would make `stat` follow a link and not name it.
#[test]
fn a_root_with_a_slash_at_the_end_is_the_same_root() {
    let mut world = fresh();
    world.file(&PHOTOS.replace("my photos", "my photos/"));
    world.run(&Tenants).unwrap();
    assert_eq!(world.changes(), ALL);
}

// ── the key files ────────────────────────────────────────────────────────

const TWO: &str = "adopt-keys-from = \"/srv/adopt\"\n[[tenant]]\nname = \"family\"\n\
                   [[tenant]]\nname = \"work\"\n";
const FAMILY_KEY: &str = "/srv/adopt/family.key";
const WORK_KEY: &str = "/srv/adopt/work.key";

fn adopting() -> World {
    let mut world = World::made();
    world.file(TWO);
    for key in [FAMILY_KEY, WORK_KEY] {
        probe(&mut world, key, &[file_there(key)]);
    }
    world
}

fn check_args<'a>(name: &'a str, key: &'a str) -> [&'a str; 7] {
    [
        "--dry-run",
        "--json",
        "tenant",
        "add",
        name,
        "--adopt-key",
        key,
    ]
}

fn takes(world: &mut World, name: &str, key: &str, public: &str) {
    world.host.script_service(
        &check_args(name, key),
        Output::ok(format!("{{\"public_key\": \"{public}\"}}")),
    );
}

#[test]
fn every_key_file_is_checked_before_the_first_tenant_is_added() {
    let mut world = adopting();
    takes(&mut world, "family", FAMILY_KEY, "age1pq1family");
    takes(&mut world, "work", WORK_KEY, "age1pq1work");
    world.service_ok(&["tenant", "add", "family", "--adopt-key", FAMILY_KEY]);
    world.service_ok(&["tenant", "add", "work", "--adopt-key", WORK_KEY]);
    world.run(&Tenants).unwrap();
    // The files are named to tapectl, and nothing here opens or copies one.
    assert_eq!(
        world.commands(),
        [
            "setup-service probe-dir /srv/adopt/family.key",
            "setup-service probe-dir /srv/adopt/work.key",
            "--dry-run --json tenant add family --adopt-key /srv/adopt/family.key",
            "--dry-run --json tenant add work --adopt-key /srv/adopt/work.key",
            "tenant add family --adopt-key /srv/adopt/family.key",
            "tenant add work --adopt-key /srv/adopt/work.key",
        ]
    );
    world.every_command_parses();
    let said = world.said();
    assert!(
        said.contains("family adopts /srv/adopt/family.key, whose public key is age1pq1family"),
        "{said}"
    );
    assert!(said.contains("are still there"), "{said}");
}

#[test]
fn a_missing_key_file_is_named_and_no_tenant_is_added() {
    for mode in [Mode::Ask, Mode::DryRun] {
        let mut world = World::made();
        world.mode = mode;
        world.file(TWO);
        probe(&mut world, FAMILY_KEY, &[file_there(FAMILY_KEY)]);
        probe(
            &mut world,
            WORK_KEY,
            &[DirProbe::Missing {
                first_missing: PathBuf::from(WORK_KEY),
            }],
        );
        let err = match mode {
            Mode::DryRun => world.state_of(&Tenants).map(|_| ()).unwrap_err(),
            _ => world.run(&Tenants).unwrap_err(),
        };
        assert!(
            matches!(
                err.refusal(),
                Some(TenantsRefusal::KeyMissing { tenant, file })
                    if tenant == "work" && file == WORK_KEY
            ),
            "{err}"
        );
        assert!(world.changes().is_empty());
    }
}

#[test]
fn a_private_folder_is_refused_with_the_lines_that_hand_the_key_over() {
    let mut world = World::made();
    world.file(TWO);
    probe(&mut world, FAMILY_KEY, &[closed_at("/srv/adopt")]);
    let refusal = refused(&mut world);
    assert!(matches!(refusal, TenantsRefusal::KeyOutOfReach { .. }));
    let text = refusal.to_string();
    assert!(
        text.contains("sudo install -m 0600 -o tapectl /srv/adopt/family.key"),
        "{text}"
    );
}

#[test]
fn an_unreadable_key_and_a_wrong_one_are_told_apart() {
    let stat = ["stat", "-L", "-c", "%u %g %a", "--", WORK_KEY];
    for (owner, unreadable) in [
        ("1000 1000 600", true),
        ("0 990 600", true),
        ("0 990 640", false),
        ("990 990 600", false),
    ] {
        let mut world = adopting();
        takes(&mut world, "family", FAMILY_KEY, "age1pq1family");
        world.host.script_service(
            &check_args("work", WORK_KEY),
            Output::exited(2, "{\"error\": \"no age key in it\", \"exit_code\": 2}\n"),
        );
        world
            .host
            .script_root_look(&stat, Output::ok(format!("{owner}\n")));
        let err = world.run(&Tenants).unwrap_err();
        let right = match err.refusal() {
            Some(TenantsRefusal::KeyUnreadable { tenant, .. }) => unreadable && tenant == "work",
            Some(TenantsRefusal::KeyRefused { tenant, .. }) => !unreadable && tenant == "work",
            _ => false,
        };
        assert!(right, "{err}");
        // Under --json the reason is on stdout, which no one else shows.
        assert!(world.said().contains("  no age key in it\n"));
        assert!(!world.commands().iter().any(|c| c.starts_with("tenant add")));
    }
    assert_eq!(SERVICE_UID, 990);
}

#[test]
fn one_key_under_two_names_is_refused_before_the_first_tenant() {
    let mut world = adopting();
    takes(&mut world, "family", FAMILY_KEY, "age1pq1same");
    takes(&mut world, "work", WORK_KEY, "age1pq1same");
    let err = world.run(&Tenants).unwrap_err();
    assert!(
        matches!(
            err.refusal(),
            Some(TenantsRefusal::KeyTwice { one, other })
                if one == FAMILY_KEY && other == WORK_KEY
        ),
        "{err}"
    );
    assert!(!world.commands().iter().any(|c| c.starts_with("tenant add")));
}

#[test]
fn a_tenant_that_exists_keeps_its_key_whatever_the_folder_holds() {
    let mut world = World::made();
    world.file(TWO);
    world.catalog().tenants = vec!["op".into(), "family".into(), "work".into()];
    world.done(&Tenants);
    assert!(world.commands().is_empty());
}

// ── the collections ──────────────────────────────────────────────────────

fn collection(name: &str, root: &str, more: &str) -> String {
    format!("[[collection]]\nname = \"{name}\"\nroot = \"{root}\"\n{more}")
}

#[test]
fn what_cannot_be_a_collection_is_refused_before_any_right_is_given() {
    type Is = fn(&TenantsRefusal) -> bool;
    let cases: [(String, Is); 7] = [
        (collection("a", "/srv/..", ""), |r| {
            matches!(r, TenantsRefusal::RootNotFit { .. })
        }),
        (collection("a", "/srv/a", "tenant = \"nobody\"\n"), |r| {
            matches!(r, TenantsRefusal::UnknownTenant { .. })
        }),
        (collection("a", "/srv/a", "unit-depth = 0\n"), |r| {
            matches!(r, TenantsRefusal::DepthZero { .. })
        }),
        (collection("a", "/", ""), |r| {
            matches!(r, TenantsRefusal::RootNotFit { .. })
        }),
        (collection("a", "/var/lib", ""), |r| {
            matches!(r, TenantsRefusal::RootNotFit { .. })
        }),
        (
            collection("a", "/srv/a", "") + &collection("b", "/srv/a/b", ""),
            |r| matches!(r, TenantsRefusal::RootsOverlap { .. }),
        ),
        (
            collection("photos", ROOT, "unit-depth = 2\ntenant = \"family\"\n"),
            |r| matches!(r, TenantsRefusal::CollectionDiffers { .. }),
        ),
    ];
    for (text, is) in cases {
        let mut world = World::made();
        configured_photos(&mut world);
        probe(&mut world, ROOT, &[readable()]);
        world.file(&text);
        let refusal = refused(&mut world);
        assert!(is(&refusal), "{text}: {refusal}");
    }
}

#[test]
fn a_root_that_is_missing_a_file_or_behind_a_link_is_refused() {
    type Is = fn(&TenantsRefusal) -> bool;
    let cases: [(&str, Is); 4] = [
        (
            "",
            |r| matches!(r, TenantsRefusal::RootMissing { missing, .. } if missing == "/srv"),
        ),
        (
            "41ed\n",
            |r| matches!(r, TenantsRefusal::RootMissing { missing, .. } if missing == ROOT),
        ),
        ("41ed\n81a4\n", |r| {
            matches!(r, TenantsRefusal::RootNotAFolder { .. })
        }),
        (
            "a1ff\n41ed\n",
            |r| matches!(r, TenantsRefusal::RootThroughLink { link, .. } if link == "/srv"),
        ),
    ];
    for (modes, is) in cases {
        let mut world = World::made();
        world.file(PHOTOS);
        kinds(&mut world, &["/srv", ROOT], modes);
        let refusal = refused(&mut world);
        assert!(is(&refusal), "{modes:?}: {refusal}");
    }
}

/// Only what keeps the service user out is opened, and an entry that is there
/// already keeps what it gives.
#[test]
fn the_folders_above_the_root_get_no_more_than_they_need() {
    let root = "/a/b/c/d/root";
    let mut world = World::made();
    world.file(&collection("deep", root, ""));
    kinds(
        &mut world,
        &["/a", "/a/b", "/a/b/c", "/a/b/c/d", root],
        "41ed\n41e8\n41e8\n41e8\n41e8\n",
    );
    world.host.script_root_look(
        &["getfacl", "-cp", "--", "/a/b", "/a/b/c", "/a/b/c/d"],
        Output::ok(
            "user::rwx\nuser:tapectl:r--\ngroup::---\nmask::r--\nother::---\n\n\
             user::rwx\nuser:tapectl:r-x\ngroup::---\nmask::r-x\nother::---\n\n\
             user::rwx\nuser:tapectl:r-x\t#effective:r--\ngroup::---\nmask::r--\nother::---\n\n",
        ),
    );
    units(&mut world, root, "1", "");
    probe(&mut world, root, &[closed_at("/a/b"), readable()]);
    world.mode = Mode::DryRun;
    let lines = world.todo(&Tenants);
    assert_eq!(
        lines[1..4],
        [
            "sudo setfacl -m u:tapectl:rx /a/b",
            "sudo setfacl -m u:tapectl:rx /a/b/c/d",
            "sudo setfacl -R -m u:tapectl:rX /a/b/c/d/root",
        ],
        "{lines:?}"
    );
    assert!(lines[0].contains("no unit folder yet"));
}

#[test]
fn a_folder_everyone_passes_gets_no_entry_that_would_take_its_read_away() {
    let root = "/a/b/c/root";
    let mut world = World::made();
    world.file(&collection("deep", root, ""));
    kinds(
        &mut world,
        &["/a", "/a/b", "/a/b/c", root],
        "41e8\n41ed\n41e9\n41ed\n",
    );
    world.host.script_root_look(
        &["getfacl", "-cp", "--", "/a", "/a/b", "/a/b/c"],
        Output::ok(
            "user::rwx\ngroup::---\nother::---\n\n\
             user::rwx\ngroup::r-x\nother::r-x\n\n\
             user::rwx\ngroup::r--\nother::--x\n\n",
        ),
    );
    units(&mut world, root, "1", "");
    probe(&mut world, root, &[closed_at("/a")]);
    world.mode = Mode::DryRun;
    let lines = world.todo(&Tenants);
    // The service user may be in /a/b/c's group, which may not pass.
    assert_eq!(
        lines[1..4],
        [
            "sudo setfacl -m u:tapectl:x /a",
            "sudo setfacl -m u:tapectl:x /a/b/c",
            "sudo setfacl -R -m u:tapectl:rX /a/b/c/root",
        ],
        "{lines:?}"
    );
}

#[test]
fn a_unit_folder_s_name_cannot_change_the_terminal() {
    let mut world = World::made();
    world.file(&collection("odd", "/srv", ""));
    kinds(&mut world, &["/srv"], "41ed\n");
    units(&mut world, "/srv", "1", "/srv/a\u{1b}[2Jb\nc\0");
    probe(&mut world, "/srv", &[readable()]);
    world.mode = Mode::DryRun;
    let lines = world.todo(&Tenants);
    assert!(
        lines.contains(&r"  /srv/a\u{1b}[2Jb\nc".to_string()),
        "{lines:?}"
    );
}

#[test]
fn rights_that_cannot_be_given_or_do_not_hold_stop_before_the_collection() {
    let mut world = fresh_but(|world| {
        world.host.script_root(
            &["setfacl", "-R", "-m", "u:tapectl:rX", ROOT],
            Output::exited(1, ""),
        );
    });
    let err = world.run(&Tenants).unwrap_err();
    assert!(matches!(
        err.refusal(),
        Some(TenantsRefusal::GrantFailed { .. })
    ));
    assert_eq!(world.changes(), ALL[..3]);

    let mut world = World::made();
    world.file(PHOTOS);
    tree(&mut world);
    script_changes(&mut world);
    probe(&mut world, ROOT, &[closed_at("/srv"), closed_at("/srv")]);
    let err = world.run(&Tenants).unwrap_err();
    assert!(matches!(
        err.refusal(),
        Some(TenantsRefusal::GrantDidNotHold { .. })
    ));
    assert_eq!(world.changes(), ALL[..5]);
}

#[test]
fn a_configured_collection_that_was_closed_is_offered_its_rights_again() {
    let mut world = World::made();
    configured_photos(&mut world);
    tree(&mut world);
    script_changes(&mut world);
    probe(
        &mut world,
        ROOT,
        &[closed_at("/srv"), closed_at("/srv"), readable()],
    );
    world.run(&Tenants).unwrap();
    assert_eq!(
        world.changes(),
        [
            TRAVERSE,
            READ,
            READ_NEW,
            WRITE_UNITS,
            "collection sync --dry-run",
            "collection sync"
        ]
    );
}

#[test]
fn a_collection_without_dotfiles_is_given_no_write() {
    let mut world = World::made();
    configured_photos(&mut world);
    world.config().collections[0].no_dotfiles = true;
    tree(&mut world);
    script_changes(&mut world);
    probe(
        &mut world,
        ROOT,
        &[closed_at("/srv"), closed_at("/srv"), readable()],
    );
    world.run(&Tenants).unwrap();
    assert!(!world.changes().contains(&WRITE_UNITS.to_string()));
    assert_eq!(world.changes()[..3], [TRAVERSE, READ, READ_NEW]);
}

#[test]
fn a_configured_collection_whose_disk_is_away_is_a_note() {
    let mut world = World::made();
    configured_photos(&mut world);
    probe(
        &mut world,
        ROOT,
        &[DirProbe::Missing {
            first_missing: ROOT.into(),
        }],
    );
    let note = world.done(&Tenants);
    assert!(note.contains("is its filesystem mounted?"), "{note}");
}
