//! Tenant isolation against PRODUCTION-STAGED slices (#616 P-2).
//!
//! `tenant_isolation.rs` pins the age primitive on ciphertext it makes itself
//! with `encrypt_data`. Nothing there tests which recipients `stage_create`
//! chooses, so sealing every slice to every tenant would have passed. Here two
//! tenants' units go through the real `unit init`, `snapshot create` and
//! `stage create` (GNU tar, the cut, age), and each tenant's identity, loaded
//! as `volume write` and `restore` load it, is put against both tenants'
//! slices.
//!
//! By design a slice is sealed to its tenant, the operator and the escrow
//! recipient (ADR-0005), never to another tenant. So: a tenant's own key
//! opens its slices (the positive control: the refusal below is not a broken
//! fixture or a wrong file), and the other tenant's key does not.

use std::fs;
use std::io::Read;
use std::path::PathBuf;

use rusqlite::{params, Connection};
use tapectl::config::{Config, TapectlPaths};
use tapectl::db;

const OPERATOR: &str = "quandong-operator-iso";
const TENANT_A: &str = "loquat-tenant-alpha";
const TENANT_B: &str = "loquat-tenant-bravo";

struct Home {
    conn: Connection,
    paths: TapectlPaths,
    config: Config,
    sources: PathBuf,
    _tmp: tempfile::TempDir,
}

fn home() -> Home {
    let tmp = tempfile::tempdir().unwrap();
    let paths = TapectlPaths::new(tmp.path().join("home"));
    paths.ensure_dirs().unwrap();
    let conn = db::open(&paths.db_file).unwrap();
    let staging = tmp.path().join("staging");
    let sources = tmp.path().join("sources");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&sources).unwrap();
    let mut config = Config::default();
    config.staging.directory = staging.to_string_lossy().into_owned();
    config.defaults.slice_size = "64K".to_string();
    tapectl::tenant::add_tenant(&conn, &paths, OPERATOR, None, true).unwrap();
    for tenant in [TENANT_A, TENANT_B] {
        tapectl::tenant::add_tenant(&conn, &paths, tenant, None, false).unwrap();
    }
    tapectl::cli::key::create_escrow_recipient(&conn, &paths, None).unwrap();
    Home {
        conn,
        paths,
        config,
        sources,
        _tmp: tmp,
    }
}

/// Incompressible bytes, so a unit spans more than one slice.
fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761) ^ 0x9E37_79B9;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 11) as u8
        })
        .collect()
}

impl Home {
    /// Register a made tree as a unit of `tenant`, snapshot and stage it as
    /// the commands do. Returns the stage set's id.
    fn stage(&self, tenant: &str, unit: &str, seed: u32) -> i64 {
        let dir = self.sources.join(unit);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("big.bin"), noise(150_000, seed)).unwrap();
        fs::write(dir.join("small.txt"), noise(3_000, seed + 1)).unwrap();
        tapectl::unit::init_unit_with_config(
            &self.conn,
            &self.config,
            dir.to_str().unwrap(),
            tenant,
            Some(unit),
            &[],
            None,
        )
        .unwrap();
        let snapshot = tapectl::staging::snapshot_create(&self.conn, unit, &self.config).unwrap();
        tapectl::staging::stage_create(&self.conn, &self.paths, &self.config, snapshot, true)
            .unwrap_or_else(|e| panic!("stage create {unit}: {e}"))
    }

    fn slices(&self, stage_set_id: i64) -> Vec<PathBuf> {
        let paths: Vec<PathBuf> = self
            .conn
            .prepare(
                "SELECT staging_path FROM stage_slices WHERE stage_set_id = ?1
                  ORDER BY slice_number",
            )
            .unwrap()
            .query_map(params![stage_set_id], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|p| PathBuf::from(p.unwrap()))
            .collect();
        for p in &paths {
            assert!(p.is_file(), "staged slice {} is on disk", p.display());
        }
        paths
    }

    fn identities(&self, tenant: &str) -> Vec<tapectl::crypto::identity::AnyIdentity> {
        let ids =
            tapectl::crypto::keys::load_tenant_identities(&self.conn, &self.paths.keys_dir, tenant)
                .unwrap()
                .identities;
        assert!(!ids.is_empty(), "{tenant} has a key");
        ids
    }
}

/// Whether any of `identities` opens the age file at `path` and reads it to
/// its end (the payload's tag is checked on the last chunk).
fn opens(identities: &[tapectl::crypto::identity::AnyIdentity], path: &PathBuf) -> bool {
    let file = fs::File::open(path).unwrap();
    let Ok(decryptor) = age::Decryptor::new(file) else {
        return false;
    };
    let Ok(mut reader) = decryptor.decrypt(identities.iter().map(|i| i as &dyn age::Identity))
    else {
        return false;
    };
    let mut sink = Vec::new();
    reader.read_to_end(&mut sink).is_ok() && !sink.is_empty()
}

#[test]
fn a_tenants_key_opens_its_own_staged_slices_and_never_another_tenants() {
    let h = home();
    let set_a = h.stage(TENANT_A, "loquat-unit-alpha", 11);
    let set_b = h.stage(TENANT_B, "loquat-unit-bravo", 77);
    let slices_a = h.slices(set_a);
    let slices_b = h.slices(set_b);
    assert!(
        slices_a.len() > 1 && slices_b.len() > 1,
        "each unit spans several slices ({} and {})",
        slices_a.len(),
        slices_b.len()
    );
    let (id_a, id_b) = (h.identities(TENANT_A), h.identities(TENANT_B));
    let operator = h.identities(OPERATOR);

    // Positive controls: each key opens what is sealed to it, so a refusal
    // below is the recipient list's, not a broken fixture. The operator is a
    // recipient of every slice (ADR-0005), which shows `opens` can tell.
    for s in &slices_a {
        assert!(opens(&id_a, s), "A's key opens A's slice {}", s.display());
        assert!(opens(&operator, s), "the operator opens {}", s.display());
    }
    for s in &slices_b {
        assert!(opens(&id_b, s), "B's key opens B's slice {}", s.display());
        assert!(opens(&operator, s), "the operator opens {}", s.display());
    }

    // The isolation: neither tenant's key opens the other's slices.
    for s in &slices_b {
        assert!(
            !opens(&id_a, s),
            "tenant A's key opened tenant B's staged slice {}: slices are sealed to \
             more than their own tenant",
            s.display()
        );
    }
    for s in &slices_a {
        assert!(
            !opens(&id_b, s),
            "tenant B's key opened tenant A's staged slice {}: slices are sealed to \
             more than their own tenant",
            s.display()
        );
    }
}
