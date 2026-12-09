use std::{collections::BTreeMap, fs::File, io, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use iroh::SecretKey;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::network::Peer;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileEntry {
    pub path: String,
    pub size: u64,
    pub hash: String,
}

impl FileEntry {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.path.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && !part.contains(['\\', ':'])
                    && !part.chars().any(char::is_control)
            }),
            "invalid relative file path: {:?}",
            self.path
        );
        let hash = blake3::Hash::from_hex(&self.hash).context("invalid file hash")?;
        ensure!(
            hash.to_hex().as_str() == self.hash,
            "noncanonical file hash"
        );
        ensure!(
            self.size <= i64::MAX as u64,
            "file size exceeds SQLite's integer range"
        );
        Ok(())
    }
}

pub(crate) struct Share {
    root: Dir,
    pub entries: BTreeMap<String, FileEntry>,
}

impl Share {
    pub fn scan(path: &Path) -> Result<Self> {
        let root = Dir::open_ambient_dir(path, ambient_authority())
            .with_context(|| format!("open shared directory {}", path.display()))?;
        let mut entries = BTreeMap::new();
        scan_dir(&root, "", &mut entries)?;
        Ok(Self { root, entries })
    }

    pub fn open(&self, entry: &FileEntry) -> Result<File> {
        let file = self.root.open(&entry.path).context("open indexed file")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() == entry.size,
            "file changed since sharing; restart the publisher and sync again"
        );
        Ok(file.into_std())
    }
}

fn scan_dir(dir: &Dir, prefix: &str, entries: &mut BTreeMap<String, FileEntry>) -> Result<()> {
    for child in dir.entries()? {
        let child = child?;
        let filename = child.file_name();
        let name = filename
            .to_str()
            .context("shared filenames must be valid UTF-8")?;
        let path = format!("{prefix}{name}");
        let kind = child.file_type()?;
        if kind.is_dir() {
            scan_dir(&dir.open_dir(&filename)?, &format!("{path}/"), entries)?;
        } else if kind.is_file() {
            let mut file = dir.open(&filename)?;
            let mut hasher = blake3::Hasher::new();
            let size = io::copy(&mut file, &mut hasher)
                .with_context(|| format!("hash shared file {path:?}"))?;
            let entry = FileEntry {
                path: path.clone(),
                size,
                hash: hasher.finalize().to_hex().to_string(),
            };
            entry.validate()?;
            entries.insert(path, entry);
        }
    }
    Ok(())
}

pub(crate) struct Catalog(Connection);

impl Catalog {
    pub fn open(state: &Path) -> Result<Self> {
        let db = Connection::open(state.join("index.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS device (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                key BLOB NOT NULL CHECK (length(key) = 32)
            );
            CREATE TABLE IF NOT EXISTS source (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                peer TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS files (
                path TEXT PRIMARY KEY NOT NULL,
                size INTEGER NOT NULL CHECK (size >= 0),
                hash TEXT NOT NULL
            );",
        )?;
        Ok(Self(db))
    }

    pub fn identity(&self) -> Result<SecretKey> {
        self.0.execute(
            "INSERT OR IGNORE INTO device VALUES (1, ?1)",
            [SecretKey::generate().to_bytes().as_slice()],
        )?;
        let bytes: [u8; 32] = self
            .0
            .query_row("SELECT key FROM device", [], |row| row.get(0))?;
        Ok(SecretKey::from_bytes(&bytes))
    }

    pub fn save_index(&mut self, peer: Peer, entries: &[FileEntry]) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO source VALUES (1, ?1)",
            [peer.to_string()],
        )?;
        tx.execute("DELETE FROM files", [])?;
        {
            let mut insert = tx.prepare("INSERT INTO files VALUES (?1, ?2, ?3)")?;
            for entry in entries {
                entry.validate()?;
                insert.execute(params![entry.path, i64::try_from(entry.size)?, entry.hash])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn entries(&self) -> Result<Vec<FileEntry>> {
        self.0
            .query_row("SELECT 1 FROM source", [], |_| Ok(()))
            .optional()?
            .context("no local index yet; run sync first")?;
        let mut query = self
            .0
            .prepare("SELECT path, size, hash FROM files ORDER BY path")?;
        let entries = query
            .query_map([], read_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(entries)
    }

    pub fn lookup(&self, path: &str) -> Result<(Peer, FileEntry)> {
        let path = path.replace('\\', "/");
        let (peer, entry) = self
            .0
            .query_row(
                "SELECT path, size, hash, peer FROM files CROSS JOIN source WHERE path = ?1",
                [&path],
                |row| Ok((row.get::<_, String>(3)?, read_entry(row)?)),
            )
            .optional()?
            .with_context(|| format!("file not found in the local index: {path:?}"))?;
        entry.validate()?;
        Ok((peer.parse()?, entry))
    }
}

fn read_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    let size: i64 = row.get(1)?;
    Ok(FileEntry {
        path: row.get(0)?,
        size: u64::try_from(size).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, size))?,
        hash: row.get(2)?,
    })
}
