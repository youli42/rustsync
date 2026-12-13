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
