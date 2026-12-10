use serde::{Deserialize, Serialize};

// ── Tenants ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tenant {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub is_operator: bool,
    pub status: String,
    pub created_at: String,
    pub notes: Option<String>,
}

// ── Encryption Keys ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptionKey {
    pub id: i64,
    pub tenant_id: i64,
    pub alias: String,
    pub fingerprint: String,
    pub public_key: String,
    pub key_type: String,
    pub is_active: bool,
    pub created_at: String,
    pub description: Option<String>,
    /// The permanent escrow recipient (ADR-0005). At most one row across the
    /// whole database ever has this set.
    pub is_escrow: bool,
}

// ── Units ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Unit {
    pub id: i64,
    pub uuid: String,
    pub name: String,
    pub tenant_id: i64,
    pub archive_set_id: Option<i64>,
    pub current_path: Option<String>,
    pub checksum_mode: String,
    pub encrypt: bool,
    pub status: String,
    pub created_at: String,
    pub last_scanned: Option<String>,
    pub notes: Option<String>,
    /// `units.copies_at_frozen` (migration 040, #493, ADR-0012 item 148):
    /// the unit dotfile's own `[policy.copies_at]`, as the JSON object last
    /// frozen with the source present, or NULL when the dotfile set none.
    /// `policy::resolve` reads it as the dotfile layer only while the dotfile
    /// is absent. Carried on the row rather than queried, so resolving a
    /// unit costs no statement more than it did (`tests/catalog_budget.rs`).
    /// Not serialized: `unit list --json` keeps its shape, and the resolved
    /// targets are what a reader wants, not this layer alone.
    #[serde(skip)]
    pub copies_at_frozen: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tag {
    pub id: i64,
    pub name: String,
}

// ── Snapshots ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: i64,
    pub unit_id: i64,
    pub version: i64,
    pub snapshot_type: String,
    pub base_snapshot_id: Option<i64>,
    pub status: String,
    pub source_path: String,
    pub total_size: Option<i64>,
    pub file_count: Option<i64>,
    pub created_at: String,
    pub superseded_at: Option<String>,
    pub notes: Option<String>,
}
