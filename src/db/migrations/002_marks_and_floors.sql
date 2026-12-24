-- 002: what waits for the operator, and rules the schema holds by itself
-- (the owner's rulings of 2026-12-23 on the design of the catalog; tapectl 2.5.0).
--
-- The first migration of tapectl 2.x. It adds tables, columns, indexes and
-- triggers, and drops the two tables of the removed `volume rewrite`. It
-- rebuilds no table and changes no row of a table it keeps, but for
-- `encryption_keys.secret_on_host`, a column it adds. It runs in one
-- transaction with the `user_version` it ends in: a process killed inside it
-- leaves a catalog of schema 1, as it was.
--
-- It carries no `.foreign_key_check()`: it makes no orphan, and one that was
-- there is `db fsck`'s to name, not a reason to refuse to open.

-- ---------------------------------------------------------------------------
-- Old data first. A catalog that already breaks one of the rules below is
-- refused by name, and nothing is changed: the abort's message is what the
-- operator reads (`db::migrate_to`). `db import` asks the same SELECT of a
-- schema 1 source before it replaces anything, by reading it out of this file
-- (`db::constraint_findings`): the two `GUARD` lines mark it, and must stay.
-- ---------------------------------------------------------------------------

CREATE TEMP TABLE m002_refusal (message TEXT NOT NULL);
CREATE TEMP TRIGGER m002_refuse BEFORE INSERT ON m002_refusal
BEGIN SELECT RAISE(ABORT, NEW.message); END;

INSERT INTO m002_refusal (message)
SELECT 'this catalog cannot be brought to schema 2, and nothing was changed: '
       || group_concat(finding, '; ')
       || '. It still opens with the tapectl that wrote it. `volume import` took any label '
       || 'before 2.5.0; a catalog edited by hand has the others. With no tapectl running, '
       || 'correct the rows named (a label: `sqlite3 tapectl.db "UPDATE volumes SET label = '
       || '''NEW-LABEL'' WHERE id = ROW"`, in the home), or put a backup without them in its '
       || 'place with `tapectl db import FILE`.'
FROM (
-- GUARD BEGIN
    SELECT 'more than one operator tenant (' || group_concat('"' || name || '"', ', ') || ')'
           AS finding
      FROM tenants WHERE is_operator = 1 HAVING COUNT(*) > 1
    UNION ALL
    SELECT 'more than one escrow key (' || group_concat('"' || alias || '"', ', ') || ')'
      FROM encryption_keys WHERE is_escrow = 1 HAVING COUNT(*) > 1
    UNION ALL
    SELECT 'cartridge "' || c.barcode || '" has more than one open mount (volumes '
           || group_concat('"' || v.label || '"', ', ') || ')'
      FROM cartridge_volumes cv
      JOIN cartridges c ON c.id = cv.cartridge_id
      JOIN volumes v ON v.id = cv.volume_id
     WHERE cv.unmounted_at IS NULL
     GROUP BY cv.cartridge_id HAVING COUNT(*) > 1
    UNION ALL
    SELECT 'volume row ' || id || ' has a label no volume may have (' || quote(label) || ')'
      FROM volumes WHERE label = '' OR label GLOB '*/*' OR label IN ('.', '..')
-- GUARD END
) HAVING COUNT(*) > 0;

DROP TRIGGER m002_refuse;
DROP TABLE m002_refusal;

-- ---------------------------------------------------------------------------
-- `volume rewrite` left the program in 2.5.0, and its two tables go with it.
-- An UNFINISHED rewrite's row is the only record that the slices staged for
-- it may be the only copy of what they hold, so each one becomes an `events`
-- row first, which the open that ran this migration also says once
-- (`db::left_by_the_migration`).
-- ---------------------------------------------------------------------------

INSERT INTO events (entity_type, entity_id, entity_label, action, field,
                    old_value, new_value, details)
SELECT 'volume', p.source_volume_id, v.label, 'rewrite_left_unfinished', 'state',
       p.state, p.destination_label,
       'a `volume rewrite` of volume "' || COALESCE(v.label, 'row ' || p.source_volume_id)
       || '" to "' || p.destination_label || '", begun ' || p.started_at
       || ', was never finished (it had reached: ' || p.state
       || '). The staged slices of '
       || COALESCE((SELECT group_concat(held, ', ')
                      FROM (SELECT COALESCE('unit "' || u.name || '" v' || s.version,
                                            'stage set') || ' (stage set ' || r.stage_set_id
                                   || ')' AS held
                              FROM pending_rewrite_sets r
                              LEFT JOIN stage_sets ss ON ss.id = r.stage_set_id
                              LEFT JOIN snapshots s ON s.id = ss.snapshot_id
                              LEFT JOIN units u ON u.id = s.unit_id
                             WHERE r.rewrite_id = p.id
                             ORDER BY r.stage_set_id)),
                   'no stage set on record')
       || ' may be the only copy of what they hold. Until a tape with them has been read back '
       || 'in full, do not run `stage clean`; `volume resume` or `volume write` puts them on '
       || 'tape (docs/releases/2.5.0.md says which)'
  FROM pending_rewrites p
  LEFT JOIN volumes v ON v.id = p.source_volume_id
 WHERE p.finished_at IS NULL
 ORDER BY p.id;

DROP TABLE pending_rewrite_sets;
DROP TABLE pending_rewrites;

-- ---------------------------------------------------------------------------
-- Four rules the schema holds whatever a caller forgot. Each has its refusal
-- in the program already; these are the floor under it.
-- ---------------------------------------------------------------------------

CREATE UNIQUE INDEX idx_tenants_one_operator
    ON tenants(is_operator) WHERE is_operator = 1;

CREATE UNIQUE INDEX idx_encryption_keys_one_escrow
    ON encryption_keys(is_escrow) WHERE is_escrow = 1;

CREATE UNIQUE INDEX idx_cartridge_volumes_one_open
    ON cartridge_volumes(cartridge_id) WHERE unmounted_at IS NULL;

-- `naming::validate_volume_label` is the rule for a label; this is what must
-- hold of every row: a label is one name, usable as a file name.
CREATE TRIGGER volumes_label_floor_bi BEFORE INSERT ON volumes
WHEN NEW.label = '' OR NEW.label GLOB '*/*' OR NEW.label IN ('.', '..')
BEGIN
    SELECT RAISE(ABORT, 'a volume label is one name: not empty, no "/", not "." or ".."');
END;

CREATE TRIGGER volumes_label_floor_bu BEFORE UPDATE OF label ON volumes
WHEN NEW.label = '' OR NEW.label GLOB '*/*' OR NEW.label IN ('.', '..')
BEGIN
    SELECT RAISE(ABORT, 'a volume label is one name: not empty, no "/", not "." or ".."');
END;

-- ---------------------------------------------------------------------------
-- What waits for the operator (`db::marks`, its one reader and writer). A
-- row is open until `settled_at`; `events` stays the log of both moments.
-- ---------------------------------------------------------------------------

CREATE TABLE pending_marks (
    id           INTEGER PRIMARY KEY,
    -- `import`, `import_returned` or `version_conflict`. No closed list here,
    -- so a later kind needs no table rebuild: the list is `db::marks::Kind`,
    -- and `db fsck` names a kind it does not know.
    kind         TEXT NOT NULL CHECK(length(kind) > 0),
    volume_id    INTEGER REFERENCES volumes(id) ON DELETE CASCADE,
    -- import, import_returned: the import's stamp. version_conflict: the
    -- unit's uuid, as the tape gives it.
    subject      TEXT NOT NULL DEFAULT '',
    -- import, import_returned: the file imported. version_conflict: the
    -- unit's name, as the tape gives it.
    subject_name TEXT NOT NULL DEFAULT '',
    -- version_conflict only.
    version      INTEGER,
    -- import: `compared` or `not_compared`. import_returned: what the
    -- catalog the import replaced said of the volume. version_conflict: the
    -- rebuild's verdict.
    verdict      TEXT NOT NULL CHECK(length(verdict) > 0),
    detail       TEXT NOT NULL DEFAULT '',
    raised_at    TEXT NOT NULL DEFAULT (datetime('now')),
    raised_by    TEXT NOT NULL CHECK(length(raised_by) > 0),
    settled_at   TEXT,
    settled_by   TEXT,
    CHECK((settled_at IS NULL) = (settled_by IS NULL))
);

CREATE UNIQUE INDEX idx_pending_marks_open
    ON pending_marks(kind, COALESCE(volume_id, 0), subject, COALESCE(version, 0))
    WHERE settled_at IS NULL;
CREATE INDEX idx_pending_marks_volume
    ON pending_marks(volume_id) WHERE settled_at IS NULL;

-- `db import` never migrates what it imports, so an import of a schema 1
-- backup by this tapectl could leave its record in `events` only (2.4.0 and
-- before wrote no such row). Its marks are made here, from that row: an
-- import says so until it is settled, whatever the backup's schema.
INSERT INTO pending_marks (kind, subject, subject_name, verdict, detail, raised_at, raised_by)
SELECT 'import', e.field, COALESCE(e.new_value, ''),
       CASE WHEN json_extract(e.details, '$.compared') THEN 'compared' ELSE 'not_compared' END,
       COALESCE(json_extract(e.details, '$.detail'), ''), e.timestamp, 'db import'
  FROM events e
 WHERE e.entity_type = 'catalog' AND e.action = 'db_import'
   AND e.field IS NOT NULL AND json_valid(e.details)
 ORDER BY e.id
ON CONFLICT DO NOTHING;

INSERT INTO pending_marks (kind, volume_id, subject, subject_name, verdict, raised_at, raised_by)
SELECT 'import_returned', v.id, e.field, COALESCE(e.new_value, ''),
       COALESCE(NULLIF(CASE r.type WHEN 'object' THEN json_extract(r.value, '$.was') END, ''),
                'given up'),
       e.timestamp, 'db import'
  FROM events e
  JOIN json_each(CASE WHEN json_valid(e.details) THEN e.details ELSE '{}' END, '$.returned') r
  JOIN volumes v ON v.id = CASE r.type WHEN 'object' THEN json_extract(r.value, '$.volume_id') END
 WHERE e.entity_type = 'catalog' AND e.action = 'db_import' AND e.field IS NOT NULL
 ORDER BY e.id, v.id
ON CONFLICT DO NOTHING;

-- ---------------------------------------------------------------------------
-- Whether a key's private half was made on this host: 1 where `init`, `key
-- generate` or `key rotate` made it, 0 for a public key alone (`key import`,
-- the escrow recipient), NULL for a row from before 2.5.0, which did not say.
-- ---------------------------------------------------------------------------

ALTER TABLE encryption_keys ADD COLUMN secret_on_host INTEGER
    CHECK(secret_on_host IN (0, 1));
UPDATE encryption_keys SET secret_on_host = 0 WHERE is_escrow = 1;

-- ---------------------------------------------------------------------------
-- What a tape says of a version and its staging. `snapshot create` and `stage
-- create` fill them, and `catalog rebuild` from a tape that states them. NULL
-- (0 for `left_out_recorded`) means NOT RECORDED, never a fact about the
-- version, as in every row this migration finds.
-- ---------------------------------------------------------------------------

-- When `snapshot create` took this version (UTC, YYYY-MM-DD HH:MM:SS).
ALTER TABLE snapshots ADD COLUMN taken_at TEXT;
-- 1: `snapshot_left_out` holds everything this version left out, so that no
-- row there means nothing was left out. 0: not recorded.
ALTER TABLE snapshots ADD COLUMN left_out_recorded INTEGER NOT NULL DEFAULT 0
    CHECK(left_out_recorded IN (0, 1));
-- The tapectl that made the staging.
ALTER TABLE stage_sets ADD COLUMN tapectl_version TEXT;

-- ---------------------------------------------------------------------------
-- The proof that a staging's slices were decrypted as they were staged, which
-- `stage create` records and a tape carries. NULL: not recorded. A JSON array:
-- every slice was, and the array lists the public keys whose key file opened
-- them all.
-- ---------------------------------------------------------------------------

ALTER TABLE stage_sets ADD COLUMN decrypt_proof TEXT
    CHECK(decrypt_proof IS NULL
          OR (json_valid(decrypt_proof) AND json_type(decrypt_proof) = 'array'));
