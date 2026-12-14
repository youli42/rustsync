CREATE TABLE IF NOT EXISTS snapshots(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created INTEGER NOT NULL,
    trash INTEGER NOT NULL CHECK(trash IN (0,1)),
    digest TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS snapshot_kind ON snapshots(trash,id);
CREATE TABLE IF NOT EXISTS objects(hash TEXT PRIMARY KEY, size INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS object_parts(
    object TEXT NOT NULL REFERENCES objects(hash) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    chunk TEXT NOT NULL REFERENCES blocks(hash),
    PRIMARY KEY(object,seq)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS object_chunks ON object_parts(chunk);
CREATE TABLE IF NOT EXISTS snapshot_entries(
    snapshot INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    object TEXT NOT NULL REFERENCES objects(hash),
    PRIMARY KEY(snapshot,path)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS snapshot_objects ON snapshot_entries(object);

-- Repeated, unchanged manual snapshots share a single ordered path manifest.
-- Keep IDs independent so deleting any one observation is non-destructive.
CREATE INDEX IF NOT EXISTS snapshot_digest ON snapshots(digest) WHERE trash=0;
CREATE TABLE IF NOT EXISTS snapshot_aliases(
    snapshot INTEGER PRIMARY KEY REFERENCES snapshots(id) ON DELETE CASCADE,
    owner INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE RESTRICT,
    CHECK (snapshot <> owner)
);
CREATE INDEX IF NOT EXISTS snapshot_owners ON snapshot_aliases(owner);

CREATE TABLE IF NOT EXISTS snapshot_directories(
    snapshot INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    PRIMARY KEY(snapshot,path)
) WITHOUT ROWID;
